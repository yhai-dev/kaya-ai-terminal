//! 模型网关隐私保护明细(2026-10-21,spec §4.1/§4.3/§4.4)。
//!
//! **隐私口径**:本模块处理的内容(原文 / 令牌)是**准敏感数据**——只落
//! `~/.kaya/gateway/privacy-events.jsonl`(0o600),
//! 绝不出本机:不进审计流、不进 app_log、不进 LLM 上下文、不进 debug
//! dump、不进网络。`PrivacyRecord` / `RestorePatch` 手写 Debug 脱敏
//! (original / token 打 `<redacted>`,同 `tokenize.rs::TokenHit` 口径)。
//! 保留:90 天查询窗口;tokenized 池 5000 条 + warned 独立池 500 条
//! (过期 → 有更新副本的旧记录 → FIFO),两池独立计数。物理文件另有共享
//! 字节上限。空间不足时先保留令牌化记录，再保留告警记录与恢复补丁。
//! 支持当前筛选
//! 清空与全量清除。同请求同身份命中合并并累加 `occurrences`,查询侧按
//! 内容聚合。审计零内容不变量不碰。
//!
//! **按请求批量落盘 + 满额批量淘汰(2026-11)**:一个网关请求的命中记录
//! **一次**写入(`append_batch`)—— 整批只取一次全局锁,满额时最多做
//! **一次**整文件淘汰重写。此前是「逐命中追加」:每条都取一次全局锁,
//! 且满额后每条都读全文件 + 两遍反序列化 + 原子重写,把 Tokio blocking
//! pool 打满,连带键盘写入无法调度(PTY 写入也走 blocking pool)。
//! 满额淘汰改为**整批**:tokenized 一次腾 500 条、warned 一次腾 50 条;
//! 腾位顺序不变(过期 → 有更新副本的旧记录 → FIFO),双池独立、90 天窗口
//! 不变。满额后正常保留量在 4500–5000 / 450–500 间波动;过期清理
//! 可能使保留量更低。脱敏结果不变,批量腾位会改变历史保留量。
//!
//! 恢复回报不单独成记录:追加 `record_type = "restore"` patch 行,查询侧
//! 按 token 合并到**最近一条**同 token 的 tokenize 记录(内容寻址,恢复
//! 发生在其响应流内,spec §4.3)。

use super::jsonl::{encoded_line_len, BoundLog, DirectoryIdentity};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// 保护记录数上限(tokenized 池)。超出时按淘汰计划的顺序淘汰:过期记录 →
/// 「同身份已有更新副本」的旧记录 → FIFO 最旧(被淘汰记录的 patch 随其
/// 唯一 token 一起清,仍有幸存同 token 记录时保留)。
pub const PRIVACY_MAX_RECORDS: usize = 5000;
/// warned 池独立上限(2026-10-26 Task 5,spec §10.2):仅告警不替换的命中
/// 数量级远高于 tokenized(strict 档高熵兜底),独立 500 条上限,淘汰
/// warned 不得挤掉 tokenized 历史。
pub const PRIVACY_MAX_WARNED_RECORDS: usize = 500;
/// 满额时**一次**腾出的条数(tokenized 池,2026-11):整批淘汰把「整文件
/// 重写」摊到整批追加上 —— 逐条淘汰在满额后每条都要读全文件 + 重写。
pub const PRIVACY_EVICT_BATCH: usize = 500;
/// 满额时**一次**腾出的条数(warned 池,2026-11)。
pub const PRIVACY_WARNED_EVICT_BATCH: usize = 50;
/// 保留窗口:超 90 天的记录淘汰(load 过滤 + 淘汰重写时顺手清除)。
pub const PRIVACY_KEEP_DAYS: u32 = 90;
/// 明细及恢复补丁共享的物理 JSONL 文件上限，包含编码开销和行分隔符。
pub const PRIVACY_MAX_FILE_BYTES: usize = 32 * 1024 * 1024;
/// 追加触发字节淘汰时批量腾位，降低持续写入下的整文件重写频率。
const PRIVACY_RECLAIM_BYTES: usize = 4 * 1024 * 1024;
/// 恢复补丁达到此物理行数时，汇总较旧的逐请求补丁。
const PRIVACY_MAX_RESTORE_PATCH_LINES: usize = 16_384;
// 单令牌的旧明细至多需要 2 行（坏时间戳会重置早先时间）。留出双池
// 全部记录各占 2 行的空间后，仍可同时保留 4096 条逐请求恢复明细。
const PRIVACY_RECENT_RESTORE_PATCH_LINES: usize = 4096;

/// 明细 schema 版本(2026-10-26 Task 5,v2):新增九个可选字段后的版本戳;
/// 旧记录无此键(反序列化为 None)。
pub const PRIVACY_RECORD_SCHEMA_VERSION: u16 = 2;

/// 明细文件名(单一来源;诊断导出排除闸 `debug_tauri::export_excludes` 按
/// 该名做分段匹配,改名必须两侧同步)。
pub const EVENTS_FILE_NAME: &str = "privacy-events.jsonl";

#[cfg(test)]
fn events_file(dir: &Path) -> PathBuf {
    dir.join(EVENTS_FILE_NAME)
}

/// 记录 id:`pr_<millis>_<seq>`(进程内序号,无 ulid 依赖,按次有序即可)。
pub fn next_record_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!(
        "pr_{}_{}",
        chrono::Utc::now().timestamp_millis(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// ts 单一来源:RFC3339 UTC 毫秒精度(spec §4.1 示例形态)。
pub fn now_ts() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// 令牌化保护记录(record_type 恒 "tokenize")。serde derive 保留(落盘
/// JSONL 与查询命令 IPC 都需要);**不准 derive Debug 直接输出原文**——
/// 手写 Debug 把 original / token 打 `<redacted>`(该结构会经 IPC 去
/// 设置页是正常路径,防的是日志误打印)。
#[derive(Serialize, Deserialize, Clone)]
pub struct PrivacyRecord {
    pub record_type: String,
    pub id: String,
    pub ts: String, // RFC3339 UTC,毫秒精度(now_ts())
    pub agent: String,
    pub route_entry: String,
    pub category: String,
    pub action: String, // "tokenized" | "warned"
    pub original: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    pub restore_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_restore_ts: Option<String>,
    /// 出现次数(2026-10-24 v2):写入侧**同一请求内**同内容命中合并;
    /// 查询侧 `aggregate_by_content` 跨记录累加。老记录无此键,缺省 = 1。
    #[serde(default = "default_occurrences")]
    pub occurrences: u64,
    /// 首次 / 最后出现(查询侧聚合输出,不落盘):`ts` 恒等于 last_seen,
    /// 单行(无重放)时 first_seen == last_seen。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_seen: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
    // ─── 2026-10-26 Task 5 schema v2(spec §10.1):九个可选诊断维度。─────
    // 全部 `Option` + skip None:旧记录逐字节可读(反序列化为 None),全
    // None 的新记录不落任何新键(旧 wire 形状不变)。**旧记录的新维度永不
    // 推断**(spec §11):过滤匹配只认显式值(confidence 例外,见
    // `matches_dimensions` 的旧记录双分口径)。
    /// 明细 schema 版本(`PRIVACY_RECORD_SCHEMA_VERSION`)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u16>,
    /// 产生该命中的请求 id(关联零内容请求事件流 `request_log`)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    /// 规则版本(`request_log::RULE_VERSION`)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_version: Option<String>,
    /// 入站协议(`request_log::protocol_label`)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    /// 命中字段的 JSON 路径(只进本明细通道,不进聚合 / 审计)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_path: Option<String>,
    /// 内容类型(`content_kind_label`)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_kind: Option<String>,
    /// 置信度(`confidence_label` 词表;旧记录无此键)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<String>,
    /// 决策短码(为什么是这个动作;固定短码,不含原文)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_reason: Option<String>,
}

/// 内容类型标签(单一来源):`action::ContentKind` → 明细 / 过滤维度字符串。
pub fn content_kind_label(kind: crate::gateway::action::ContentKind) -> &'static str {
    use crate::gateway::action::ContentKind::*;
    match kind {
        Prose => "prose",
        CodeOrToolPayload => "code_or_tool_payload",
        ToolResult => "tool_result",
        ProtocolMetadata => "protocol_metadata",
        SignedThinking => "signed_thinking",
        InlineMedia => "inline_media",
        Unknown => "unknown",
    }
}

/// 置信度标签(单一来源):`action::MatchConfidence` → 明细 / 过滤维度字符串。
pub fn confidence_label(confidence: crate::gateway::action::MatchConfidence) -> &'static str {
    use crate::gateway::action::MatchConfidence::*;
    match confidence {
        NamedSecret => "named_secret",
        ValidatedPii => "validated_pii",
        PatternPii => "pattern_pii",
        Heuristic => "heuristic",
    }
}

/// 有效置信度:显式 v2 字段优先;旧记录只按类别双分,不推断细分结论。
/// 过滤与风险排序共用,避免同一旧行在两个视图里落入不同档位。
pub fn effective_confidence(record: &PrivacyRecord) -> &str {
    record
        .confidence
        .as_deref()
        .unwrap_or(if record.category == "entropy-string" {
            "heuristic"
        } else {
            "named"
        })
}

fn default_occurrences() -> u64 {
    1
}

/// 内容聚合 / 请求内去重 / 淘汰去重共用的身份键(2026-10-24 v2;
/// 2026-10-26 Task 5 扩展维度):
/// **必须含全部维度**(agent / route / category / action / content_kind /
/// decision_reason / app_version / protocol / confidence + 内容)——同一段内容在不同
/// 模型、类别、内容类型或决策原因下是独立的一行,否则按维度筛选的计数
/// 会失真、不同语境的命中被压成不可区分的一条。original 只在内存里做
/// key,不额外落盘、不上 wire。
#[allow(clippy::type_complexity)]
type IdentityKey<T> = (
    T,
    T,
    T,
    T,
    Option<T>,
    Option<T>,
    Option<T>,
    Option<T>,
    Option<T>,
    T,
);

fn identity_of<'a, T>(r: &'a PrivacyRecord, text: impl Fn(&'a str) -> T) -> IdentityKey<T> {
    (
        text(&r.agent),
        text(&r.route_entry),
        text(&r.category),
        text(&r.action),
        r.content_kind.as_deref().map(&text),
        r.decision_reason.as_deref().map(&text),
        r.app_version.as_deref().map(&text),
        r.protocol.as_deref().map(&text),
        r.confidence.as_deref().map(&text),
        text(&r.original),
    )
}

/// 请求内去重(2026-10-24 v2):同一请求体里同身份命中只保留**第一条**,
/// `occurrences` 记实际命中数。跨请求的重放不写侧合并(读侧
/// `aggregate_by_content` 负责),保持 append-only 与淘汰语义简单。
pub fn coalesce_same_request(recs: Vec<PrivacyRecord>) -> Vec<PrivacyRecord> {
    let mut out: Vec<PrivacyRecord> = Vec::with_capacity(recs.len());
    let mut index: HashMap<IdentityKey<String>, usize> = HashMap::new();
    for r in recs {
        let key = identity_of(&r, str::to_owned);
        if let Some(&i) = index.get(&key) {
            out[i].occurrences += r.occurrences.max(1);
        } else {
            index.insert(key, out.len());
            out.push(r);
        }
    }
    out
}

/// 读侧内容聚合(2026-10-24 v2):同身份(维度 + 内容)的多条记录合成一行,
/// 代表 = **最新一条**(id / ts / token 随它),`occurrences` 与
/// `restore_count` 累加,`first_seen` / `last_seen` 取时间范围。
///
/// 代表行取时间更新者,不假定文件顺序;调用方在聚合后按风险 /
/// 有效置信度优先、同级时间倒序分页。`occurrences` 的口径是
/// 「**保留窗口内**的出现次数」,
/// 不承诺全生命周期精确计数(90 天 / 5000 条淘汰在先)。
pub fn aggregate_by_content(recs: Vec<PrivacyRecord>) -> Vec<PrivacyRecord> {
    let mut out: Vec<PrivacyRecord> = Vec::with_capacity(recs.len());
    let mut index: HashMap<IdentityKey<String>, usize> = HashMap::new();
    for r in recs {
        let key = identity_of(&r, str::to_owned);
        if let Some(&i) = index.get(&key) {
            let slot = &mut out[i];
            let first = earlier_ts(
                slot.first_seen.as_deref().unwrap_or(&slot.ts),
                r.first_seen.as_deref().unwrap_or(&r.ts),
            );
            let last = later_ts(
                slot.last_seen.as_deref().unwrap_or(&slot.ts),
                r.last_seen.as_deref().unwrap_or(&r.ts),
            );
            let occurrences = slot.occurrences.max(1) + r.occurrences.max(1);
            let restore_count = slot.restore_count.saturating_add(r.restore_count);
            let last_restore = match (slot.last_restore_ts.clone(), r.last_restore_ts.clone()) {
                (None, b) => b,
                (a, None) => a,
                (Some(a), Some(b)) => {
                    if patch_ts_is_newer(&b, Some(&a)) {
                        Some(b)
                    } else {
                        Some(a)
                    }
                }
            };
            // 代表行取时间更新的一条,不依赖文件顺序(外部改写 / 时钟回拨
            // 可能让文件序与 ts 序不一致)。
            if patch_ts_is_newer(&r.ts, Some(&slot.ts)) {
                *slot = r;
            }
            slot.occurrences = occurrences;
            slot.restore_count = restore_count;
            slot.first_seen = Some(first);
            slot.last_seen = Some(last);
            slot.last_restore_ts = last_restore;
        } else {
            index.insert(key, out.len());
            let mut r = r;
            r.first_seen = Some(r.ts.clone());
            r.last_seen = Some(r.ts.clone());
            out.push(r);
        }
    }
    out
}

impl std::fmt::Debug for PrivacyRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrivacyRecord")
            .field("record_type", &self.record_type)
            .field("id", &self.id)
            .field("ts", &self.ts)
            .field("agent", &self.agent)
            .field("route_entry", &self.route_entry)
            .field("category", &self.category)
            .field("action", &self.action)
            .field("original", &"<redacted>")
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("restore_count", &self.restore_count)
            .field("last_restore_ts", &self.last_restore_ts)
            .finish()
    }
}

/// 恢复 patch 行(record_type 恒 "restore"):按 token 挂回**最近一条**
/// 同 token 的 tokenize 记录。token 同属准敏感数据,Debug 同样脱敏。
#[derive(Serialize, Deserialize, Clone)]
pub struct RestorePatch {
    pub record_type: String,
    pub token: String,
    pub ts: String,
    pub count: u64,
    /// 产生该恢复的请求 id(2026-10-26 Task 5,可选;旧行缺省 None)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

impl std::fmt::Debug for RestorePatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestorePatch")
            .field("record_type", &self.record_type)
            .field("token", &"<redacted>")
            .field("ts", &self.ts)
            .field("count", &self.count)
            .finish()
    }
}

/// JSONL 行:Rec 在前 Patch 在后(字段集不同,untagged 按序尝试)。
#[derive(Deserialize)]
#[serde(untagged)]
enum Line {
    Rec(PrivacyRecord),
    Patch(RestorePatch),
}

/// append / 淘汰重写 / 清除 / load 共用一把锁(串行读写)。
/// 注意 std Mutex 不可重入:持锁路径一律走 `load_records_inner`。
fn lock() -> &'static std::sync::Mutex<()> {
    static L: std::sync::Mutex<()> = std::sync::Mutex::new(());
    &L
}

/// 计数池(2026-10-26 Task 5,spec §10.2):`warned` 与 `tokenized` 各自
/// 独立配额 —— 仅告警的命中(strict 档高熵兜底)数量级远高于真实令牌化,
/// 共用一个上限会让告警噪声把令牌化历史挤掉。未知 action 归 tokenized
/// 池(保守:真实改写面优先保住)。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pool {
    Tokenized,
    Warned,
}

impl Pool {
    fn of_action(action: &str) -> Self {
        if action == "warned" {
            Self::Warned
        } else {
            Self::Tokenized
        }
    }

    /// 池下标(双池计数数组用)。
    fn index(self) -> usize {
        match self {
            Self::Tokenized => 0,
            Self::Warned => 1,
        }
    }
}

/// 淘汰参数(测试可注入小常量;生产用 [`PrivacyLogLimits::default`]())。
///
/// - `max_records` / `max_warned_records`:双池各自的记录数上限。
/// - `tokenized_evict_batch` / `warned_evict_batch`:满额时**一次**腾出的
///   条数 —— 整批淘汰把「整文件重写」摊到整批追加上(逐条路径在满额后
///   每条都要读全文件 + 两遍反序列化 + 原子重写,把 Tokio blocking pool
///   打满,连带键盘写入无法调度)。
#[derive(Clone, Copy, Debug)]
pub struct PrivacyLogLimits {
    pub max_records: usize,
    pub max_warned_records: usize,
    pub tokenized_evict_batch: usize,
    pub warned_evict_batch: usize,
}

impl Default for PrivacyLogLimits {
    fn default() -> Self {
        Self {
            max_records: PRIVACY_MAX_RECORDS,
            max_warned_records: PRIVACY_MAX_WARNED_RECORDS,
            tokenized_evict_batch: PRIVACY_EVICT_BATCH,
            warned_evict_batch: PRIVACY_WARNED_EVICT_BATCH,
        }
    }
}

impl PrivacyLogLimits {
    /// 逐条淘汰语义(兼容入口 [`append_tokenize`] 用):满额时每次只腾
    /// 1 条,保留既有淘汰优先级;重写时也会收敛另一池既有的超容量记录。
    pub fn per_record() -> Self {
        Self {
            tokenized_evict_batch: 1,
            warned_evict_batch: 1,
            ..Self::default()
        }
    }

    /// 池容量上限(至少 1 条,避免公开 limits 入口静默丢弃全部 incoming)。
    fn cap(self, pool: Pool) -> usize {
        let cap = match pool {
            Pool::Tokenized => self.max_records,
            Pool::Warned => self.max_warned_records,
        };
        cap.max(1)
    }

    /// 满额时一次腾出的条数(至少 1 条 —— 畸形配置不得让池永远腾不出位)。
    fn batch(self, pool: Pool) -> usize {
        let batch = match pool {
            Pool::Tokenized => self.tokenized_evict_batch,
            Pool::Warned => self.warned_evict_batch,
        };
        batch.max(1)
    }
}

/// 记录数缓存 **per-dir**(key = 目录):测试用 tempdir 各自隔离且 Rust
/// 测试默认并行,进程全局计数会在目录间串数。计数含两个记录池与物理
/// patch 行。调用方都已持 `lock()`,这里再取一把
/// 独立的 Mutex 即可(锁序恒定,无死锁)。
#[derive(Clone, Copy, Default)]
struct LogCounts {
    records: [u64; 2],
    patches: usize,
}

fn count_cache() -> &'static std::sync::Mutex<
    HashMap<PathBuf, (DirectoryIdentity, super::jsonl::FileStamp, LogCounts)>,
> {
    static C: std::sync::LazyLock<
        std::sync::Mutex<HashMap<PathBuf, (DirectoryIdentity, super::jsonl::FileStamp, LogCounts)>>,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
    &C
}

fn count_rows_in(log: &BoundLog) -> io::Result<LogCounts> {
    let mut counts = LogCounts::default();
    scan_event_lines(log, |line| match serde_json::from_str::<Line>(line) {
        Ok(Line::Rec(record)) => counts.records[Pool::of_action(&record.action).index()] += 1,
        Ok(Line::Patch(_)) => counts.patches += 1,
        Err(_) => {}
    })?;
    Ok(counts)
}

/// 双池计数缓存(一次读盘同时数两个池):返回 (tokenized, warned)。
///
/// 批量路径要给两个池分别判定是否满额 —— 一次读盘数两池,不为两个池各
/// 读一次盘。失败不产生缓存项,下一次追加会重新读取;不能用零绕过淘汰。
fn cached_counts(
    dir: &Path,
    log: &BoundLog,
    initial: Option<super::jsonl::FileStamp>,
) -> io::Result<(LogCounts, Option<super::jsonl::FileStamp>)> {
    let identity = log.identity();
    let cached = count_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(dir)
        .and_then(|(directory, stamp, counts)| {
            (directory.same_as(&identity)
                && initial
                    .as_ref()
                    .is_some_and(|current| current.same_as(stamp)))
            .then_some(*counts)
        });
    let counts = match cached {
        Some(counts) => counts,
        None => count_rows_in(log)?,
    };
    let after = log.file_stamp()?;
    if !super::jsonl::same_optional_stamp(initial.as_ref(), after.as_ref()) {
        return Err(io::Error::other(
            "gateway privacy log changed during quota read",
        ));
    }
    Ok((counts, initial))
}

fn set_count(dir: &Path, log: &BoundLog, stamp: super::jsonl::FileStamp, counts: LogCounts) {
    let mut cache = count_cache().lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= 64 && !cache.contains_key(dir) {
        cache.clear();
    }
    cache.insert(dir.to_path_buf(), (log.identity(), stamp, counts));
}

pub(super) fn invalidate_count_cache(dir: &Path) {
    count_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(dir);
}

fn file_and_lines_fit(log: &BoundLog, extra: usize) -> io::Result<bool> {
    log.file_and_lines_fit(extra, PRIVACY_MAX_FILE_BYTES)
}

/// 追加一条令牌化记录;写入前先按需淘汰(所属池超上限时腾位)。
///
/// **兼容入口(逐条淘汰语义)**:满额时每次只腾 1 条,与批量入口之前的
/// 淘汰优先级一致;重写时也会收敛另一池既有的超容量记录。生产热路径走
/// [`append_batch`](按请求批量)—— 逐条淘汰在满额后每条都要整文件重写,
/// 别在热路径用它。
pub fn append_tokenize(dir: &Path, rec: &PrivacyRecord) -> io::Result<()> {
    append_batch_with_limits(
        dir,
        std::slice::from_ref(rec),
        PrivacyLogLimits::per_record(),
    )
}

/// 按请求批量追加令牌化记录(2026-11):一个请求的命中记录**一次**落盘。
///
/// 保留同一份脱敏结果、淘汰优先级与双池上限;满额时整批腾位,历史保留
/// 量随之变化。整批只取一次全局锁,满额时最多做**一次**整文件淘汰
/// 重写(此前逐条路径在满额后每条都读全文件 + 两遍反序列化 + 原子重写,
/// 把 Tokio blocking pool 打满,连带键盘写入无法调度)。
pub fn append_batch(dir: &Path, recs: &[PrivacyRecord]) -> io::Result<()> {
    append_batch_with_limits(dir, recs, PrivacyLogLimits::default())
}

fn write_generations() -> &'static std::sync::Mutex<HashMap<PathBuf, u64>> {
    static GENERATIONS: std::sync::LazyLock<std::sync::Mutex<HashMap<PathBuf, u64>>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
    &GENERATIONS
}

/// 请求开始时抓取当前全量清除代次。奇数是清除中，永不允许写入；偶数
/// 是可写代次。此短锁只读进程内状态，不等待磁盘。
pub fn write_generation(dir: &Path) -> u64 {
    write_generations()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(dir)
        .copied()
        .unwrap_or(0)
}

pub(super) fn accepts_write_generation(dir: &Path, expected: u64) -> bool {
    expected.is_multiple_of(2) && write_generation(dir) == expected
}

/// 代次只由持隐私日志锁的清除路径推进。
fn advance_write_generation(dir: &Path, delta: u64) {
    let mut generations = write_generations()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let generation = generations.entry(dir.to_path_buf()).or_default();
    *generation = generation.wrapping_add(delta);
}

/// 后台写入用固定的请求代次，避免全量清除后重新落盘旧正文。
pub fn append_batch_at_generation(
    dir: &Path,
    recs: &[PrivacyRecord],
    generation: u64,
) -> io::Result<()> {
    append_batch_with_writer(
        dir,
        recs,
        PrivacyLogLimits::default(),
        Some(generation),
        BoundLog::append_records_checked,
    )
}

/// 批量追加(可注入 limits;测试用小容量 / 小批次)。
///
/// **空批零副作用**:不建目录、不建文件、不重写。
pub fn append_batch_with_limits(
    dir: &Path,
    recs: &[PrivacyRecord],
    limits: PrivacyLogLimits,
) -> io::Result<()> {
    append_batch_with_writer(dir, recs, limits, None, BoundLog::append_records_checked)
}

fn append_batch_with_writer(
    dir: &Path,
    recs: &[PrivacyRecord],
    limits: PrivacyLogLimits,
    generation: Option<u64>,
    append: impl FnOnce(
        &BoundLog,
        &[PrivacyRecord],
        Option<&super::jsonl::FileStamp>,
    ) -> io::Result<Option<super::jsonl::FileStamp>>,
) -> io::Result<()> {
    if recs.is_empty() {
        return Ok(());
    }
    let _g = lock().lock().unwrap_or_else(|e| e.into_inner());
    if generation.is_some_and(|expected| !accepts_write_generation(dir, expected)) {
        return Ok(());
    }
    let log = BoundLog::open(dir, EVENTS_FILE_NAME, true)?.expect("write directory exists");
    #[cfg(test)]
    test_observability::note_append_call(dir);
    // incoming 超容量:只保留**最新**的 cap 条(池容量是硬上限,不能被
    // 单次请求撑破);被截断的记录不落盘。未截断时零拷贝(Borrowed)。
    let written = truncate_incoming(recs, limits);
    let written: &[PrivacyRecord] = &written;
    let mut incoming = [0usize; 2];
    for r in written {
        incoming[Pool::of_action(&r.action).index()] += 1;
    }
    let bytes = written.iter().try_fold(0usize, |total, record| {
        Ok::<_, io::Error>(total.saturating_add(encoded_line_len(record)?))
    })?;
    let before_fit = log.file_stamp()?;
    if !super::jsonl::stamped_file_and_lines_fit(
        before_fit.as_ref(),
        bytes,
        PRIVACY_MAX_FILE_BYTES,
    )? {
        return rewrite_for_byte_quota(dir, &log, recs, std::iter::empty(), limits, true)
            .map(|_| ());
    }
    // 满额判定用 per-dir 计数缓存(不读盘);淘汰计划用盘上物理行数。
    let (mut cached, mut stamp) = cached_counts(dir, &log, before_fit.clone())?;
    if !super::jsonl::same_optional_stamp(before_fit.as_ref(), stamp.as_ref()) {
        return Err(io::Error::other(
            "gateway privacy log changed during quota check",
        ));
    }
    let tokenized_full = cached.records[0] as usize + incoming[0] > limits.cap(Pool::Tokenized);
    let warned_full = cached.records[1] as usize + incoming[1] > limits.cap(Pool::Warned);
    if tokenized_full || warned_full {
        evict_and_rewrite(dir, &log, written, limits)?;
        (cached, stamp) = cached_counts(dir, &log, log.file_stamp()?)?;
    }
    let result = append(&log, written, stamp.as_ref());
    match result {
        Ok(Some(stamp)) => {
            cached.records[0] += incoming[0] as u64;
            cached.records[1] += incoming[1] as u64;
            set_count(dir, &log, stamp, cached);
        }
        Ok(None) => invalidate_count_cache(dir),
        Err(error) => {
            invalidate_count_cache(dir);
            return Err(error);
        }
    }
    #[cfg(test)]
    if !written.is_empty() {
        // 完成锚:只在真实 append Ok 且本批确有记录时推进(空批不伪报)。
        test_observability::note_append_ok(dir, test_observability::WatchKind::Tokenize);
    }
    Ok(())
}

/// incoming 超过池容量时只保留**最新**的 cap 条(池容量是硬上限)。
///
/// **零拷贝**:绝大多数请求不超容量 → 返回 `Cow::Borrowed`(不克隆整批
/// `PrivacyRecord`,更不克隆其中的 original / token 串);只有真发生截断
/// 才付一次克隆代价(返回 `Cow::Owned`)。
///
/// 逐池保留:从批尾往前扫,每池保留到 cap 条为止 —— 留下的都是该池最新
/// 的记录,批内相对顺序不变。被截断的记录**不落盘**(其 token 也不计入
/// 幸存集合)。
fn truncate_incoming<'a>(
    recs: &'a [PrivacyRecord],
    limits: PrivacyLogLimits,
) -> Cow<'a, [PrivacyRecord]> {
    // 先只数条数(零分配):两个池都没超容量就直接借用原批。
    let mut counts = [0usize; 2];
    for r in recs {
        counts[Pool::of_action(&r.action).index()] += 1;
    }
    if counts[0] <= limits.cap(Pool::Tokenized) && counts[1] <= limits.cap(Pool::Warned) {
        return Cow::Borrowed(recs);
    }
    // 超容量:逐池只保留**最新**的 cap 条(反向扫描,末尾再翻回原序)。
    let mut kept = [0usize; 2];
    let mut out: Vec<PrivacyRecord> = Vec::with_capacity(recs.len());
    for r in recs.iter().rev() {
        let pool = Pool::of_action(&r.action);
        let idx = pool.index();
        if kept[idx] >= limits.cap(pool) {
            continue;
        }
        kept[idx] += 1;
        out.push(r.clone());
    }
    out.reverse();
    Cow::Owned(out)
}

/// 追加一条恢复 patch 行(不计数:5000 条上限的语义是记录数)。
pub fn append_restore(dir: &Path, token: &str, ts: &str, count: u64) -> io::Result<()> {
    append_restore_with_request_id(dir, token, ts, count, None)
}

/// 带请求关联的恢复 patch(2026-10-26 Task 6,spec §10.2):`request_id`
/// 把 patch 挂到请求事件流(请求事件 = 明细 = patch 三方一致),旧调用
/// 方经 [`append_restore`] 传 None,wire 形状不变(skip_none)。
pub fn append_restore_with_request_id(
    dir: &Path,
    token: &str,
    ts: &str,
    count: u64,
    request_id: Option<&str>,
) -> io::Result<()> {
    append_restores_with_request_id(dir, &[(token.to_string(), count)], ts, request_id)
}

/// 同一响应的恢复 patch 一次取锁、一次打开文件;空批零副作用。
pub fn append_restores_with_request_id(
    dir: &Path,
    restored: &[(String, u64)],
    ts: &str,
    request_id: Option<&str>,
) -> io::Result<()> {
    append_restores(dir, restored, ts, request_id, None)
}

fn append_restores(
    dir: &Path,
    restored: &[(String, u64)],
    ts: &str,
    request_id: Option<&str>,
    generation: Option<u64>,
) -> io::Result<()> {
    if restored.is_empty() {
        return Ok(());
    }
    let _g = lock().lock().unwrap_or_else(|e| e.into_inner());
    if generation.is_some_and(|expected| !accepts_write_generation(dir, expected)) {
        return Ok(());
    }
    let log = BoundLog::open(dir, EVENTS_FILE_NAME, true)?.expect("write directory exists");
    #[cfg(test)]
    test_observability::note_append_call(dir);
    let patches = || {
        restored.iter().map(|(token, count)| RestorePatch {
            record_type: "restore".into(),
            token: token.clone(),
            ts: ts.to_string(),
            count: *count,
            request_id: request_id.map(str::to_string),
        })
    };
    let bytes = patches().try_fold(0usize, |total, patch| {
        Ok::<_, io::Error>(total.saturating_add(encoded_line_len(&patch)?))
    })?;
    let before_fit = log.file_stamp()?;
    let result = if !super::jsonl::stamped_file_and_lines_fit(
        before_fit.as_ref(),
        bytes,
        PRIVACY_MAX_FILE_BYTES,
    )? {
        rewrite_for_byte_quota(dir, &log, &[], patches(), PrivacyLogLimits::default(), true)
    } else {
        let (mut counts, stamp) = cached_counts(dir, &log, before_fit.clone())?;
        if !super::jsonl::same_optional_stamp(before_fit.as_ref(), stamp.as_ref()) {
            return Err(io::Error::other(
                "gateway privacy log changed during quota check",
            ));
        }
        if counts.patches.saturating_add(restored.len()) > PRIVACY_MAX_RESTORE_PATCH_LINES {
            compact_restore_patches(dir, &log, patches().collect()).map(|_| true)
        } else {
            let patches: Vec<_> = patches().collect();
            let result = log.append_records_checked(&patches, stamp.as_ref());
            match &result {
                Ok(Some(stamp)) => {
                    counts.patches += patches.len();
                    set_count(dir, &log, stamp.clone(), counts);
                }
                _ => invalidate_count_cache(dir),
            }
            result.map(|_| true)
        }
    };
    #[cfg(test)]
    if matches!(result, Ok(true)) {
        // 完成锚:真实 append Ok 才推进(restore 批非空 —— 空批上方已早退)。
        test_observability::note_append_ok(dir, test_observability::WatchKind::Restore);
    }
    result.map(|_| ())
}

/// 恢复记账复用原请求的清除代次，禁止旧响应给新记录加恢复次数。
pub fn append_restores_at_generation(
    dir: &Path,
    restored: &[(String, u64)],
    ts: &str,
    request_id: Option<&str>,
    generation: u64,
) -> io::Result<()> {
    append_restores(dir, restored, ts, request_id, Some(generation))
}

/// 保留近期逐请求明细，较旧的 patch 按仍有记录的令牌汇总。读侧仍按
/// 视图最后的同令牌记录挂补丁，过滤和聚合的口径保持一致。
fn compact_restore_patches(
    dir: &Path,
    log: &BoundLog,
    incoming: Vec<RestorePatch>,
) -> io::Result<()> {
    rewrite_for_byte_quota(
        dir,
        log,
        &[],
        incoming.into_iter(),
        PrivacyLogLimits::default(),
        false,
    )
    .map(|_| ())
}

struct QuotaPlan<'a> {
    retained: Vec<(String, PrivacyRecord)>,
    incoming: Vec<&'a PrivacyRecord>,
    patches: Vec<RestorePatch>,
}

fn rewrite_for_byte_quota(
    dir: &Path,
    log: &BoundLog,
    incoming: &[PrivacyRecord],
    incoming_patches: impl Iterator<Item = RestorePatch>,
    limits: PrivacyLogLimits,
    reclaim: bool,
) -> io::Result<bool> {
    let initial = log.file_stamp()?;
    let plan = plan_byte_quota(log, incoming, incoming_patches, limits, None, reclaim)?;
    let after_read = log.file_stamp()?;
    if !super::jsonl::same_optional_stamp(initial.as_ref(), after_read.as_ref()) {
        return Err(io::Error::other(
            "gateway privacy log changed during quota read",
        ));
    }
    // 例如告警记录没有空间时，现有文件已合法，不为一次放不下的追加重写。
    let has_append = if incoming.is_empty() {
        !plan.patches.is_empty()
    } else {
        !plan.incoming.is_empty()
    };
    if reclaim && !has_append && log.file_len()? <= PRIVACY_MAX_FILE_BYTES as u64 {
        return Ok(false);
    }
    write_quota_plan(dir, log, &plan)?;
    #[cfg(test)]
    if !plan.incoming.is_empty() {
        test_observability::note_append_ok(dir, test_observability::WatchKind::Tokenize);
    }
    Ok(true)
}

/// 按新旧记录字节数决定幸存集合，再在剩余空间内保存恢复计数和近期明细。
/// 旧文件超额时，扫描过程只在内存保留各池配额内的最新候选记录。
fn plan_byte_quota<'a>(
    log: &BoundLog,
    incoming: &'a [PrivacyRecord],
    incoming_patches: impl Iterator<Item = RestorePatch>,
    limits: PrivacyLogLimits,
    clear: Option<(&PrivacyFilter, &TimeWindow, Option<&str>)>,
    reclaim: bool,
) -> io::Result<QuotaPlan<'a>> {
    let legacy_overflow = log.file_len()? > PRIVACY_MAX_FILE_BYTES as u64;
    let now = chrono::Utc::now();
    let mut candidates = [VecDeque::new(), VecDeque::new()];
    let mut pool_bytes = [0usize; 2];
    let mut ordinal = 0;
    scan_event_lines(log, |line| {
        let Ok(Line::Rec(record)) = serde_json::from_str::<Line>(line) else {
            return;
        };
        let size = line.len() + 1;
        if size > PRIVACY_MAX_FILE_BYTES
            || is_expired(&record.ts, now)
            || clear.is_some_and(|(filter, window, query)| {
                matches_for_delete(filter, window, query, &record)
            })
        {
            return;
        }
        let pool = Pool::of_action(&record.action);
        let rows = &mut candidates[pool.index()];
        let bytes = &mut pool_bytes[pool.index()];
        while *bytes + size > PRIVACY_MAX_FILE_BYTES
            || (legacy_overflow && rows.len() >= limits.cap(pool))
        {
            let (_, old_line, _): (_, String, _) = rows.pop_front().expect("超额池含旧记录");
            *bytes -= old_line.len() + 1;
        }
        rows.push_back((ordinal, line.to_owned(), record));
        ordinal += 1;
        *bytes += size;
    })?;
    let mut rows: Vec<_> = candidates.into_iter().flatten().collect();
    rows.sort_unstable_by_key(|(ordinal, _, _)| *ordinal);

    let mut new = Vec::new();
    let mut drop = HashSet::new();
    let mut bytes = 0;
    // 先给真实令牌化明细留位，告警只能使用共享配额内剩余的空间。
    for pool in [Pool::Tokenized, Pool::Warned] {
        let batch_start = new.len();
        for (index, record) in incoming.iter().enumerate().rev() {
            if Pool::of_action(&record.action) != pool {
                continue;
            }
            let size = encoded_line_len(record)?;
            if size <= PRIVACY_MAX_FILE_BYTES - bytes {
                bytes += size;
                new.push((index, record));
                if new.len() - batch_start == limits.cap(pool) {
                    break;
                }
            }
        }
        let new_and_earlier_bytes = bytes;
        let rec_lines: Vec<_> = rows
            .iter()
            .enumerate()
            .filter(|(_, (_, _, record))| Pool::of_action(&record.action) == pool)
            .map(|(index, (_, _, record))| (index, record))
            .collect();
        drop.extend(count_evictions(
            &rec_lines,
            new[batch_start..].iter().map(|(_, record)| *record),
            limits,
        ));
        bytes += rec_lines
            .iter()
            .filter(|(index, _)| !drop.contains(index))
            .map(|(index, _)| rows[*index].1.len() + 1)
            .sum::<usize>();
        if bytes <= PRIVACY_MAX_FILE_BYTES {
            continue;
        }
        let target = if reclaim {
            // 已获准的本批内容不得因软目标被淘汰。若最新既有令牌化记录
            // 仍可和它们同存，也保护该条记录免受额外腾位影响。
            let latest_bytes = if pool == Pool::Tokenized {
                rec_lines
                    .iter()
                    .rev()
                    .find(|(index, _)| !drop.contains(index))
                    .map_or(0, |(index, _)| rows[*index].1.len() + 1)
            } else {
                0
            };
            let latest_bytes = if new_and_earlier_bytes + latest_bytes <= PRIVACY_MAX_FILE_BYTES {
                latest_bytes
            } else {
                0
            };
            (PRIVACY_MAX_FILE_BYTES - PRIVACY_RECLAIM_BYTES)
                .max(new_and_earlier_bytes + latest_bytes)
                .min(PRIVACY_MAX_FILE_BYTES)
        } else {
            PRIVACY_MAX_FILE_BYTES
        };
        let mut newest = HashMap::new();
        for (index, record) in &rec_lines {
            if !drop.contains(index) {
                newest.insert(identity_of(record, std::convert::identity), *index);
            }
        }
        for (_, record) in &new[batch_start..] {
            newest.insert(identity_of(record, std::convert::identity), usize::MAX);
        }
        // 既有同身份旧副本优先，最后才按旧到新腾字节。
        for duplicates_only in [true, false] {
            drop_rows_until_fit(
                &rows,
                &newest,
                &mut drop,
                &mut bytes,
                target,
                pool,
                duplicates_only,
            );
        }
    }
    new.sort_unstable_by_key(|(index, _)| *index);
    let retained: Vec<_> = rows
        .into_iter()
        .enumerate()
        .filter_map(|(index, (_, line, record))| (!drop.contains(&index)).then_some((line, record)))
        .collect();
    let incoming: Vec<_> = new.into_iter().map(|(_, record)| record).collect();
    let tokens: HashSet<_> = retained
        .iter()
        .map(|(_, record)| record)
        .chain(incoming.iter().copied())
        .filter_map(|record| record.token.as_deref())
        .collect();
    let mut patch_budget = PRIVACY_MAX_FILE_BYTES - bytes;
    if reclaim {
        // 小空间仍保留一半以上给恢复计数，其余用于摊销下一轮重写。
        patch_budget -= PRIVACY_RECLAIM_BYTES.min(patch_budget / 2);
    }
    let patches = budget_restore_patches(log, &tokens, incoming_patches, patch_budget)?;
    Ok(QuotaPlan {
        retained,
        incoming,
        patches,
    })
}

fn write_quota_plan(dir: &Path, log: &BoundLog, plan: &QuotaPlan<'_>) -> io::Result<()> {
    log.rewrite_with(|writer| {
        for (line, _) in &plan.retained {
            writer.write_all(line.as_bytes())?;
            writer.write_all(b"\n")?;
        }
        for record in &plan.incoming {
            serde_json::to_writer(&mut *writer, record).map_err(io::Error::other)?;
            writer.write_all(b"\n")?;
        }
        for patch in &plan.patches {
            serde_json::to_writer(&mut *writer, patch).map_err(io::Error::other)?;
            writer.write_all(b"\n")?;
        }
        // 刷盘替换前再核对实际长度，避免编码或保留策略未来变化时违反硬上限。
        writer.flush()?;
        if writer.get_ref().metadata()?.len() > PRIVACY_MAX_FILE_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "privacy JSONL byte quota exceeded",
            ));
        }
        Ok(())
    })?;
    #[cfg(test)]
    test_observability::note_rewrite(dir);
    invalidate_count_cache(dir);
    Ok(())
}

fn drop_rows_until_fit(
    rows: &[(usize, String, PrivacyRecord)],
    newest: &HashMap<IdentityKey<&str>, usize>,
    drop: &mut HashSet<usize>,
    bytes: &mut usize,
    target: usize,
    pool: Pool,
    duplicates_only: bool,
) {
    for (index, (_, line, record)) in rows.iter().enumerate() {
        if *bytes <= target {
            break;
        }
        if Pool::of_action(&record.action) == pool
            && (!duplicates_only
                || newest.get(&identity_of(record, std::convert::identity)) != Some(&index))
            && drop.insert(index)
        {
            *bytes -= line.len() + 1;
        }
    }
}

#[derive(Default)]
struct RestoreSummary {
    count: u64,
    latest_ts: Option<String>,
    reset_ts: Option<String>,
}

impl RestoreSummary {
    fn ts_bytes(&self) -> usize {
        self.latest_ts.as_ref().map_or(0, String::len)
            + self.reset_ts.as_ref().map_or(0, String::len)
    }

    fn absorb(&mut self, patch: RestorePatch) {
        self.count = self.count.saturating_add(patch.count);
        if chrono::DateTime::parse_from_rfc3339(&patch.ts).is_err() {
            self.reset_ts = Some(patch.ts.clone());
        }
        if patch_ts_is_newer(&patch.ts, self.latest_ts.as_deref()) {
            self.latest_ts = Some(patch.ts);
        }
    }

    fn into_patches(self, token: &str) -> Vec<RestorePatch> {
        let Some(ts) = self.latest_ts else {
            return Vec::new();
        };
        let patch = |ts, count| RestorePatch {
            record_type: "restore".into(),
            token: token.into(),
            ts,
            count,
            request_id: None,
        };
        let mut rows = Vec::new();
        // 无效旧时间曾重置比较基线；保留一次零计数重置。
        if let Some(reset) = self.reset_ts.filter(|reset| *reset != ts) {
            rows.push(patch(reset, 0));
        }
        rows.push(patch(ts, self.count));
        rows
    }
}

fn budget_restore_patches(
    log: &BoundLog,
    live_tokens: &HashSet<&str>,
    incoming: impl Iterator<Item = RestorePatch>,
    budget: usize,
) -> io::Result<Vec<RestorePatch>> {
    if budget == 0 || live_tokens.is_empty() {
        return Ok(Vec::new());
    }
    let mut summaries = BTreeMap::<&str, RestoreSummary>::new();
    let mut recent = VecDeque::<(RestorePatch, usize)>::new();
    let mut bytes = 0;
    let mut summary_payload_bytes = 0;
    let mut visit = |patch: RestorePatch, size| {
        if !live_tokens.contains(patch.token.as_str()) {
            return;
        }
        recent.push_back((patch, size));
        bytes += size;
        while bytes > budget || recent.len() > PRIVACY_RECENT_RESTORE_PATCH_LINES {
            let (patch, size) = recent.pop_front().expect("恢复明细账本非空");
            bytes -= size;
            let token = *live_tokens
                .get(patch.token.as_str())
                .expect("补丁令牌仍存活");
            let summary = summaries.entry(token).or_default();
            summary_payload_bytes -= summary.ts_bytes();
            // 旧日志可以含多个巨大的无效时间戳。统一约束汇总持有的正文，
            // 已有可用时间戳的汇总仍累加该补丁的次数。
            if summary
                .ts_bytes()
                .saturating_add(patch.ts.len().saturating_mul(2))
                <= budget - summary_payload_bytes
            {
                summary.absorb(patch);
            } else {
                summary.count = summary.count.saturating_add(patch.count);
            }
            summary_payload_bytes += summary.ts_bytes();
        }
    };
    scan_event_lines(log, |line| {
        if let Ok(Line::Patch(patch)) = serde_json::from_str::<Line>(line) {
            visit(patch, line.len() + 1);
        }
    })?;
    for patch in incoming {
        let size = encoded_line_len(&patch)?;
        visit(patch, size);
    }
    // 汇总也使用同一个字节预算。先给已有汇总留位，再把需腾位的最旧
    // 逐请求补丁并入汇总。数字位数与旧时间变化可能影响实际长度。
    let mut summary_bytes = 0;
    let mut summarized = BTreeMap::new();
    for (token, summary) in summaries {
        let (patches, len) = summary_lines(token, &summary)?;
        summary_bytes += len;
        summarized.insert(token, (summary, patches, len));
    }
    // 没有空间容纳全部汇总时，保留当前可写的近期明细和能容纳的汇总。
    while summary_bytes <= budget && bytes + summary_bytes > budget {
        let (patch, len) = recent.pop_front().expect("汇总之外需要腾出明细空间");
        bytes -= len;
        let token = *live_tokens
            .get(patch.token.as_str())
            .expect("补丁令牌仍存活");
        let (summary, rows, row_bytes) = summarized.entry(token).or_default();
        summary_bytes -= *row_bytes;
        summary.absorb(patch);
        (*rows, *row_bytes) = summary_lines(token, summary)?;
        summary_bytes += *row_bytes;
    }
    let mut remaining = budget - bytes;
    let mut output = Vec::new();
    for (_, (_, rows, len)) in summarized {
        if len <= remaining
            && output.len() + rows.len() + recent.len() <= PRIVACY_MAX_RESTORE_PATCH_LINES
        {
            remaining -= len;
            output.extend(rows);
        }
    }
    output.extend(recent.into_iter().map(|(patch, _)| patch));
    Ok(output)
}

fn summary_lines(token: &str, summary: &RestoreSummary) -> io::Result<(Vec<RestorePatch>, usize)> {
    let rows = RestoreSummary {
        count: summary.count,
        latest_ts: summary.latest_ts.clone(),
        reset_ts: summary.reset_ts.clone(),
    }
    .into_patches(token);
    let bytes = rows.iter().try_fold(0usize, |total, patch| {
        Ok::<_, io::Error>(total.saturating_add(encoded_line_len(patch)?))
    })?;
    Ok((rows, bytes))
}

/// 满额淘汰 + 整文件原子重写(一次批量调用**最多一次**重写)。
///
/// **双池独立配额(2026-10-26 Task 5,spec §10.2)**:按各池的既有记录与
/// incoming 合计判定超额(`warned` → 500 / 其它 → 5000),淘汰选择集限
/// 同池记录,另一池既有超额也会顺带收敛。warned 池爆满不得挤掉容量内的
/// tokenized 历史。过期行两类都顺手物理清除,只有同池过期行计入腾位。
///
/// **腾位目标(批量语义,2026-11)**:幸存条数 = cap - max(批量, 本批
/// incoming 条数)—— 腾出**整批**余量(后续追加在余量内不再触发重写),
/// 同时保证「幸存 + 本批 incoming ≤ cap」。逐条语义(批量 = 1)退化为
/// 既有行为(每次只腾 1 条)。
///
/// **重放优先(2026-10-24 v2)**:Agent 每个请求都重发完整对话历史,同一
/// 内容会被反复记录。纯 FIFO 会让上限在几十分钟内被同一份内容
/// 的重放占满,把**只出现过一次**的内容挤出去。因此淘汰顺序改为:
///   1. 过期记录(恒淘汰);
///   2. **有更新副本的旧记录**(同一身份 = agent / route / category /
///      action / content_kind / decision_reason / app_version / protocol
///      / confidence / original,最新一条恒保留),最旧→最新;
///   3. 仍不够再退回 FIFO(最旧→最新)。
/// 这样上限承载的是内容多样性,90 天窗口才不会退化成「最近几十分钟」。
///
/// **incoming 参与最新副本判定**(2026-10-24 review 阻塞-3):**本批全部**
/// incoming 都算作各自身份的最新副本,否则满 5000 条唯一记录时重放一条
/// 已存在身份,淘汰器看不到 incoming 将成为更新副本,会先 FIFO 删掉最旧
/// 的唯一记录,再写入重复副本 —— 唯一历史被重放挤掉,违背内容多样性优先。
fn evict_and_rewrite(
    dir: &Path,
    log: &BoundLog,
    incoming: &[PrivacyRecord],
    limits: PrivacyLogLimits,
) -> io::Result<()> {
    // 每行只解析一次，保留原行以便幸存记录原样写回。
    let initial = log.file_stamp()?;
    let mut rows = Vec::new();
    scan_event_lines(log, |line| {
        if let Ok(parsed) = serde_json::from_str::<Line>(line) {
            rows.push((line.to_owned(), parsed));
        }
    })?;
    let rec_lines: Vec<_> = rows
        .iter()
        .enumerate()
        .filter_map(|(idx, (_, parsed))| match parsed {
            Line::Rec(record) => Some((idx, record)),
            Line::Patch(_) => None,
        })
        .collect();
    let drop = count_evictions(&rec_lines, incoming.iter(), limits);
    // 收集被淘汰 / 幸存 Rec 的 token 集(令牌内容寻址:被淘汰 token 若仍
    // 存在于幸存记录,其 patch 不得随淘汰误删)。
    let mut drop_tokens = HashSet::new();
    let mut surviving_tokens = HashSet::new();
    for (idx, r) in &rec_lines {
        let Some(t) = &r.token else { continue };
        if drop.contains(idx) {
            drop_tokens.insert(t.as_str());
        } else {
            surviving_tokens.insert(t.as_str());
        }
    }
    // incoming 即将写入,它的 token 也算幸存(2026-10-24 review 阻塞-2):
    // 同 token 重放时,被淘汰的旧副本会让 token 落进 `drop_tokens`;若不计
    // incoming,其 restore patch 会被当孤儿删除,新副本恢复计数与时间清零。
    for r in incoming {
        if let Some(t) = &r.token {
            surviving_tokens.insert(t.as_str());
        }
    }
    // 两个令牌集合借用原记录，保留的行直接写入临时文件。
    let after_read = log.file_stamp()?;
    if !super::jsonl::same_optional_stamp(initial.as_ref(), after_read.as_ref()) {
        return Err(io::Error::other(
            "gateway privacy log changed during quota read",
        ));
    }
    log.rewrite_with(|writer| {
        for (idx, (line, parsed)) in rows.iter().enumerate() {
            match parsed {
                Line::Rec(_) => {
                    if drop.contains(&idx) {
                        continue;
                    }
                }
                Line::Patch(p) => {
                    // 幸存记录仍有此令牌时保留补丁，读侧按同令牌合并。
                    if drop_tokens.contains(p.token.as_str())
                        && !surviving_tokens.contains(p.token.as_str())
                    {
                        continue;
                    }
                }
            }
            writer.write_all(line.as_bytes())?;
            writer.write_all(b"\n")?;
        }
        Ok(())
    })?;
    #[cfg(test)]
    test_observability::note_rewrite(dir);
    invalidate_count_cache(dir);
    Ok(())
}

fn count_evictions<'a>(
    rec_lines: &[(usize, &'a PrivacyRecord)],
    incoming: impl Iterator<Item = &'a PrivacyRecord> + Clone,
    limits: PrivacyLogLimits,
) -> HashSet<usize> {
    let now = chrono::Utc::now();
    let mut drop: HashSet<usize> = HashSet::new();
    // 过期行两类都顺手清;只有同池过期行计入本次腾位(见下方同池循环)。
    for (idx, r) in rec_lines {
        if is_expired(&r.ts, now) {
            drop.insert(*idx);
        }
    }
    for pool in [Pool::Tokenized, Pool::Warned] {
        let cap = limits.cap(pool);
        let n = rec_lines
            .iter()
            .filter(|(_, r)| Pool::of_action(&r.action) == pool)
            .count();
        let m = incoming
            .clone()
            .filter(|r| Pool::of_action(&r.action) == pool)
            .count();
        if n + m <= cap {
            continue; // 本池未满:不腾位(过期行已顺手清掉)
        }
        // 幸存目标:腾出整批余量,且保证「幸存 + 本批 incoming ≤ cap」。
        let survivors_target = cap.saturating_sub(limits.batch(pool).max(m));
        let mut remaining = n.saturating_sub(survivors_target);
        // 同池过期行计入本次腾位。
        for (idx, r) in rec_lines {
            if drop.contains(idx) && Pool::of_action(&r.action) == pool {
                remaining = remaining.saturating_sub(1);
            }
        }
        // 过期记录不算**有效身份**的最新副本:否则一条过期的新副本会让仍有效
        // 的旧副本被误判成「有更新副本」而一起删掉。身份含 action,不同池天然
        // 互不成为副本;同池限制写在这里只是让意图显式。
        let mut newest = HashMap::new();
        for (idx, r) in rec_lines {
            if !drop.contains(idx) && Pool::of_action(&r.action) == pool {
                newest.insert(identity_of(r, std::convert::identity), *idx);
            }
        }
        // incoming 是最新副本(它不在盘上,用哨兵下标占位):盘上同身份的旧
        // 记录因此成为「有更新副本的旧记录」,优先出列。**本批全部
        // incoming** 都参与判定(批内同身份的多条都算最新副本)。
        for r in incoming
            .clone()
            .filter(|r| Pool::of_action(&r.action) == pool)
        {
            newest.insert(identity_of(r, std::convert::identity), usize::MAX);
        }
        // 重放优先:有更新副本的旧记录先出列(限同池)。
        for (idx, r) in rec_lines {
            if remaining == 0 {
                break;
            }
            if drop.contains(idx) || Pool::of_action(&r.action) != pool {
                continue;
            }
            if newest.get(&identity_of(r, std::convert::identity)) != Some(idx) {
                drop.insert(*idx);
                remaining -= 1;
            }
        }
        // 没有重复可淘汰时退回 FIFO(限同池)。
        for (idx, r) in rec_lines {
            if remaining == 0 {
                break;
            }
            if Pool::of_action(&r.action) != pool {
                continue;
            }
            if drop.insert(*idx) {
                remaining -= 1;
            }
        }
    }
    drop
}

fn scan_event_lines(log: &BoundLog, visit: impl FnMut(&str)) -> io::Result<()> {
    log.scan_lines_bounded(PRIVACY_MAX_FILE_BYTES, visit)
}

fn read_bound_lines(log: &BoundLog) -> io::Result<Vec<String>> {
    let mut lines = Vec::new();
    scan_event_lines(log, |line| lines.push(line.to_owned()))?;
    Ok(lines)
}

#[cfg(test)]
fn read_lines(dir: &Path) -> io::Result<Vec<String>> {
    let Some(log) = BoundLog::open(dir, EVENTS_FILE_NAME, false)? else {
        return Ok(Vec::new());
    };
    read_bound_lines(&log)
}

fn is_expired(ts: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|t| (now - t.with_timezone(&chrono::Utc)).num_days() > PRIVACY_KEEP_DAYS as i64)
        .unwrap_or(false) // 解析失败不淘汰(保守)
}

/// patch 的 ts 是否比记录上已挂的 last_restore_ts 更新。RFC3339 混合精度
/// (`…05Z` vs `…05.123Z`)字典序不可靠,一律解析成 DateTime 比较;
/// 任一侧解析失败按「更新」处理(保守记最新)。
fn patch_ts_is_newer(patch_ts: &str, last: Option<&str>) -> bool {
    let Ok(new_ts) = chrono::DateTime::parse_from_rfc3339(patch_ts) else {
        return true;
    };
    match last {
        None => true,
        Some(old) => match chrono::DateTime::parse_from_rfc3339(old) {
            Ok(old_ts) => new_ts > old_ts,
            Err(_) => true,
        },
    }
}

fn earlier_ts(a: &str, b: &str) -> String {
    if patch_ts_is_newer(b, Some(a)) {
        a.to_string()
    } else {
        b.to_string()
    }
}

fn later_ts(a: &str, b: &str) -> String {
    if patch_ts_is_newer(b, Some(a)) {
        b.to_string()
    } else {
        a.to_string()
    }
}

/// 过滤条件(明细查询 / 选择性清除共用)。
///
/// **维度字段**(agent / category / action / route_entry)精确匹配;
/// **时间窗**(since / until)是 RFC3339 边界,语义 = 记录 ts 落在**闭开
/// 区间 `[since, until)`**(since 含、until 不含 —— 相邻窗口首尾相接不
/// 重不漏)。
///
/// **读取侧**(明细查询 / 统计)**忽略解析失败的时间边界**(不当错误、
/// 不 fail-closed 拒绝查询):命令只服务**本机设置页**的只读统计视图,
/// 一次手滑的边界串只意味着"这一侧不设限",把它升级成错误会把一次输入
/// 失误放大成"整个统计不可用";另一侧的有效边界仍然生效,语义仍自洽。
/// 忽略边界**不**放松任何隐私约束 —— 明细仍然只经 IPC 进本机设置页,
/// 聚合仍然只带计数与维度标识。
///
/// **删除侧相反**(2026-10-24 review):非法 `since` / `until` 必须拒绝,
/// 否则「不设限」会让选择性清空退化成全量清空 —— 见
/// `invalid_time_boundary` / `clear_filtered`。
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct PrivacyFilter {
    pub agent: Option<String>,
    pub category: Option<String>,
    pub action: Option<String>,
    pub route_entry: Option<String>,
    /// 置信度(2026-10-24 v2;2026-10-26 Task 5 扩词表):`named` = 具名
    /// secret/PII 规则(全部非高熵,含 v2 细分);`heuristic` = 高熵兜底
    /// (`entropy-string`);`named_secret` / `validated_pii` / `pattern_pii`
    /// 只匹配显式带该值的 v2 记录(旧记录不推断细分,spec §11)。与
    /// action 正交 —— strict 档下高熵命中也会被令牌化,只按 action 分流
    /// 挡不住这部分噪声。
    pub confidence: Option<String>,
    /// 内容类型(2026-10-26 Task 5):`content_kind_label` 词表精确匹配;
    /// 旧记录无此字段,永不命中(不推断)。
    pub content_kind: Option<String>,
    /// 决策短码(2026-10-26 Task 5)精确匹配;旧记录永不命中。
    pub decision_reason: Option<String>,
    /// 应用版本(2026-10-26 Task 5)精确匹配;旧记录永不命中。
    pub app_version: Option<String>,
    /// 入站协议(2026-10-26 Task 5,`request_log::protocol_label` 词表)
    /// 精确匹配;旧记录永不命中。
    pub protocol: Option<String>,
    /// 搜索词(2026-10-24 v2):对**原文 / 令牌**做大小写不敏感的子串匹配。
    /// 只在本机设置页查询路径使用,不进日志、不出本机。
    pub query: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
}

impl std::fmt::Debug for PrivacyFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrivacyFilter")
            .field("agent", &self.agent)
            .field("category", &self.category)
            .field("action", &self.action)
            .field("route_entry", &self.route_entry)
            .field("confidence", &self.confidence)
            .field("content_kind", &self.content_kind)
            .field("decision_reason", &self.decision_reason)
            .field("app_version", &self.app_version)
            .field("protocol", &self.protocol)
            .field("query", &self.query.as_ref().map(|_| "<redacted>"))
            .field("since", &self.since)
            .field("until", &self.until)
            .finish()
    }
}

impl PrivacyFilter {
    /// 归一化搜索词:trim + 小写;空白 = 无搜索(与「无过滤」同语义)。
    fn normalized_query(&self) -> Option<String> {
        self.query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase)
    }

    /// 全空 = 无过滤(全量)。**query / confidence 与新维度必须计入**:
    /// `gateway_privacy_clear` 以 `is_empty()` 区分「全量清空」与「选择性
    /// 清除」,漏掉任一新维度都会把「按搜索词清空」退化成「清空全部」。
    pub fn is_empty(&self) -> bool {
        self.agent.is_none()
            && self.category.is_none()
            && self.action.is_none()
            && self.route_entry.is_none()
            && self.confidence.is_none()
            && self.content_kind.is_none()
            && self.decision_reason.is_none()
            && self.app_version.is_none()
            && self.protocol.is_none()
            && self.normalized_query().is_none()
            // 边界:缺省 / 空白 = 不设限;**非空但非法 = 有筛选意图**。
            // 旧口径按 `parse_boundary` 判 None,把「传了但解析不了」当成
            // 「不设限」,删除侧会退化成全量清空(2026-10-24 review 阻塞-2)。
            && !boundary_is_present(self.since.as_deref())
            && !boundary_is_present(self.until.as_deref())
    }

    /// **删除路径专用**:返回「传了非空串但解析失败」的边界名。
    ///
    /// 读取侧忽略坏边界的口径不变(见类型注释);删除侧不能沿用 ——
    /// 把非法 `since` 当成「不设限」会让「清空当前筛选」退化成全量清空,
    /// 在有其它维度时退化成「删该维度的全部时间范围」(2026-10-24 review
    /// 阻塞-2)。调用方(命令壳 / `clear_filtered`)据此 fail-closed。
    pub fn invalid_time_boundary(&self) -> Option<&'static str> {
        if boundary_is_invalid(self.since.as_deref()) {
            return Some("since");
        }
        if boundary_is_invalid(self.until.as_deref()) {
            return Some("until");
        }
        None
    }

    /// 维度字段精确匹配 + 搜索词(不含时间窗)。
    fn matches_dimensions(&self, r: &PrivacyRecord, query: Option<&str>) -> bool {
        if let Some(v) = &self.agent {
            if &r.agent != v {
                return false;
            }
        }
        if let Some(v) = &self.category {
            if &r.category != v {
                return false;
            }
        }
        if let Some(v) = &self.action {
            if &r.action != v {
                return false;
            }
        }
        if let Some(v) = &self.route_entry {
            if &r.route_entry != v {
                return false;
            }
        }
        if let Some(v) = &self.confidence {
            let eff = effective_confidence(r);
            match v.as_str() {
                "heuristic" if eff != "heuristic" => return false,
                "named" if eff == "heuristic" => return false,
                "heuristic" | "named" => {}
                // v2 细粒度词只认显式声明:旧记录(无 confidence 键)不得
                // 被推断成某个细分结论。
                "named_secret" | "validated_pii" | "pattern_pii"
                    if r.confidence.as_deref() != Some(v.as_str()) =>
                {
                    return false;
                }
                "named_secret" | "validated_pii" | "pattern_pii" => {}
                // 未知值 fail-closed:过滤条件写错绝不能退化成「匹配全部」
                // 再被选择性清除放大成误删。
                _ => return false,
            }
        }
        // 2026-10-26 Task 5 新维度:精确匹配,记录侧 None(旧记录)永不命中
        // —— 不推断,避免把升级前的记录误归入当前规则的结论。
        for (filter_v, record_v) in [
            (&self.content_kind, &r.content_kind),
            (&self.decision_reason, &r.decision_reason),
            (&self.app_version, &r.app_version),
            (&self.protocol, &r.protocol),
        ] {
            if let Some(v) = filter_v {
                if record_v.as_ref() != Some(v) {
                    return false;
                }
            }
        }
        if let Some(q) = query {
            let hit = r.original.to_lowercase().contains(q)
                || r.token
                    .as_deref()
                    .is_some_and(|t| t.to_lowercase().contains(q));
            if !hit {
                return false;
            }
        }
        true
    }
}

/// 解析后的时间窗(边界解析失败 = 该侧不设限)。
struct TimeWindow {
    since: Option<chrono::DateTime<chrono::Utc>>,
    until: Option<chrono::DateTime<chrono::Utc>>,
}

impl TimeWindow {
    fn new(since: Option<&str>, until: Option<&str>) -> Self {
        Self {
            since: parse_boundary(since),
            until: parse_boundary(until),
        }
    }

    fn unbounded(&self) -> bool {
        self.since.is_none() && self.until.is_none()
    }

    /// 记录是否落在 `[since, until)` 内。记录 ts 解析失败 → **保守保留**
    /// (与 `is_expired` 同款口径:解析失败不做丢弃判断);本仓写入的 ts
    /// 恒为 RFC3339,解析失败只可能来自被外部改写的文件。
    fn contains(&self, r: &PrivacyRecord) -> bool {
        if self.unbounded() {
            return true;
        }
        let Some(ts) = parse_boundary(Some(r.ts.as_str())) else {
            return true;
        };
        self.contains_parsed(ts)
    }

    /// **删除路径**专用:ts 解析失败 → 不命中(保护唯一副本)。
    ///
    /// 读路径的 `contains` 把解析失败视为「在窗口内」(保守**计入视图**),
    /// 但同一个 `true` 若用在 `clear_filtered` 就成了「保守**删除**」——
    /// 语义相反。这里单列一个判定:时间窗按删除口径只认可解析的 ts。
    fn contains_for_delete(&self, r: &PrivacyRecord) -> bool {
        if self.unbounded() {
            return true;
        }
        match parse_boundary(Some(r.ts.as_str())) {
            Some(ts) => self.contains_parsed(ts),
            None => false,
        }
    }

    fn contains_parsed(&self, ts: chrono::DateTime<chrono::Utc>) -> bool {
        if let Some(s) = self.since {
            if ts < s {
                return false;
            }
        }
        if let Some(u) = self.until {
            if ts >= u {
                return false;
            }
        }
        true
    }
}

/// RFC3339 边界解析;空串 / 非法串 = None(该侧不设限,见 `PrivacyFilter`)。
fn parse_boundary(raw: Option<&str>) -> Option<chrono::DateTime<chrono::Utc>> {
    let s = raw.map(str::trim).filter(|s| !s.is_empty())?;
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&chrono::Utc))
}

/// 边界**是否被主动传了**(缺省 / 空白 = 没传;非法串 = 传了但解析不了)。
fn boundary_is_present(raw: Option<&str>) -> bool {
    raw.map(str::trim).is_some_and(|s| !s.is_empty())
}

/// 是否「传了非空但解析失败」——删除侧据此 fail-closed。
fn boundary_is_invalid(raw: Option<&str>) -> bool {
    boundary_is_present(raw) && parse_boundary(raw).is_none()
}

/// 删除谓词(单一来源):维度匹配 + **删除口径**时间窗。`clear_filtered`
/// 与 `count_clearable` 共用,避免「计数按读口径、删除按删口径」两套语义。
fn matches_for_delete(
    filter: &PrivacyFilter,
    window: &TimeWindow,
    query: Option<&str>,
    record: &PrivacyRecord,
) -> bool {
    filter.matches_dimensions(record, query) && window.contains_for_delete(record)
}

/// 可清除记录数(2026-10-24 review):与 `clear_filtered` 的实际删除谓词
/// 同源,供清空确认文案与按钮禁用。
///
/// 入参应是 `filtered_records` 的结果(已排除 90 天过期记录),这样计数与
/// `clear_filtered` 返回的「可见删除数」严格一致:带时间窗时 ts 解析失败
/// 的记录读取侧可见(保守展示)、删除侧不命中(保护唯一副本),两者因此
/// 不同 —— 这正是 `raw_total` 不能拿来做确认文案的原因。
pub fn count_clearable(records: &[PrivacyRecord], filter: &PrivacyFilter) -> usize {
    // 删除侧会整体拒绝非法时间边界(零删除),所以这里也报 0 —— 不能按
    // 读取侧「该侧不设限」的口径夸大可删数。
    if filter.invalid_time_boundary().is_some() {
        return 0;
    }
    let window = TimeWindow::new(filter.since.as_deref(), filter.until.as_deref());
    let query = filter.normalized_query();
    count_clearable_prepared(records, filter, &window, query.as_deref())
}

fn count_clearable_prepared(
    records: &[PrivacyRecord],
    filter: &PrivacyFilter,
    window: &TimeWindow,
    query: Option<&str>,
) -> usize {
    records
        .iter()
        .filter(|record| matches_for_delete(filter, window, query, record))
        .count()
}

/// 持锁前提下的 load 实现(append / clear 已持锁,std Mutex 不可重入)。
///
/// **过滤先于 patch 合并**(顺序是语义的一部分,勿调换):先把不满足
/// 过滤条件的记录筛掉,再把 restore patch 挂到**幸存**记录的同 token
/// 记录上。若先合并后过滤,patch 会先挂到"已被筛掉的那条最新同 token
/// 记录"上,再随它一起被滤掉 —— 于是「按某个 agent / 时间窗看」时,
/// 该窗口内的恢复计数凭空消失(恢复率指标失真);先过滤后合并,恢复
/// 计数始终在**当前视图内**自洽(窗口内的同 token 记录拿到该视图内
/// 合并的 patch;patch 行本身不按时间窗再筛)。
///
/// 已知取舍:令牌是内容寻址的,同一 secret 多次命中会产生多条同 token
/// 记录;先过滤后合并时,一条**已被滤掉**的记录所对应的 patch 会改挂到
/// 幸存的同 token 记录上(视图内恢复计数按视图口径重算)。这是"视图
/// 口径优先"的刻意选择,与 spec §4.3 的合并规则(挂最近一条同 token
/// 记录)在**全量视图**下完全一致。
fn load_records_filtered_inner(
    dir: &Path,
    filter: &PrivacyFilter,
) -> io::Result<Vec<PrivacyRecord>> {
    let Some(log) = BoundLog::open(dir, EVENTS_FILE_NAME, false)? else {
        return Ok(Vec::new());
    };
    load_records_filtered_bound(&log, filter)
}

fn load_records_filtered_bound(
    log: &BoundLog,
    filter: &PrivacyFilter,
) -> io::Result<Vec<PrivacyRecord>> {
    let window = TimeWindow::new(filter.since.as_deref(), filter.until.as_deref());
    let query = filter.normalized_query();
    load_records_filtered_prepared(log, filter, &window, query.as_deref())
}

fn load_records_filtered_prepared(
    log: &BoundLog,
    filter: &PrivacyFilter,
    window: &TimeWindow,
    query: Option<&str>,
) -> io::Result<Vec<PrivacyRecord>> {
    let now = chrono::Utc::now();
    let matches = |record: &PrivacyRecord| {
        !is_expired(&record.ts, now)
            && filter.matches_dimensions(record, query)
            && window.contains(record)
    };
    let mut recs = Vec::new();
    let mut patches = Vec::new();
    if log.file_len()? > PRIVACY_MAX_FILE_BYTES as u64 {
        // 查询也可能在非 owner 进程，旧文件只做有界视图投影，不修改磁盘。
        let plan = plan_byte_quota(
            log,
            &[],
            std::iter::empty(),
            PrivacyLogLimits::default(),
            None,
            false,
        )?;
        recs.extend(
            plan.retained
                .into_iter()
                .map(|(_, record)| record)
                .filter(matches),
        );
        patches = plan.patches;
    } else {
        scan_event_lines(log, |line| match serde_json::from_str::<Line>(line) {
            Ok(Line::Rec(record)) if matches(&record) => recs.push(record),
            Ok(Line::Patch(patch)) => patches.push(patch),
            _ => {}
        })?;
    }
    // 正序覆盖，同一令牌只索引视图内最后一条记录。长期开机时恢复补丁
    // 可能远多于记录，逐补丁回扫会让查询持有日志锁的时间随二者乘积增长。
    let latest_by_token: HashMap<_, _> = recs
        .iter()
        .enumerate()
        .filter_map(|(index, record)| Some((record.token.clone()?, index)))
        .collect();
    for p in patches {
        if let Some(&index) = latest_by_token.get(p.token.as_str()) {
            let r = &mut recs[index];
            r.restore_count = r.restore_count.saturating_add(p.count);
            if patch_ts_is_newer(&p.ts, r.last_restore_ts.as_deref()) {
                r.last_restore_ts = Some(p.ts);
            }
        }
    }
    Ok(recs)
}

/// 读出全部记录:patch 合并(挂最近一条同 token 记录)+ 90 天过期过滤,
/// 返回文件顺序(旧→新)。等价于 `filtered_records(dir, &默认过滤)`。
pub fn load_records(dir: &Path) -> io::Result<Vec<PrivacyRecord>> {
    let _g = lock().lock().unwrap_or_else(|e| e.into_inner());
    load_records_filtered_inner(dir, &PrivacyFilter::default())
}

/// 按过滤条件读出明细:维度过滤 + 时间窗 + 90 天过期过滤,再合并
/// restore patch(合并顺序见 `load_records_filtered_inner`)。
pub fn filtered_records(dir: &Path, filter: &PrivacyFilter) -> io::Result<Vec<PrivacyRecord>> {
    let _g = lock().lock().unwrap_or_else(|e| e.into_inner());
    load_records_filtered_inner(dir, filter)
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CategoryCount {
    pub category: String,
    pub action: String,
    pub count: u64,
}

/// 按天聚合。**聚合键含 action**(2026-10-24 扩维度):此前只有
/// date × category,「按天看」时分不出 `tokenized` 与 `warned`。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DayCount {
    pub date: String,
    pub category: String,
    pub action: String,
    pub count: u64,
}

/// 按 agent 聚合。**聚合键含 action**(2026-10-24 扩维度):此前只有
/// agent × category,「按 agent 看」时分不出 `tokenized` 与 `warned`。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AgentCount {
    pub agent: String,
    pub category: String,
    pub action: String,
    pub count: u64,
}

/// 按路由(实际命中的 `<provider_id>:<model_id>`)聚合。
///
/// **只带计数与维度标识**,绝不携带原文 / 令牌 —— 聚合是零内容面。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RouteCount {
    pub route_entry: String,
    pub category: String,
    /// 2026-10-24 v2:路由桶也带 action,按模型看时能区分「已令牌化」与
    /// 「仅告警」。
    pub action: String,
    pub count: u64,
}

/// 按动作聚合(2026-10-24 v2):`count` = 命中次数(occurrences 之和),
/// `unique` = 该动作下**不同内容**的个数(按 `(category, original)` 去重,
/// 与明细细度对齐到类别,不跨 agent / 模型重复计)。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ActionCount {
    pub action: String,
    pub count: u64,
    pub unique: u64,
}

/// 隐私保护统计聚合。
///
/// **隐私口径**:所有聚合**只带计数与维度标识**(category / action /
/// agent / route_entry / 日期),绝不携带原文或令牌 —— 与「审计零内容」
/// 同源的不变量。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PrivacyStats {
    pub by_category: Vec<CategoryCount>,
    pub by_day: Vec<DayCount>,
    pub by_agent: Vec<AgentCount>,
    pub by_route: Vec<RouteCount>,
    /// 按动作拆分(2026-10-24 v2):「已令牌化 / 仅告警」各自的命中次数与
    /// 不同内容个数,概览分流用。
    pub by_action: Vec<ActionCount>,
    /// 恢复率指标(2026-10-24):`restore_count > 0` 的记录数。
    pub restored_records: u64,
    /// 恢复率指标(2026-10-24):所有记录的 `restore_count` 之和。
    pub restore_events: u64,
    pub total: u64,
}

/// 全量统计(无时间窗)。既有调用点语义不变。
pub fn stats(dir: &Path) -> io::Result<PrivacyStats> {
    stats_window(dir, None, None)
}

/// 带时间窗的统计:`since` / `until` 为 RFC3339 边界,记录 ts 落在闭开
/// 区间 `[since, until)` 内才计入。边界解析失败 = 该侧不设限(见
/// `PrivacyFilter` 的说明)。
pub fn stats_window(
    dir: &Path,
    since: Option<&str>,
    until: Option<&str>,
) -> io::Result<PrivacyStats> {
    let _g = lock().lock().unwrap_or_else(|e| e.into_inner());
    let filter = PrivacyFilter {
        since: since.map(str::to_string),
        until: until.map(str::to_string),
        ..Default::default()
    };
    Ok(aggregate(&load_records_filtered_inner(dir, &filter)?))
}

/// 按天分桶的日期(本地日历日)。
///
/// `ts` 落盘是 UTC RFC3339,但前端的时间范围取**本地**午夜(见
/// `PrivacyStatsView` 的 `timeFilters`),用户看到的「今天」也是本地日。
/// 分桶若直接用 UTC 前 10 字符,UTC+8 的凌晨记录会落到前一天的列上,
/// 与筛选结果对不上。解析失败仅保留合法日历日前缀,否则归入 unknown(不进入趋势)。
fn bucket_date_in<T: chrono::TimeZone>(ts: &str, zone: &T) -> String
where
    T::Offset: std::fmt::Display,
{
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|dt| dt.with_timezone(zone).format("%Y-%m-%d").to_string())
        .unwrap_or_else(|_| {
            ts.get(..10)
                .and_then(|prefix| chrono::NaiveDate::parse_from_str(prefix, "%Y-%m-%d").ok())
                .map(|date| date.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| "unknown".to_string())
        })
}

fn bucket_date(ts: &str) -> String {
    bucket_date_in(ts, &chrono::Local)
}

/// 聚合(纯函数):窗口内的记录 → 各维度计数 + 恢复率指标。
///
/// **计数口径(2026-10-24 v2)**:各桶 `count` 与 `total` = **命中次数**
/// (`occurrences` 之和,缺省 1),不是记录行数 —— 请求内去重后一条记录
/// 可代表多次命中。`by_action.unique` 另行给出「不同内容」个数。
fn aggregate(recs: &[PrivacyRecord]) -> PrivacyStats {
    let mut by_cat: BTreeMap<(String, String), u64> = Default::default();
    let mut by_day: BTreeMap<(String, String, String), u64> = Default::default();
    let mut by_agent: BTreeMap<(String, String, String), u64> = Default::default();
    let mut by_route: BTreeMap<(String, String, String), u64> = Default::default();
    let mut by_action: BTreeMap<String, u64> = Default::default();
    let mut uniques: HashMap<String, HashSet<(String, String)>> = HashMap::new();
    let mut restored_records: u64 = 0;
    let mut restore_events: u64 = 0;
    let mut total: u64 = 0;
    for r in recs {
        let n = r.occurrences.max(1);
        total += n;
        *by_cat
            .entry((r.category.clone(), r.action.clone()))
            .or_insert(0) += n;
        let date = bucket_date(&r.ts);
        *by_day
            .entry((date, r.category.clone(), r.action.clone()))
            .or_insert(0) += n;
        *by_agent
            .entry((r.agent.clone(), r.category.clone(), r.action.clone()))
            .or_insert(0) += n;
        *by_route
            .entry((r.route_entry.clone(), r.category.clone(), r.action.clone()))
            .or_insert(0) += n;
        *by_action.entry(r.action.clone()).or_insert(0) += n;
        uniques
            .entry(r.action.clone())
            .or_default()
            .insert((r.category.clone(), r.original.clone()));
        if r.restore_count > 0 {
            restored_records += 1;
        }
        restore_events = restore_events.saturating_add(r.restore_count);
    }
    PrivacyStats {
        by_category: by_cat
            .into_iter()
            .map(|((category, action), count)| CategoryCount {
                category,
                action,
                count,
            })
            .collect(),
        by_day: by_day
            .into_iter()
            .map(|((date, category, action), count)| DayCount {
                date,
                category,
                action,
                count,
            })
            .collect(),
        by_agent: by_agent
            .into_iter()
            .map(|((agent, category, action), count)| AgentCount {
                agent,
                category,
                action,
                count,
            })
            .collect(),
        by_route: by_route
            .into_iter()
            .map(|((route_entry, category, action), count)| RouteCount {
                route_entry,
                category,
                action,
                count,
            })
            .collect(),
        by_action: by_action
            .into_iter()
            .map(|(action, count)| ActionCount {
                unique: uniques.get(&action).map(|s| s.len() as u64).unwrap_or(0),
                action,
                count,
            })
            .collect(),
        restored_records,
        restore_events,
        total,
    }
}

#[derive(Debug)]
pub enum PrivacyClearError {
    Read(io::Error),
    Write(io::Error),
    InvalidTimeBoundary(&'static str),
}

#[derive(Debug)]
pub enum ClearAllLogsError {
    Privacy(PrivacyClearError),
    Request(io::Error),
    Compatibility(io::Error),
}

impl std::fmt::Display for PrivacyClearError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(error) | Self::Write(error) => error.fmt(f),
            Self::InvalidTimeBoundary(which) => {
                write!(f, "privacy_invalid_time_boundary:{which}")
            }
        }
    }
}

impl std::error::Error for PrivacyClearError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) | Self::Write(error) => Some(error),
            Self::InvalidTimeBoundary(_) => None,
        }
    }
}

/// 清空前的目录准备(两条清空路径共用)。
///
/// 冷路径(目录尚不存在)先按 0o700 建目录:JSONL 重写内部的
/// `create_dir_all` 用默认 umask,会把 gateway 目录建成 0o755(2026-10-22
/// 终审 Minor 5)。
///
/// **失败必须上抛为 `Write`(隐私 fail-closed)**:创建 / metadata /
/// 权限收紧任一失败都不能吞掉后继续写 —— 否则目录权限未收敛却可能写成功
/// 并返回「已清空」。壳层映射成固定零内容哨兵 `privacy_write_failed`,
/// 真实文本 / 路径不上 IPC。
fn prepare_clear_dir(dir: &Path) -> Result<BoundLog, PrivacyClearError> {
    BoundLog::open(dir, EVENTS_FILE_NAME, true)
        .map_err(PrivacyClearError::Write)
        .map(|log| log.expect("write directory exists"))
}

/// 一键清除:原子写空文件,返回被清除的记录数(patch 合并后口径)。
pub fn clear(dir: &Path) -> Result<usize, PrivacyClearError> {
    let _g = lock().lock().unwrap_or_else(|e| e.into_inner());
    let log = prepare_clear_dir(dir)?;
    let count = clear_locked(dir, &log)?;
    advance_write_generation(dir, 2);
    Ok(count)
}

fn clear_locked(dir: &Path, log: &BoundLog) -> Result<usize, PrivacyClearError> {
    let n = if log.file_len().map_err(PrivacyClearError::Read)? > PRIVACY_MAX_FILE_BYTES as u64 {
        // 与旧文件的只读投影视图保持「可见删除数」一致。
        load_records_filtered_bound(log, &PrivacyFilter::default())
            .map_err(PrivacyClearError::Read)?
            .len()
    } else {
        let now = chrono::Utc::now();
        let mut count = 0;
        scan_event_lines(log, |line| {
            if matches!(serde_json::from_str::<Line>(line), Ok(Line::Rec(record)) if !is_expired(&record.ts, now)) {
                count += 1;
            }
        }).map_err(PrivacyClearError::Read)?;
        count
    };
    log.clear().map_err(PrivacyClearError::Write)?;
    invalidate_count_cache(dir);
    Ok(n)
}

/// 全量清除三份明细。隐私文件成功清除后暂停三路后台写入，待其余
/// 文件清除完成才发布下一可写代次。部分失败按已完成的清除收敛。
pub fn clear_all_logs(dir: &Path) -> Result<usize, ClearAllLogsError> {
    clear_all_logs_with(
        dir,
        super::request_log::clear_in_directory,
        super::compatibility_log::clear_in_directory,
    )
}

fn clear_all_logs_with(
    dir: &Path,
    clear_request: impl FnOnce(&Path, &BoundLog) -> io::Result<usize>,
    clear_compatibility: impl FnOnce(&Path, &BoundLog) -> io::Result<usize>,
) -> Result<usize, ClearAllLogsError> {
    let _guard = lock().lock().unwrap_or_else(|e| e.into_inner());
    let log = prepare_clear_dir(dir).map_err(ClearAllLogsError::Privacy)?;
    let count = clear_locked(dir, &log).map_err(ClearAllLogsError::Privacy)?;
    advance_write_generation(dir, 1);
    let _paused = PausedLogWrites(dir);
    clear_request(dir, &log).map_err(ClearAllLogsError::Request)?;
    clear_compatibility(dir, &log).map_err(ClearAllLogsError::Compatibility)?;
    Ok(count)
}

struct PausedLogWrites<'a>(&'a Path);

impl Drop for PausedLogWrites<'_> {
    fn drop(&mut self) {
        // 无论其余文件是否清除成功，都让新请求继续记账。暂停时
        // 捕获的奇数代次与清除前的偶数代次不会重新成为可写。
        advance_write_generation(self.0, 1);
    }
}

/// **选择性清除**:只清除命中过滤条件的记录,未命中的记录完整保留。
///
/// 落盘形态 = 整份文件原子重写(0o600),与全量
/// `clear` 同款权限与原子性。
///
/// **孤儿 patch 判定**沿用 `maybe_evict` 的两遍扫描思路:patch 按 token
/// 挂在 tokenize 记录上,被清记录的 token 若仍出现在**幸存**记录上
/// (内容寻址:同一 secret 多次命中 = 多条同 token 记录),其 patch 必须
/// 保留(否则幸存记录会丢掉恢复计数);token 全部随被清记录消失时,对应
/// patch 一并清掉(不留孤儿)。
///
/// 返回值 = 被清除的**可见**记录数(90 天过期记录本就不可见,不计入)。
pub fn clear_filtered(dir: &Path, filter: &PrivacyFilter) -> Result<usize, PrivacyClearError> {
    let _g = lock().lock().unwrap_or_else(|e| e.into_inner());
    // 非法时间边界删除侧 fail-closed(读取侧仍忽略,见 `PrivacyFilter` 注释):
    // 走到这里说明调用方没做命令级校验,也不能让「传了坏边界」退化成
    // 「该维度全时间范围」的删除。
    if let Some(which) = filter.invalid_time_boundary() {
        return Err(PrivacyClearError::InvalidTimeBoundary(which));
    }
    let log = prepare_clear_dir(dir)?;
    let now = chrono::Utc::now();
    let window = TimeWindow::new(filter.since.as_deref(), filter.until.as_deref());
    let query = filter.normalized_query();
    if !file_and_lines_fit(&log, 0).map_err(PrivacyClearError::Read)? {
        let records = load_records_filtered_prepared(&log, filter, &window, query.as_deref())
            .map_err(PrivacyClearError::Read)?;
        let visible_count = count_clearable_prepared(&records, filter, &window, query.as_deref());
        let plan = plan_byte_quota(
            &log,
            &[],
            std::iter::empty(),
            PrivacyLogLimits::default(),
            Some((filter, &window, query.as_deref())),
            false,
        )
        .map_err(PrivacyClearError::Read)?;
        log.remove_rewrite_temps()
            .map_err(PrivacyClearError::Write)?;
        write_quota_plan(dir, &log, &plan).map_err(PrivacyClearError::Write)?;
        return Ok(visible_count);
    }
    let lines = read_bound_lines(&log).map_err(PrivacyClearError::Read)?;
    // 第一遍:判定命中集合 + 收集 token(孤儿 patch 判定用)。
    let mut drop_tokens: HashSet<String> = HashSet::new();
    let mut surviving_tokens: HashSet<String> = HashSet::new();
    let mut removed = 0usize;
    for line in &lines {
        if let Ok(Line::Rec(r)) = serde_json::from_str::<Line>(line) {
            let hit = matches_for_delete(filter, &window, query.as_deref(), &r);
            if hit {
                if !is_expired(&r.ts, now) {
                    removed += 1;
                }
                if let Some(t) = &r.token {
                    drop_tokens.insert(t.clone());
                }
            } else if let Some(t) = &r.token {
                surviving_tokens.insert(t.clone());
            }
        }
    }
    // 第二遍直接写入临时文件，避免再分配一份整文件缓冲。可解码的坏行原样保留。
    log.remove_rewrite_temps()
        .map_err(PrivacyClearError::Write)?;
    log.rewrite_with(|writer| {
        for line in lines {
            match serde_json::from_str::<Line>(&line) {
                Ok(Line::Rec(r)) => {
                    if matches_for_delete(filter, &window, query.as_deref(), &r) {
                        continue;
                    }
                }
                Ok(Line::Patch(p)) => {
                    // 只删孤儿 patch，令牌仍有幸存记录时保留。
                    if drop_tokens.contains(&p.token) && !surviving_tokens.contains(&p.token) {
                        continue;
                    }
                }
                Err(_) => {}
            }
            writer.write_all(line.as_bytes())?;
            writer.write_all(b"\n")?;
        }
        Ok(())
    })
    .map_err(PrivacyClearError::Write)?;
    invalidate_count_cache(dir);
    Ok(removed)
}

/// 测试观测(**仅测试构建**,不进生产二进制):per-dir 的「整文件淘汰重写
/// 次数」与「批量追加调用次数」。
///
/// **per-dir 隔离**(同 `count_cache` 的理由):Rust 测试默认并行,进程级
/// 全局计数会在目录间串数;按目录分桶后每个 tempdir 各自独立,不引入
/// 跨测试共享的全局计数竞态。
#[cfg(test)]
pub(crate) mod test_observability {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    /// (整文件淘汰重写次数, 批量追加调用次数)
    pub(crate) type Counters = (u64, u64);

    fn counters() -> &'static Mutex<HashMap<PathBuf, Counters>> {
        static C: LazyLock<Mutex<HashMap<PathBuf, Counters>>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));
        &C
    }

    /// 记一次成功的整文件淘汰重写。
    pub(crate) fn note_rewrite(dir: &Path) {
        let mut c = counters().lock().unwrap_or_else(|e| e.into_inner());
        c.entry(dir.to_path_buf()).or_insert((0, 0)).0 += 1;
    }

    /// 记一次批量追加调用(真正写盘的批次;空批不记)。
    pub(crate) fn note_append_call(dir: &Path) {
        let mut c = counters().lock().unwrap_or_else(|e| e.into_inner());
        c.entry(dir.to_path_buf()).or_insert((0, 0)).1 += 1;
    }

    /// (整文件淘汰重写次数, 批量追加调用次数);未观测过的目录为 (0, 0)。
    pub(crate) fn snapshot(dir: &Path) -> Counters {
        counters()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(dir)
            .copied()
            .unwrap_or((0, 0))
    }

    /// 成功落盘批数,Tokenize 明细批与 Restore patch 批两路分开
    /// (2026-11-22 Task 6):测试只等自己正在用的批数,两路不混。
    #[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
    pub(crate) struct WatchCounts {
        pub tokenize: u64,
        pub restore: u64,
    }

    /// 哪一路成功落盘。
    #[derive(Clone, Copy)]
    pub(crate) enum WatchKind {
        Tokenize,
        Restore,
    }

    /// per-dir 已注册的观察端(发送侧引用;Drop 时按通道身份注销)。
    fn watches(
    ) -> &'static std::sync::Mutex<HashMap<PathBuf, Vec<tokio::sync::watch::Sender<WatchCounts>>>>
    {
        static W: LazyLock<
            std::sync::Mutex<HashMap<PathBuf, Vec<tokio::sync::watch::Sender<WatchCounts>>>>,
        > = LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
        &W
    }

    /// 测试侧完成锚:注册先于发请求,真实写成功的信号在此之后累计,
    /// **晚 await 不丢**;Drop 注销,未观测目录在信号侧零积累。
    pub(crate) struct AppendWatch {
        dir: PathBuf,
        tx: tokio::sync::watch::Sender<WatchCounts>,
        rx: tokio::sync::watch::Receiver<WatchCounts>,
    }

    impl AppendWatch {
        /// 等两路都 ≥ want(注册后累计;信号只来自真实 append Ok,失败 /
        /// 空批不推进)。timeout 是防真挂死的有界硬顶,不是轮询节拍。
        pub(crate) async fn wait(&self, want: WatchCounts, timeout: std::time::Duration) {
            let mut rx = self.rx.clone();
            tokio::time::timeout(timeout, async move {
                loop {
                    let cur = *rx.borrow_and_update();
                    if cur.tokenize >= want.tokenize && cur.restore >= want.restore {
                        return cur;
                    }
                    // 发送侧仅由 AppendWatch::drop 关闭;此处忽略关闭等价于
                    // 维持现状(信号只会更多,下一轮 borrow 即收敛)。
                    let _ = rx.changed().await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "隐私落盘完成锚超时: want={want:?} counts={:?}",
                    *self.rx.borrow()
                )
            });
        }

        /// 当前已观测到的批数(不做等待;负向断言用)。
        pub(crate) fn counts(&self) -> WatchCounts {
            *self.rx.borrow()
        }
    }

    impl Drop for AppendWatch {
        fn drop(&mut self) {
            let mut reg = watches().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(list) = reg.get_mut(&self.dir) {
                list.retain(|tx| !tx.same_channel(&self.tx));
                if list.is_empty() {
                    reg.remove(&self.dir);
                }
            }
        }
    }

    /// 在 dir 上注册一个完成锚(注册即开始累计,先于发请求调用)。
    pub(crate) fn register(dir: &Path) -> AppendWatch {
        let (tx, rx) = tokio::sync::watch::channel(WatchCounts::default());
        watches()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(dir.to_path_buf())
            .or_default()
            .push(tx.clone());
        AppendWatch {
            dir: dir.to_path_buf(),
            tx,
            rx,
        }
    }

    /// 真实 append 返回 Ok 后由写路径调用。未观测目录直接返回 —— 信号侧
    /// 不插入任何状态,避免在所有未观测目录积累 observer。
    pub(crate) fn note_append_ok(dir: &Path, kind: WatchKind) {
        let mut reg = watches().lock().unwrap_or_else(|e| e.into_inner());
        let Some(list) = reg.get_mut(dir) else {
            return;
        };
        for tx in list.iter() {
            let _ = tx.send_modify(|c| match kind {
                WatchKind::Tokenize => c.tokenize += 1,
                WatchKind::Restore => c.restore += 1,
            });
        }
    }

    /// 目录上当前注册的观察端个数(仅测试断言用)。
    #[cfg(test)]
    pub(crate) fn observer_count(dir: &Path) -> usize {
        watches()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(dir)
            .map(|l| l.len())
            .unwrap_or(0)
    }
}

/// 2026-11:按请求批量落盘 + 满额批量淘汰(回归测试)。
///
/// 覆盖点:批量入口的写入完整性、满额淘汰的**重写频率**(per-dir 观测,
/// 不看墙钟)、双池独立容量、批内 / 跨批重复身份、restore patch 的保留与
/// 孤儿清理、incoming 超容量的收敛、空批无副作用。
#[cfg(test)]
mod batch_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn privacy_writes_restrict_gateway_directory_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        for restore in [false, true] {
            for existing in [false, true] {
                let gateway = dir.path().join(format!("gateway-{restore}-{existing}"));
                if existing {
                    std::fs::create_dir(&gateway).unwrap();
                    std::fs::set_permissions(&gateway, std::fs::Permissions::from_mode(0o755))
                        .unwrap();
                }
                if restore {
                    append_restore(&gateway, "fixture-token", &now_ts(), 1).unwrap();
                } else {
                    append_tokenize(&gateway, &mk("fixture", "tokenized", "fixture", None))
                        .unwrap();
                }
                assert_eq!(
                    gateway.metadata().unwrap().permissions().mode() & 0o777,
                    0o700
                );
            }
        }
        assert_eq!(
            dir.path().metadata().unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[cfg(unix)]
    #[test]
    fn log_writes_and_clears_reject_symlink_leaf_but_allow_symlink_ancestor() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let gateway = dir.path().join("gateway");
        symlink(&target, &gateway).unwrap();

        let request: super::super::request_log::RequestEvent =
            serde_json::from_value(serde_json::json!({
                "schema_version": 1, "request_id": "fixture", "ts": now_ts(),
                "app_version": "test", "rule_version": "test", "agent": "test",
                "route_entry": "test:test", "protocol": "test", "stream": false,
                "transformed_fields": 0, "category_counts": {}, "existing_placeholders": 0,
                "media_preserved": 0, "media_rejected": 0, "restored_exact": 0,
                "outcome": "completed", "upstream_status": null
            }))
            .unwrap();
        let compatibility: super::super::compatibility_log::CompatibilityEvent =
            serde_json::from_value(serde_json::json!({
                "schema_version": 1, "request_id": "fixture", "ts": now_ts(),
                "app_version": "test", "rule_version": "test", "agent": "test",
                "route_entry": "test:test", "protocol": "test", "field_path": "/test",
                "content_kind": "test", "category": "test", "action": "test",
                "decision_reason": "test", "fallback_decision": "test", "retry_outcome": "test"
            }))
            .unwrap();

        for path in [gateway.clone(), gateway.join("."), gateway.join("")] {
            assert!(append_tokenize(&path, &mk("fixture", "tokenized", "fixture", None)).is_err());
            assert!(append_restore(&path, "fixture", &now_ts(), 1).is_err());
            assert!(super::super::request_log::append(&path, &request).is_err());
            assert!(super::super::compatibility_log::append(&path, &compatibility).is_err());
            assert!(clear(&path).is_err());
            assert!(clear_filtered(&path, &PrivacyFilter::default()).is_err());
            assert!(super::super::request_log::clear(&path).is_err());
            assert!(super::super::compatibility_log::clear(&path).is_err());
        }
        assert_eq!(
            target.metadata().unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(!target.join(EVENTS_FILE_NAME).exists());

        let ancestor = dir.path().join("ancestor");
        symlink(&target, &ancestor).unwrap();
        let nested_gateway = ancestor.join("gateway");
        append_tokenize(
            &nested_gateway,
            &mk("fixture", "tokenized", "fixture", None),
        )
        .unwrap();
        assert!(nested_gateway.join(EVENTS_FILE_NAME).exists());
        assert_eq!(
            target.metadata().unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    fn mk(id: &str, action: &str, original: &str, token: Option<&str>) -> PrivacyRecord {
        PrivacyRecord {
            record_type: "tokenize".into(),
            id: id.into(),
            ts: now_ts(),
            agent: "a".into(),
            route_entry: "p_a:m1".into(),
            category: "email".into(),
            action: action.into(),
            original: original.into(),
            token: token.map(|s| s.to_string()),
            restore_count: 0,
            last_restore_ts: None,
            occurrences: 1,
            first_seen: None,
            last_seen: None,
            schema_version: None,
            request_id: None,
            app_version: None,
            rule_version: None,
            protocol: None,
            field_path: None,
            content_kind: None,
            confidence: None,
            decision_reason: None,
        }
    }

    /// 小容量 / 小批次 limits(生产是 5000 / 500 + 批量 500 / 50):
    /// 单元测试不依赖 5000 条记录,也不依赖墙钟。
    fn lim(
        max_records: usize,
        max_warned: usize,
        tokenized_batch: usize,
        warned_batch: usize,
    ) -> PrivacyLogLimits {
        PrivacyLogLimits {
            max_records,
            max_warned_records: max_warned,
            tokenized_evict_batch: tokenized_batch,
            warned_evict_batch: warned_batch,
        }
    }

    fn load(dir: &Path) -> Vec<PrivacyRecord> {
        super::load_records(dir).unwrap()
    }

    fn ids(dir: &Path) -> Vec<String> {
        load(dir).into_iter().map(|r| r.id).collect()
    }

    fn rewrites(dir: &Path) -> u64 {
        test_observability::snapshot(dir).0
    }

    fn append_calls(dir: &Path) -> u64 {
        test_observability::snapshot(dir).1
    }

    #[cfg(unix)]
    #[test]
    fn replacement_directory_recounts_privacy_pools() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("gateway");
        let replacement = root.path().join("replacement");
        let limits = lim(2, 2, 1, 1);
        append_batch_with_limits(&dir, &[mk("old", "tokenized", "old", None)], limits).unwrap();
        append_batch_with_limits(
            &replacement,
            &[
                mk("one", "tokenized", "one", None),
                mk("two", "tokenized", "two", None),
            ],
            limits,
        )
        .unwrap();
        std::fs::rename(&dir, root.path().join("prior")).unwrap();
        std::fs::rename(&replacement, &dir).unwrap();
        append_batch_with_limits(&dir, &[mk("three", "tokenized", "three", None)], limits).unwrap();
        assert_eq!(ids(&dir), ["two", "three"]);
    }

    #[test]
    fn physical_byte_quota_drops_old_records_using_encoded_size() {
        let dir = tempfile::tempdir().unwrap();
        let body = "\0".repeat(1536 * 1024);
        let records: Vec<_> = (0..4)
            .map(|i| mk(&format!("r{i}"), "tokenized", &body, None))
            .collect();
        append_batch(dir.path(), &records[..3]).unwrap();
        append_batch(dir.path(), &records[3..]).unwrap();

        let len = std::fs::metadata(events_file(dir.path())).unwrap().len();
        assert!(len <= 32 * 1024 * 1024, "privacy log grew to {len} bytes");
        assert_eq!(ids(dir.path()), ["r1", "r2", "r3"]);
    }

    #[test]
    fn physical_byte_quota_summarizes_restore_history_below_the_patch_line_cap() {
        let dir = tempfile::tempdir().unwrap();
        append_batch(dir.path(), &[mk("live", "tokenized", "body", Some("tok"))]).unwrap();
        let large_id = "x".repeat(1024 * 1024);
        let ts = now_ts();
        for i in 0..33 {
            append_restore_with_request_id(
                dir.path(),
                "tok",
                &ts,
                1,
                Some(&format!("{i}:{large_id}")),
            )
            .unwrap();
        }

        let path = events_file(dir.path());
        let len = std::fs::metadata(&path).unwrap().len();
        assert!(len <= 32 * 1024 * 1024, "privacy log grew to {len} bytes");
        let raw = std::fs::read_to_string(path).unwrap();
        assert!(raw.contains(r#""request_id":"32:"#));
        assert!(!raw.contains(r#""request_id":"0:"#));
        assert_eq!(load(dir.path())[0].restore_count, 33);
        assert_eq!(stats(dir.path()).unwrap().restore_events, 33);
    }

    #[test]
    fn physical_byte_quota_repairs_legacy_log_without_writing_from_the_selector() {
        let dir = tempfile::tempdir().unwrap();
        let path = events_file(dir.path());
        let body = "\0".repeat(1536 * 1024);
        let records = [0, 1, 2, 3].map(|i| {
            let mut record = mk(&format!("r{i}"), "tokenized", &body, Some("tok"));
            record.agent = if i < 2 { "target" } else { "other" }.into();
            record
        });
        super::super::jsonl::append_records(&path, &records).unwrap();
        let original_len = std::fs::metadata(&path).unwrap().len();
        assert!(original_len > 32 * 1024 * 1024);
        let filter = PrivacyFilter {
            agent: Some("target".into()),
            ..PrivacyFilter::default()
        };
        let preview = filtered_records(dir.path(), &filter).unwrap();
        assert_eq!(
            preview.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["r1"]
        );
        assert_eq!(std::fs::metadata(&path).unwrap().len(), original_len);

        assert_eq!(
            clear_filtered(dir.path(), &filter).unwrap(),
            count_clearable(&preview, &filter)
        );
        assert!(std::fs::metadata(&path).unwrap().len() <= 32 * 1024 * 1024);
        assert_eq!(ids(dir.path()), ["r2", "r3"]);
        assert_eq!(stats(dir.path()).unwrap().total, 2);
    }

    #[test]
    fn physical_byte_quota_accounts_for_an_unterminated_tail_and_skips_oversized_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = events_file(dir.path());
        let old = mk("old", "tokenized", "value", None);
        super::super::jsonl::append_records(&path, &[old]).unwrap();
        let added = mk("new", "tokenized", "new-value", None);
        let added_bytes = serde_json::to_vec(&added).unwrap().len() as u64 + 1;
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(32 * 1024 * 1024 - added_bytes).unwrap(); // 不带换行的坏尾行
        append_batch(dir.path(), &[added]).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() <= 32 * 1024 * 1024);
        assert_eq!(ids(dir.path()), ["old", "new"]);

        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(32 * 1024 * 1024 + 4096).unwrap();
        crate::gateway::jsonl::append_records(&path, &[mk("tail", "tokenized", "tail", None)])
            .unwrap();
        append_batch(dir.path(), &[mk("latest", "tokenized", "latest", None)]).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() <= 32 * 1024 * 1024);
        assert_eq!(ids(dir.path()), ["old", "new", "tail", "latest"]);
    }

    #[test]
    fn physical_byte_quota_keeps_fitting_rows_when_other_rows_cannot_fit() {
        let dir = tempfile::tempdir().unwrap();
        let medium = "\0".repeat(1536 * 1024);
        append_batch(
            dir.path(),
            &[
                mk("tokenized", "tokenized", &medium, None),
                mk("warned", "warned", "fitting warning", None),
            ],
        )
        .unwrap();
        let wide_warning = medium.repeat(3); // 告警独立可写，无法与现有真实改写记录并存。
        let original = std::fs::metadata(events_file(dir.path()))
            .unwrap()
            .modified()
            .unwrap();
        append_batch(
            dir.path(),
            &[mk("wide-warning", "warned", &wide_warning, None)],
        )
        .unwrap();
        assert_eq!(ids(dir.path()), ["tokenized", "warned"]);
        assert_eq!(rewrites(dir.path()), 0);
        assert_eq!(
            std::fs::metadata(events_file(dir.path()))
                .unwrap()
                .modified()
                .unwrap(),
            original
        );

        let oversized = medium.repeat(4);
        append_batch_with_limits(
            dir.path(),
            &[
                mk("fits", "tokenized", "new-value", None),
                mk("oversized", "tokenized", &oversized, None),
            ],
            lim(1, 1, 1, 1),
        )
        .unwrap();
        assert_eq!(ids(dir.path()), ["warned", "fits"]);
    }

    #[test]
    fn physical_byte_quota_reclaims_room_for_more_than_one_append() {
        let dir = tempfile::tempdir().unwrap();
        let original = "x".repeat(1024 * 1024);
        let records: Vec<_> = (0..33)
            .map(|i| mk(&format!("r{i}"), "tokenized", &original, None))
            .collect();
        append_batch(dir.path(), &records[..31]).unwrap();
        append_batch(dir.path(), &records[31..32]).unwrap();
        assert_eq!(rewrites(dir.path()), 1);
        let path = events_file(dir.path());
        assert!(std::fs::metadata(&path).unwrap().len() <= 28 * 1024 * 1024);
        append_batch(dir.path(), &records[32..]).unwrap();
        assert_eq!(rewrites(dir.path()), 1);
        assert_eq!(ids(dir.path()).last().map(String::as_str), Some("r32"));

        let large = original.repeat(31);
        append_batch(dir.path(), &[mk("large", "tokenized", &large, None)]).unwrap();
        assert_eq!(ids(dir.path()), ["large"]);

        let second = tempfile::tempdir().unwrap();
        append_batch(second.path(), &records[..1]).unwrap();
        let large = original.repeat(30);
        append_batch(second.path(), &[mk("large", "tokenized", &large, None)]).unwrap();
        append_batch(second.path(), &records[32..]).unwrap();
        assert_eq!(ids(second.path()), ["large", "r32"]);
    }

    #[test]
    fn batch_append_writes_every_record_of_the_request() {
        let dir = tempfile::tempdir().unwrap();
        let recs: Vec<PrivacyRecord> = (0..5)
            .map(|i| mk(&format!("r{i}"), "tokenized", &format!("orig-{i}"), None))
            .collect();
        append_batch(dir.path(), &recs).unwrap();
        assert_eq!(ids(dir.path()), vec!["r0", "r1", "r2", "r3", "r4"]);
        assert_eq!(append_calls(dir.path()), 1, "一个请求 = 一次批量落盘");
    }

    #[test]
    fn zero_capacity_is_clamped_and_keeps_the_latest_record_in_each_pool() {
        let dir = tempfile::tempdir().unwrap();
        append_batch_with_limits(
            dir.path(),
            &[
                mk("T0", "tokenized", "old-tokenized", None),
                mk("W0", "warned", "old-warned", None),
                mk("T1", "tokenized", "new-tokenized", None),
                mk("W1", "warned", "new-warned", None),
            ],
            lim(0, 0, 0, 0),
        )
        .unwrap();
        assert_eq!(ids(dir.path()), ["T1", "W1"]);
    }

    #[test]
    fn empty_batch_has_no_side_effects() {
        let dir = tempfile::tempdir().unwrap();
        append_batch(dir.path(), &[]).unwrap();
        // 不建目录、不建文件、不重写。
        assert!(!dir.path().join(EVENTS_FILE_NAME).exists());
        assert_eq!(append_calls(dir.path()), 0);
        assert_eq!(rewrites(dir.path()), 0);
    }

    #[test]
    fn restore_batch_keeps_every_patch_and_request_identity() {
        let dir = tempfile::tempdir().unwrap();
        let ts = now_ts();
        append_batch(
            dir.path(),
            &[
                mk("A", "tokenized", "a", Some("token-a")),
                mk("B", "tokenized", "b", Some("token-b")),
            ],
        )
        .unwrap();
        append_restores_with_request_id(
            dir.path(),
            &[("token-a".into(), 2), ("token-b".into(), 3)],
            &ts,
            Some("req-restore"),
        )
        .unwrap();
        let records = load(dir.path());
        assert_eq!(records[0].restore_count, 2);
        assert_eq!(records[1].restore_count, 3);
        assert_eq!(
            append_calls(dir.path()),
            2,
            "tokenize 和 restore 各一次批量追加"
        );
        let patches: Vec<serde_json::Value> = std::fs::read_to_string(events_file(dir.path()))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|line: &serde_json::Value| line["record_type"] == "restore")
            .collect();
        assert_eq!(patches.len(), 2);
        assert!(patches
            .iter()
            .all(|patch| patch["request_id"] == "req-restore"));
    }

    #[test]
    fn empty_restore_batch_has_no_side_effects() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("missing");
        append_restores_with_request_id(&dest, &[], &now_ts(), None).unwrap();
        assert!(!dest.exists());
        assert_eq!(append_calls(&dest), 0);
    }

    #[test]
    fn full_pool_rewrites_once_per_batch_not_once_per_record() {
        // cap 10 / 批量 5:4 批 × 5 条 = 20 条。
        // 满额后**按批**淘汰:第 3、4 批各触发一次整文件重写 = 2 次;
        // 逐条路径(满额后每条都重写)会是 10 次 —— 这正是把 Tokio blocking
        // pool 打满的形态。
        let dir = tempfile::tempdir().unwrap();
        let limits = lim(10, 10, 5, 5);
        for b in 0..4 {
            let recs: Vec<PrivacyRecord> = (0..5)
                .map(|i| {
                    mk(
                        &format!("b{b}-{i}"),
                        "tokenized",
                        &format!("orig-{b}-{i}"),
                        None,
                    )
                })
                .collect();
            append_batch_with_limits(dir.path(), &recs, limits).unwrap();
        }
        assert_eq!(
            rewrites(dir.path()),
            2,
            "整文件重写次数 = 批次数,不 = 记录条数"
        );
        assert_eq!(load(dir.path()).len(), 10, "池不得超上限");
        // 淘汰按 FIFO(最旧先出):留下第 3、4 批。
        assert_eq!(
            ids(dir.path()),
            vec!["b2-0", "b2-1", "b2-2", "b2-3", "b2-4", "b3-0", "b3-1", "b3-2", "b3-3", "b3-4"]
        );
    }

    #[test]
    fn mixed_pools_rewrite_once_and_keep_each_pool_within_its_own_cap() {
        // 双池独立 + **按批淘汰**:tokenized cap 6 / 批量 2,warned cap 3 /
        // 批量 2。两池同时满额时**只做一次**整文件重写,各池按自己的批量
        // 腾位(tokenized 腾 2 条,warned 腾 2 条)。
        //
        // 幸存集合断言到具体 id:把某池的批量改回逐条(批量 = 1)时腾位条数
        // 变成 1,幸存集合随之改变 → 本用例必失败(warned:逐条会留下
        // w1..w3,按批留下 w2..w3)。
        let dir = tempfile::tempdir().unwrap();
        let limits = lim(6, 3, 2, 2);
        let tokenized: Vec<PrivacyRecord> = (0..6)
            .map(|i| mk(&format!("t{i}"), "tokenized", &format!("t-orig-{i}"), None))
            .collect();
        append_batch_with_limits(dir.path(), &tokenized, limits).unwrap();
        let warned: Vec<PrivacyRecord> = (0..3)
            .map(|i| mk(&format!("w{i}"), "warned", &format!("w-orig-{i}"), None))
            .collect();
        append_batch_with_limits(dir.path(), &warned, limits).unwrap();
        assert_eq!(load(dir.path()).len(), 9, "填满两池不触发淘汰");

        let before = rewrites(dir.path());
        let mixed = vec![
            mk("t6", "tokenized", "t-orig-6", None),
            mk("w3", "warned", "w-orig-3", None),
        ];
        append_batch_with_limits(dir.path(), &mixed, limits).unwrap();
        assert_eq!(
            rewrites(dir.path()) - before,
            1,
            "两个池同时满额也只做一次整文件重写"
        );
        let recs = load(dir.path());
        let tokenized_ids: Vec<&str> = recs
            .iter()
            .filter(|r| r.action == "tokenized")
            .map(|r| r.id.as_str())
            .collect();
        let warned_ids: Vec<&str> = recs
            .iter()
            .filter(|r| r.action == "warned")
            .map(|r| r.id.as_str())
            .collect();
        // tokenized:腾 2 条 → 留 t2..t5,再追加 t6。
        assert_eq!(tokenized_ids, vec!["t2", "t3", "t4", "t5", "t6"]);
        // warned:腾 2 条 → 留 w2,再追加 w3(warned 池独立,不被 tokenized
        // 的腾位牵连)。
        assert_eq!(warned_ids, vec!["w2", "w3"]);
        assert!(tokenized_ids.len() <= limits.max_records);
        assert!(warned_ids.len() <= limits.max_warned_records);
        assert_eq!(recs.len(), 7);
    }

    #[test]
    fn batch_eviction_prefers_duplicate_copies_over_unique_history() {
        // cap 4 / 批量 1:U1 是只出现一次的内容,D1 / D2 同身份(重放)。
        // 腾位时必须先淘汰「有更新副本的旧记录」D1,保住唯一历史 U1。
        let dir = tempfile::tempdir().unwrap();
        let limits = lim(4, 4, 1, 1);
        append_batch_with_limits(dir.path(), &[mk("U1", "tokenized", "unique", None)], limits)
            .unwrap();
        append_batch_with_limits(
            dir.path(),
            &[
                mk("D1", "tokenized", "dup", None),
                mk("D2", "tokenized", "dup", None),
            ],
            limits,
        )
        .unwrap();
        append_batch_with_limits(dir.path(), &[mk("T1", "tokenized", "t1", None)], limits).unwrap();
        // 这一批触发淘汰。
        append_batch_with_limits(dir.path(), &[mk("T2", "tokenized", "t2", None)], limits).unwrap();
        let got = ids(dir.path());
        assert!(
            got.contains(&"U1".to_string()),
            "唯一内容不得被重放挤掉:{got:?}"
        );
        assert!(
            !got.contains(&"D1".to_string()),
            "有更新副本的旧记录先淘汰:{got:?}"
        );
        assert!(got.contains(&"D2".to_string()), "{got:?}");
        assert_eq!(got.len(), 4, "池不得超上限:{got:?}");
    }

    #[test]
    fn batch_eviction_removes_multiple_old_duplicates_before_unique_history() {
        let dir = tempfile::tempdir().unwrap();
        let limits = lim(7, 7, 3, 3);
        append_batch_with_limits(
            dir.path(),
            &[
                mk("U1", "tokenized", "unique", None),
                mk("D1", "tokenized", "dup-a", None),
                mk("D2", "tokenized", "dup-b", None),
                mk("D3", "tokenized", "dup-a", None),
                mk("D4", "tokenized", "dup-b", None),
                mk("D5", "tokenized", "dup-a", None),
                mk("U2", "tokenized", "unique-2", None),
            ],
            limits,
        )
        .unwrap();
        append_batch_with_limits(dir.path(), &[mk("N", "tokenized", "new", None)], limits).unwrap();
        assert_eq!(ids(dir.path()), ["U1", "D4", "D5", "U2", "N"]);
        assert_eq!(rewrites(dir.path()), 1);
    }

    #[test]
    fn default_limits_make_room_for_a_batch_in_each_pool() {
        let dir = tempfile::tempdir().unwrap();
        let mut recs: Vec<_> = (0..5000)
            .map(|i| mk(&format!("T{i}"), "tokenized", &format!("truth-{i}"), None))
            .collect();
        recs.extend(
            (0..500).map(|i| mk(&format!("W{i}"), "warned", &format!("warning-{i}"), None)),
        );
        append_batch(dir.path(), &recs).unwrap();
        append_batch(
            dir.path(),
            &[
                mk("TN", "tokenized", "new-truth", None),
                mk("WN", "warned", "new-warning", None),
            ],
        )
        .unwrap();
        let got = ids(dir.path());
        assert_eq!(got.len(), 4952);
        assert_eq!(got[0], "T500");
        assert_eq!(got[4500], "W50");
        assert_eq!(&got[4950..], ["TN", "WN"]);
        assert_eq!(rewrites(dir.path()), 1);
        let records = load(dir.path());
        assert_eq!(
            records.iter().filter(|r| r.action == "tokenized").count(),
            4501
        );
        assert_eq!(records.iter().filter(|r| r.action == "warned").count(), 451);
    }

    #[test]
    fn cross_batch_duplicate_drops_the_older_on_disk_copy() {
        // cap 4 / 批量 1:A(x) 落盘后,下一批 B(x) 是同身份的新副本。
        // 腾位时盘上的旧副本 A 先出列(不是 FIFO 删最旧的唯一记录)。
        let dir = tempfile::tempdir().unwrap();
        let limits = lim(4, 4, 1, 1);
        append_batch_with_limits(dir.path(), &[mk("A", "tokenized", "x", None)], limits).unwrap();
        append_batch_with_limits(dir.path(), &[mk("B", "tokenized", "x", None)], limits).unwrap();
        append_batch_with_limits(
            dir.path(),
            &[
                mk("C", "tokenized", "c", None),
                mk("D", "tokenized", "d", None),
                mk("E", "tokenized", "e", None),
            ],
            limits,
        )
        .unwrap();
        let got = ids(dir.path());
        assert!(!got.contains(&"A".to_string()), "旧副本先淘汰:{got:?}");
        assert!(got.contains(&"B".to_string()), "新副本保留:{got:?}");
        assert_eq!(got.len(), 4, "池不得超上限:{got:?}");
    }

    #[test]
    fn in_batch_duplicate_identity_keeps_both_records_but_drops_the_on_disk_copy() {
        // 批内同身份的两条都落盘(append-only,不合并);盘上的同身份旧副本
        // 在腾位时出列。
        let dir = tempfile::tempdir().unwrap();
        let limits = lim(4, 4, 1, 1);
        append_batch_with_limits(dir.path(), &[mk("D0", "tokenized", "x", None)], limits).unwrap();
        append_batch_with_limits(
            dir.path(),
            &[
                mk("D1", "tokenized", "x", None),
                mk("D2", "tokenized", "x", None),
            ],
            limits,
        )
        .unwrap();
        append_batch_with_limits(dir.path(), &[mk("E0", "tokenized", "e0", None)], limits).unwrap();
        append_batch_with_limits(dir.path(), &[mk("E1", "tokenized", "e1", None)], limits).unwrap();
        let got = ids(dir.path());
        assert!(!got.contains(&"D0".to_string()), "盘上旧副本出列:{got:?}");
        assert!(got.contains(&"D1".to_string()), "批内两条都在:{got:?}");
        assert!(got.contains(&"D2".to_string()), "批内两条都在:{got:?}");
        assert_eq!(got.len(), 4, "池不得超上限:{got:?}");
    }

    #[test]
    fn restore_patch_survives_when_another_record_still_carries_the_token() {
        // 内容寻址:同一 token 两条记录,淘汰其一后 patch 不得被当孤儿删掉。
        let dir = tempfile::tempdir().unwrap();
        let limits = lim(2, 2, 1, 1);
        append_batch_with_limits(
            dir.path(),
            &[mk("R0", "tokenized", "r0", Some("shared"))],
            limits,
        )
        .unwrap();
        append_batch_with_limits(
            dir.path(),
            &[mk("R1", "tokenized", "r1", Some("shared"))],
            limits,
        )
        .unwrap();
        append_restore(dir.path(), "shared", &now_ts(), 2).unwrap();
        // 触发淘汰:最旧的 R0 出列,token 仍在 R1 上。
        append_batch_with_limits(dir.path(), &[mk("R2", "tokenized", "r2", None)], limits).unwrap();
        let text = std::fs::read_to_string(events_file(dir.path())).unwrap();
        assert!(
            text.contains("\"record_type\":\"restore\""),
            "patch 不得被误删"
        );
        let recs = load(dir.path());
        let survivor = recs.iter().find(|r| r.id == "R1").unwrap();
        assert_eq!(survivor.restore_count, 2, "幸存记录的恢复计数不丢");
    }

    #[test]
    fn restore_patch_is_removed_when_no_surviving_record_carries_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let limits = lim(2, 2, 1, 1);
        append_batch_with_limits(
            dir.path(),
            &[mk("R0", "tokenized", "r0", Some("t0"))],
            limits,
        )
        .unwrap();
        append_batch_with_limits(
            dir.path(),
            &[mk("R1", "tokenized", "r1", Some("t1"))],
            limits,
        )
        .unwrap();
        append_restore(dir.path(), "t0", &now_ts(), 1).unwrap();
        append_batch_with_limits(
            dir.path(),
            &[mk("R2", "tokenized", "r2", Some("t2"))],
            limits,
        )
        .unwrap();
        let text = std::fs::read_to_string(events_file(dir.path())).unwrap();
        assert!(
            !text.contains("\"record_type\":\"restore\""),
            "孤儿 patch 须清理"
        );
        assert!(load(dir.path()).iter().all(|r| r.restore_count == 0));
    }

    #[test]
    fn incoming_token_counts_as_surviving_so_the_patch_is_not_orphaned() {
        // 同 token 重放:被淘汰旧副本的 token 由 incoming 接手,patch 必须
        // 保留并挂到新副本上(恢复计数与时间不清零)。
        let dir = tempfile::tempdir().unwrap();
        let limits = lim(2, 2, 1, 1);
        append_batch_with_limits(
            dir.path(),
            &[mk("R0", "tokenized", "r0", Some("shared"))],
            limits,
        )
        .unwrap();
        append_batch_with_limits(dir.path(), &[mk("R1", "tokenized", "r1", None)], limits).unwrap();
        append_restore(dir.path(), "shared", &now_ts(), 3).unwrap();
        append_batch_with_limits(
            dir.path(),
            &[mk("R2", "tokenized", "r2", Some("shared"))],
            limits,
        )
        .unwrap();
        let recs = load(dir.path());
        let replay = recs.iter().find(|r| r.id == "R2").expect("重放副本应在");
        assert_eq!(replay.restore_count, 3, "恢复计数不得被清空");
        let text = std::fs::read_to_string(events_file(dir.path())).unwrap();
        assert!(
            text.contains("\"record_type\":\"restore\""),
            "patch 不得被误删"
        );
    }

    #[test]
    fn incoming_larger_than_pool_cap_keeps_the_pool_within_cap() {
        // 单批 incoming 超过池容量:池容量是硬上限,只保留**最新**的 cap 条。
        let dir = tempfile::tempdir().unwrap();
        let limits = lim(3, 3, 2, 2);
        let big: Vec<PrivacyRecord> = (0..5)
            .map(|i| mk(&format!("r{i}"), "tokenized", &format!("orig-{i}"), None))
            .collect();
        append_batch_with_limits(dir.path(), &big, limits).unwrap();
        assert_eq!(load(dir.path()).len(), 3, "池不得超上限");
        assert_eq!(
            ids(dir.path()),
            vec!["r2", "r3", "r4"],
            "超容量的 incoming 只保留最新的 cap 条"
        );
        // 池已满时再来一批超容量 incoming:仍然收敛到 cap。
        let big2: Vec<PrivacyRecord> = (5..10)
            .map(|i| mk(&format!("r{i}"), "tokenized", &format!("orig-{i}"), None))
            .collect();
        append_batch_with_limits(dir.path(), &big2, limits).unwrap();
        assert_eq!(load(dir.path()).len(), 3, "池不得超上限");
        assert_eq!(ids(dir.path()), vec!["r7", "r8", "r9"]);
    }

    #[test]
    fn file_already_over_cap_converges_to_the_cap_on_the_next_batch() {
        // 已有文件超过上限(旧版本 / 外部改写):下一批必须把它压回上限。
        let dir = tempfile::tempdir().unwrap();
        let roomy = lim(100, 100, 1, 1);
        let six: Vec<PrivacyRecord> = (0..6)
            .map(|i| mk(&format!("r{i}"), "tokenized", &format!("orig-{i}"), None))
            .collect();
        append_batch_with_limits(dir.path(), &six, roomy).unwrap();
        assert_eq!(load(dir.path()).len(), 6);
        let tight = lim(4, 4, 1, 1);
        append_batch_with_limits(dir.path(), &[mk("r6", "tokenized", "orig-6", None)], tight)
            .unwrap();
        let got = ids(dir.path());
        assert_eq!(got.len(), 4, "超上限的文件必须被压回上限:{got:?}");
        assert_eq!(got, vec!["r3", "r4", "r5", "r6"], "按 FIFO 腾位:{got:?}");
    }

    #[test]
    fn count_cache_stays_consistent_with_the_file_across_batches() {
        // 计数缓存若与物理记录脱节,满额判定就会失准(池会超上限)。
        let dir = tempfile::tempdir().unwrap();
        let limits = lim(4, 4, 1, 1);
        append_batch_with_limits(dir.path(), &[mk("A", "tokenized", "a", None)], limits).unwrap();
        append_batch_with_limits(dir.path(), &[mk("B", "tokenized", "b", None)], limits).unwrap();
        append_batch_with_limits(
            dir.path(),
            &[
                mk("C", "tokenized", "c", None),
                mk("D", "tokenized", "d", None),
            ],
            limits,
        )
        .unwrap();
        assert_eq!(load(dir.path()).len(), 4, "恰好到上限,不得提前淘汰");
        append_batch_with_limits(dir.path(), &[mk("E", "tokenized", "e", None)], limits).unwrap();
        assert_eq!(load(dir.path()).len(), 4, "满额后追加必须淘汰,池不得超上限");
    }

    #[test]
    fn external_file_edits_and_replacement_invalidate_count() {
        for replace in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let limits = lim(2, 2, 1, 1);
            append_batch_with_limits(dir.path(), &[mk("old", "tokenized", "old", None)], limits)
                .unwrap();
            let path = events_file(dir.path());
            let replacement = dir.path().join("replacement");
            let target = if replace { &replacement } else { &path };
            if replace {
                super::super::jsonl::append_records(
                    target,
                    &[
                        mk("one", "tokenized", "one", None),
                        mk("two", "tokenized", "two", None),
                    ],
                )
                .unwrap();
                std::fs::rename(target, &path).unwrap();
            } else {
                super::super::jsonl::append_records(target, &[mk("two", "tokenized", "two", None)])
                    .unwrap();
            }
            append_batch_with_limits(
                dir.path(),
                &[mk("three", "tokenized", "three", None)],
                limits,
            )
            .unwrap();
            assert_eq!(ids(dir.path()), ["two", "three"], "replace={replace}");
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn same_length_overwrite_with_restored_mtime_invalidates_count() {
        let dir = tempfile::tempdir().unwrap();
        let limits = lim(3, 3, 1, 1);
        let path = events_file(dir.path());
        let mut first = serde_json::to_vec(&mk("old", "tokenized", "old", None)).unwrap();
        first.extend(std::iter::repeat_n(b' ', 4096));
        first.push(b'\n');
        std::fs::write(&path, first).unwrap();
        append_batch_with_limits(
            dir.path(),
            &[mk("cached", "tokenized", "cached", None)],
            limits,
        )
        .unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let before_stamp = super::super::jsonl::test_file_stamp(&path);
        super::super::jsonl::wait_for_change_time_tick(dir.path(), &path);
        let mut replacement = Vec::new();
        for id in ["one", "two", "three"] {
            serde_json::to_writer(&mut replacement, &mk(id, "tokenized", id, None)).unwrap();
            replacement.push(b'\n');
        }
        assert!(replacement.len() < metadata.len() as usize);
        replacement.resize(metadata.len() as usize, b' ');
        std::fs::write(&path, &replacement).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(metadata.modified().unwrap()))
            .unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            metadata.modified().unwrap()
        );
        let after_stamp = super::super::jsonl::test_file_stamp(&path);
        super::super::jsonl::assert_stamp_differs_only_by_change_time(&before_stamp, &after_stamp);
        drop((before_stamp, after_stamp));
        append_batch_with_limits(dir.path(), &[mk("four", "tokenized", "four", None)], limits)
            .unwrap();
        assert_eq!(ids(dir.path()), ["two", "three", "four"]);
    }

    // 使用真实批量写入器落下完整非空前缀,随后模拟后续行的 I/O 错误。
    // 不伪造计数缓存、不修改进程级文件限额,与并行测试完全隔离。
    fn append_two_then_fail(
        log: &BoundLog,
        recs: &[PrivacyRecord],
        _: Option<&super::super::jsonl::FileStamp>,
    ) -> io::Result<Option<super::super::jsonl::FileStamp>> {
        log.append_records(&recs[..2])?;
        Err(io::Error::from_raw_os_error(5))
    }

    #[test]
    fn partial_batch_append_error_recounts_before_next_write_for_both_pools() {
        let dir = tempfile::tempdir().unwrap();
        let limits = lim(4, 3, 2, 2);
        append_batch_with_limits(
            dir.path(),
            &[
                mk("t0", "tokenized", "t0", None),
                mk("t1", "tokenized", "t1", None),
                mk("w0", "warned", "w0", None),
            ],
            limits,
        )
        .unwrap();
        let failed = [
            mk("t2", "tokenized", "t2", None),
            mk("w1", "warned", "w1", None),
            mk("t-unwritten", "tokenized", "t-unwritten", None),
            mk("w-unwritten", "warned", "w-unwritten", None),
        ];
        let err = append_batch_with_writer(dir.path(), &failed, limits, None, append_two_then_fail)
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(5), "原样返回追加错误");
        assert_eq!(ids(dir.path()), vec!["t0", "t1", "w0", "t2", "w1"]);
        assert_eq!(rewrites(dir.path()), 0, "失败批次尚未触及任一池上限");

        append_batch_with_limits(
            dir.path(),
            &[
                mk("t3", "tokenized", "t3", None),
                mk("t4", "tokenized", "t4", None),
            ],
            limits,
        )
        .unwrap();
        assert_eq!(
            ids(dir.path()),
            vec!["t1", "w0", "t2", "w1", "t3", "t4"],
            "恢复追加应按盘上三条 tokenized 腾位,warned 历史不受影响"
        );
        assert_eq!(rewrites(dir.path()), 1);

        append_batch_with_limits(
            dir.path(),
            &[
                mk("w2", "warned", "w2", None),
                mk("w3", "warned", "w3", None),
            ],
            limits,
        )
        .unwrap();
        assert_eq!(
            ids(dir.path()),
            vec!["t1", "t2", "w1", "t3", "t4", "w2", "w3"],
            "warned 也必须按真实计数独立腾位,tokenized 历史不受影响"
        );
        assert_eq!(rewrites(dir.path()), 2);
    }

    #[test]
    fn partial_batch_append_error_after_eviction_recounts_before_next_write() {
        let dir = tempfile::tempdir().unwrap();
        let limits = lim(4, 3, 2, 2);
        let seed: Vec<PrivacyRecord> = (0..4)
            .map(|i| mk(&format!("t{i}"), "tokenized", &format!("t{i}"), None))
            .chain((0..3).map(|i| mk(&format!("w{i}"), "warned", &format!("w{i}"), None)))
            .collect();
        append_batch_with_limits(dir.path(), &seed, limits).unwrap();
        let failed = [
            mk("t4", "tokenized", "t4", None),
            mk("w3", "warned", "w3", None),
            mk("t-unwritten", "tokenized", "t-unwritten", None),
            mk("w-unwritten", "warned", "w-unwritten", None),
        ];
        let err = append_batch_with_writer(dir.path(), &failed, limits, None, append_two_then_fail)
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(5), "原样返回追加错误");
        assert_eq!(rewrites(dir.path()), 1, "双池同时腾位也只重写一次");
        assert_eq!(ids(dir.path()), vec!["t2", "t3", "w2", "t4", "w3"]);

        append_batch_with_limits(
            dir.path(),
            &[
                mk("t5", "tokenized", "t5", None),
                mk("w4", "warned", "w4", None),
                mk("t6", "tokenized", "t6", None),
                mk("w5", "warned", "w5", None),
            ],
            limits,
        )
        .unwrap();
        assert_eq!(
            ids(dir.path()),
            vec!["t3", "t4", "w3", "t5", "w4", "t6", "w5"],
            "先前重写后的部分追加也必须重计,两池均不得超上限"
        );
        assert_eq!(rewrites(dir.path()), 2, "恢复批次最多再重写一次");
    }
}

/// 完成锚(test_observability::AppendWatch)边界回归(2026-11-22 Task 6):
/// 真实 append Ok 才推进、失败 / 空批 / 其它目录不推进、晚 await 不丢、
/// drop 注销、信号侧对未观测目录零积累。
#[cfg(test)]
mod watch_tests {
    use super::test_observability::{self, WatchCounts};
    use super::*;
    use std::io;
    use std::time::Duration;

    fn one(id: &str) -> PrivacyRecord {
        PrivacyRecord {
            record_type: "tokenize".into(),
            id: id.into(),
            ts: now_ts(),
            agent: "a".into(),
            route_entry: "p:m".into(),
            category: "email".into(),
            action: "tokenized".into(),
            original: format!("orig-{id}"),
            token: None,
            restore_count: 0,
            last_restore_ts: None,
            occurrences: 1,
            first_seen: None,
            last_seen: None,
            schema_version: None,
            request_id: None,
            app_version: None,
            rule_version: None,
            protocol: None,
            field_path: None,
            content_kind: None,
            confidence: None,
            decision_reason: None,
        }
    }

    #[test]
    fn watch_counts_batches_after_real_write_and_late_await_does_not_miss() {
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // 注册先于写(生产测试里 = 先于发请求);写全部完成后才 await。
        let watch = test_observability::register(dir.path());
        append_batch(dir.path(), &[one("t1")]).unwrap();
        append_batch(dir.path(), &[one("t2")]).unwrap();
        append_restores_with_request_id(dir.path(), &[("tk".into(), 1)], &now_ts(), None).unwrap();
        assert_eq!(
            watch.counts(),
            WatchCounts {
                tokenize: 2,
                restore: 1
            },
            "完成先于 await 的信号必须已累计,晚 await 不丢"
        );
        rt.block_on(watch.wait(
            WatchCounts {
                tokenize: 2,
                restore: 1,
            },
            Duration::from_secs(5),
        ));
    }

    #[test]
    fn watch_tokenize_and_restore_are_counted_separately() {
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let watch = test_observability::register(dir.path());
        // 只写 restore:tokenize 路不推进,restore 路 +1。
        append_restores_with_request_id(dir.path(), &[("tk".into(), 1)], &now_ts(), None).unwrap();
        assert_eq!(
            watch.counts(),
            WatchCounts {
                tokenize: 0,
                restore: 1
            }
        );
        append_batch(dir.path(), &[one("t1")]).unwrap();
        assert_eq!(
            watch.counts(),
            WatchCounts {
                tokenize: 1,
                restore: 1
            },
            "两路分开计数,不混"
        );
        rt.block_on(watch.wait(
            WatchCounts {
                tokenize: 1,
                restore: 1,
            },
            Duration::from_secs(5),
        ));
    }

    #[tokio::test]
    async fn watch_does_not_advance_for_other_dirs_or_failed_or_empty_batches() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let watch = test_observability::register(dir_a.path());

        // 其它目录的成功写不推进本目录的锚。
        append_batch(dir_b.path(), &[one("b1")]).unwrap();
        assert_eq!(watch.counts(), WatchCounts::default());

        // 空批零副作用:不推进。
        append_batch(dir_a.path(), &[]).unwrap();
        append_restores_with_request_id(dir_a.path(), &[], &now_ts(), None).unwrap();
        assert_eq!(watch.counts(), WatchCounts::default());

        // 注入失败的 writer:真实写 Err,锚不推进(既有尝试计数照常,不混)。
        let failed = [one("fx")];
        let err = append_batch_with_writer(
            dir_a.path(),
            &failed,
            PrivacyLogLimits::default(),
            None,
            |_, _, _| Err(io::Error::other("injected")),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "injected");
        assert_eq!(watch.counts(), WatchCounts::default(), "失败批不伪报成功");
        assert_eq!(
            test_observability::snapshot(dir_a.path()).1,
            1,
            "尝试计数仍在(与完成锚独立)"
        );

        // restore 失败(events 文件路径被占成目录):restore 路不推进。
        let dir_c = tempfile::tempdir().unwrap();
        let watch_c = test_observability::register(dir_c.path());
        std::fs::create_dir(dir_c.path().join(EVENTS_FILE_NAME)).unwrap();
        append_restores_with_request_id(dir_c.path(), &[("tk".into(), 1)], &now_ts(), None)
            .unwrap_err();
        assert_eq!(watch_c.counts(), WatchCounts::default());
    }

    #[test]
    fn watch_drop_unregisters_and_unobserved_dirs_accumulate_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(test_observability::observer_count(dir.path()), 0);
        let watch = test_observability::register(dir.path());
        assert_eq!(test_observability::observer_count(dir.path()), 1);
        drop(watch);
        assert_eq!(
            test_observability::observer_count(dir.path()),
            0,
            "drop 注销,目录登记项随之清除"
        );
        // 注销后再写:信号侧不得重建登记项(未观测目录零积累)。
        append_batch(dir.path(), &[one("t1")]).unwrap();
        assert_eq!(test_observability::observer_count(dir.path()), 0);
    }

    /// 同一目录并发多个观察端各自独立累计、互不注销。
    #[test]
    fn watch_handles_on_same_dir_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let w1 = test_observability::register(dir.path());
        let w2 = test_observability::register(dir.path());
        assert_eq!(test_observability::observer_count(dir.path()), 2);
        append_batch(dir.path(), &[one("t1")]).unwrap();
        assert_eq!(w1.counts().tokenize, 1);
        assert_eq!(w2.counts().tokenize, 1);
        drop(w1);
        assert_eq!(test_observability::observer_count(dir.path()), 1);
        append_batch(dir.path(), &[one("t2")]).unwrap();
        assert_eq!(w2.counts().tokenize, 2, "剩余观察端继续累计");
        rt.block_on(w2.wait(
            WatchCounts {
                tokenize: 2,
                restore: 0,
            },
            Duration::from_secs(5),
        ));
    }

    /// 未观测目录(从未注册)大量写之后,登记表里仍无该目录 —— 信号侧
    /// 零积累,也没有跨测试串数。
    #[test]
    fn unobserved_dir_never_appears_in_registry() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..3 {
            append_batch(dir.path(), &[one(&format!("u{i}"))]).unwrap();
        }
        append_restores_with_request_id(dir.path(), &[("tk".into(), 1)], &now_ts(), None).unwrap();
        assert_eq!(test_observability::observer_count(dir.path()), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_records(dir: &Path) -> Vec<PrivacyRecord> {
        super::load_records(dir).unwrap()
    }

    fn filtered_records(dir: &Path, filter: &PrivacyFilter) -> Vec<PrivacyRecord> {
        super::filtered_records(dir, filter).unwrap()
    }

    fn stats(dir: &Path) -> PrivacyStats {
        super::stats(dir).unwrap()
    }

    fn stats_window(dir: &Path, since: Option<&str>, until: Option<&str>) -> PrivacyStats {
        super::stats_window(dir, since, until).unwrap()
    }

    fn rec(id: &str, ts: &str, token: Option<&str>) -> PrivacyRecord {
        PrivacyRecord {
            record_type: "tokenize".into(),
            id: id.into(),
            ts: ts.into(),
            agent: "claude-code".into(),
            route_entry: "p_a:m1".into(),
            category: "email".into(),
            action: "tokenized".into(),
            original: "a@b.com".into(),
            token: token.map(|s| s.into()),
            restore_count: 0,
            last_restore_ts: None,
            occurrences: 1,
            first_seen: None,
            last_seen: None,
            schema_version: None,
            request_id: None,
            app_version: None,
            rule_version: None,
            protocol: None,
            field_path: None,
            content_kind: None,
            confidence: None,
            decision_reason: None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_log_rejects_query_quota_append_and_clear() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let path = events_file(dir.path());
        let target = dir.path().join("target");
        let record = rec("old", &now_ts(), Some("fixture-token"));
        let bytes = serde_json::to_vec(&record).unwrap();
        std::fs::write(&target, &bytes).unwrap();
        symlink(&target, &path).unwrap();
        assert!(super::load_records(dir.path()).is_err());
        let limits = PrivacyLogLimits {
            max_records: 1,
            tokenized_evict_batch: 1,
            ..Default::default()
        };
        assert!(append_batch_with_limits(dir.path(), &[record], limits).is_err());
        assert!(super::clear(dir.path()).is_err());
        assert!(std::fs::symlink_metadata(path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(target).unwrap(), bytes);
    }

    #[cfg(windows)]
    #[test]
    fn windows_reparse_log_rejects_query_quota_append_and_clear() {
        use super::super::jsonl::{create_junction, is_reparse_point, try_create_file_symlink};

        let dir = tempfile::tempdir().unwrap();
        let path = events_file(dir.path());
        let target_dir = dir.path().join("target-dir");
        std::fs::create_dir(&target_dir).unwrap();
        let sentinel = target_dir.join("sentinel");
        std::fs::write(&sentinel, b"outside").unwrap();
        create_junction(&target_dir, &path);

        let record = rec("old", &now_ts(), Some("fixture-token"));
        let limits = PrivacyLogLimits {
            max_records: 1,
            tokenized_evict_batch: 1,
            ..Default::default()
        };
        let assert_all_rejected = || {
            assert!(super::load_records(dir.path()).is_err());
            assert!(
                append_batch_with_limits(dir.path(), std::slice::from_ref(&record), limits)
                    .is_err()
            );
            assert!(append_restores_with_request_id(
                dir.path(),
                &[("fixture-token".into(), 1)],
                &now_ts(),
                None,
            )
            .is_err());
            assert!(matches!(
                super::clear(dir.path()),
                Err(PrivacyClearError::Read(_))
            ));
            assert!(matches!(
                clear_filtered(dir.path(), &PrivacyFilter::default()),
                Err(PrivacyClearError::Read(_))
            ));
            assert!(matches!(
                clear_all_logs(dir.path()),
                Err(ClearAllLogsError::Privacy(PrivacyClearError::Read(_)))
            ));
        };

        assert_all_rejected();
        assert!(is_reparse_point(&path));
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"outside");

        // 悬空 junction 同样不得落回 NotFound 空日志分支。
        std::fs::remove_dir_all(&target_dir).unwrap();
        assert_all_rejected();
        assert!(is_reparse_point(&path));
        assert!(!target_dir.exists());
        std::fs::remove_dir(&path).unwrap();

        // 若环境允许文件符号链接，同步覆盖指向普通目标文件的全部路径。
        let target_file = dir.path().join("target");
        let bytes = serde_json::to_vec(&record).unwrap();
        std::fs::write(&target_file, &bytes).unwrap();
        if try_create_file_symlink(&target_file, &path) {
            assert_all_rejected();
            assert!(is_reparse_point(&path));
            assert_eq!(std::fs::read(&target_file).unwrap(), bytes);
            std::fs::remove_file(&path).unwrap();

            let missing = dir.path().join("missing");
            assert!(try_create_file_symlink(&missing, &path));
            assert_all_rejected();
            assert!(is_reparse_point(&path));
            assert!(!missing.exists());
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn append_and_load_merges_restore_patch_to_latest_record() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(dir.path(), &rec("r1", "2026-10-20T01:00:00Z", Some("tokA"))).unwrap();
        append_tokenize(dir.path(), &rec("r2", "2026-10-21T01:00:00Z", Some("tokA"))).unwrap();
        append_restore(dir.path(), "tokA", "2026-10-21T01:00:05Z", 2).unwrap();
        let recs = load_records(dir.path());
        assert_eq!(recs.len(), 2);
        // patch 挂**最近一条**同 token 记录(内容寻址,恢复在其响应流内)。
        assert_eq!(recs[0].restore_count, 0);
        assert_eq!(recs[1].restore_count, 2);
        assert_eq!(
            recs[1].last_restore_ts.as_deref(),
            Some("2026-10-21T01:00:05Z")
        );
    }

    #[test]
    fn tokenize_and_restore_preserve_records_around_torn_and_unterminated_lines() {
        let ts = now_ts();
        for torn in [true, false] {
            for restore_first in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let mut bytes = serde_json::to_vec(&rec("old", &ts, Some("tokA"))).unwrap();
                if torn {
                    bytes.extend_from_slice(b"\n{\"original\":\"\xe2\x82");
                }
                std::fs::write(events_file(dir.path()), bytes).unwrap();
                assert_eq!(load_records(dir.path())[0].id, "old");
                let restore = || append_restore(dir.path(), "tokA", &ts, 2).unwrap();
                let tokenize =
                    || append_tokenize(dir.path(), &rec("new", &ts, Some("tokB"))).unwrap();
                if restore_first {
                    restore();
                    tokenize();
                } else {
                    tokenize();
                    restore();
                }
                let records = load_records(dir.path());
                assert_eq!(
                    records.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
                    ["old", "new"]
                );
                assert_eq!(records[0].restore_count, 2);
            }
        }
    }

    #[test]
    fn restore_patch_for_unknown_token_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(dir.path(), &rec("r1", "2026-10-20T01:00:00Z", Some("tokA"))).unwrap();
        append_restore(dir.path(), "ghost", "2026-10-21T01:00:00Z", 1).unwrap();
        let recs = load_records(dir.path());
        assert_eq!(recs[0].restore_count, 0);
    }

    #[test]
    fn restore_count_saturates_across_existing_record_and_multiple_patches() {
        let dir = tempfile::tempdir().unwrap();
        let mut record = rec("r1", &now_ts(), Some("tokA"));
        record.restore_count = 1;
        append_tokenize(dir.path(), &record).unwrap();
        record.id = "r2".into();
        record.token = Some("tokB".into());
        append_tokenize(dir.path(), &record).unwrap();
        append_restore(dir.path(), "tokA", &now_ts(), u64::MAX).unwrap();
        append_restore(dir.path(), "tokA", &now_ts(), 1).unwrap();
        let records = load_records(dir.path());
        assert_eq!(records[0].restore_count, u64::MAX);
        assert_eq!(aggregate_by_content(records)[0].restore_count, u64::MAX);
        assert_eq!(stats(dir.path()).restore_events, u64::MAX);
    }

    #[test]
    fn restore_only_activity_bounds_old_patches_and_preserves_recent_requests() {
        let dir = tempfile::tempdir().unwrap();
        let file = events_file(dir.path());
        let old_high_ts = "2026-10-22T01:00:09Z";
        let other_ts = "2026-10-22T01:00:08Z";

        // 模拟此前版本写下的物理文件，当前进程尚未缓存计数。
        crate::gateway::jsonl::append_records(&file, &[rec("r1", &now_ts(), Some("tokA"))])
            .unwrap();
        let historical: Vec<_> = (0..PRIVACY_MAX_RESTORE_PATCH_LINES)
            .map(|index| RestorePatch {
                record_type: "restore".into(),
                token: "tokA".into(),
                count: 2,
                ts: if index == 0 { old_high_ts } else { other_ts }.into(),
                request_id: Some(format!("old-{index}")),
            })
            .collect();
        crate::gateway::jsonl::append_records(&file, &historical).unwrap();

        append_restore_with_request_id(dir.path(), "tokA", other_ts, 3, Some("request-new"))
            .unwrap();

        assert!(read_lines(dir.path()).unwrap().len() < PRIVACY_MAX_RESTORE_PATCH_LINES);
        let raw = std::fs::read_to_string(&file).unwrap();
        assert!(!raw.contains(r#""request_id":"old-0""#));
        assert!(raw.contains(r#""request_id":"request-new""#));
        assert!(raw.contains(&format!(
            r#""request_id":"old-{}""#,
            PRIVACY_MAX_RESTORE_PATCH_LINES - 1
        )));
        let records = load_records(dir.path());
        assert_eq!(
            records[0].restore_count,
            2 * PRIVACY_MAX_RESTORE_PATCH_LINES as u64 + 3
        );
        assert_eq!(records[0].last_restore_ts.as_deref(), Some(old_high_ts));
    }

    #[test]
    fn patch_compaction_preserves_filtered_views_and_legacy_timestamp_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = events_file(dir.path());
        let mut first = rec("first", &now_ts(), Some("tokA"));
        first.last_restore_ts = Some("2026-10-22T01:00:59Z".into());
        first.restore_count = 7;
        let second = PrivacyRecord {
            id: "second".into(),
            agent: "codex".into(),
            ..first.clone()
        };
        crate::gateway::jsonl::append_records(&path, &[first, second]).unwrap();
        let patch = |token: &str, ts: &str, count| RestorePatch {
            record_type: "restore".into(),
            token: token.into(),
            ts: ts.into(),
            count,
            request_id: Some("fixture".into()),
        };
        crate::gateway::jsonl::append_records(
            &path,
            &[
                patch("tokA", "2026-10-22T01:00:09Z", 1),
                patch("tokA", "legacy-invalid-ts", 2),
                patch("tokA", "2026-10-22T01:00:04Z", 4),
            ],
        )
        .unwrap();
        crate::gateway::jsonl::append_records(
            &path,
            &vec![patch("orphan", "2026-10-22T01:00:08Z", 1); PRIVACY_RECENT_RESTORE_PATCH_LINES],
        )
        .unwrap();
        let log = BoundLog::open(dir.path(), EVENTS_FILE_NAME, true)
            .unwrap()
            .unwrap();
        compact_restore_patches(dir.path(), &log, vec![]).unwrap();
        for (agent, id) in [("claude-code", "first"), ("codex", "second")] {
            let filter = PrivacyFilter {
                agent: Some(agent.into()),
                ..Default::default()
            };
            let records = filtered_records(dir.path(), &filter);
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].id, id);
            assert_eq!(records[0].restore_count, 14);
            assert_eq!(
                records[0].last_restore_ts.as_deref(),
                Some("2026-10-22T01:00:04Z")
            );
        }
    }

    #[test]
    fn full_clear_fences_queued_writes_but_preserves_new_batches() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let initial = write_generation(dir.path());
        let other_initial = write_generation(other.path());
        let ts = now_ts();
        let stale = rec("old", &ts, Some("tokA"));
        append_batch_at_generation(dir.path(), std::slice::from_ref(&stale), initial).unwrap();
        clear(dir.path()).unwrap();
        let current = write_generation(dir.path());
        let fresh = rec("new", &ts, Some("tokA"));
        append_batch_at_generation(dir.path(), std::slice::from_ref(&fresh), current).unwrap();
        append_batch_at_generation(dir.path(), std::slice::from_ref(&stale), initial).unwrap();
        append_restores_at_generation(
            dir.path(),
            &[("tokA".into(), 99)],
            &ts,
            Some("stale"),
            initial,
        )
        .unwrap();
        append_restores_at_generation(
            dir.path(),
            &[("tokA".into(), 2)],
            &ts,
            Some("fresh"),
            current,
        )
        .unwrap();
        append_batch_at_generation(other.path(), &[stale], other_initial).unwrap();

        let records = load_records(dir.path());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, "new");
        assert_eq!(records[0].restore_count, 2);
        assert_eq!(load_records(other.path()).len(), 1);
    }

    #[test]
    fn failed_clear_keeps_the_write_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let generation = write_generation(path);
        let active = events_file(path);
        append_tokenize(path, &rec("original", &now_ts(), Some("tokA"))).unwrap();
        let original = std::fs::read(&active).unwrap();
        let blocked = path.join(format!("{EVENTS_FILE_NAME}.tmp"));
        std::fs::create_dir(&blocked).unwrap();
        assert!(matches!(clear(path), Err(PrivacyClearError::Write(_))));
        assert_eq!(std::fs::read(&active).unwrap(), original);
        assert_eq!(write_generation(path), generation);
        std::fs::remove_dir(blocked).unwrap();
        append_batch_at_generation(
            path,
            &[rec("still-valid", &now_ts(), Some("tokA"))],
            generation,
        )
        .unwrap();
        assert_eq!(load_records(path).len(), 2);
    }

    #[test]
    fn full_clear_removes_temporary_files_in_all_three_log_namespaces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let names = [
            EVENTS_FILE_NAME,
            super::super::request_log::REQUEST_EVENTS_FILE_NAME,
            super::super::compatibility_log::COMPATIBILITY_EVENTS_FILE_NAME,
        ];
        let temps = names.map(|name| {
            [
                path.join(format!("{name}.tmp")),
                path.join(format!("{name}.8302c94a-1de4-4bb6-8c88-e5875b9228c9.tmp")),
            ]
        });
        for temp in temps.iter().flatten() {
            std::fs::write(temp, b"stale rewrite data").unwrap();
        }
        let unrelated = path.join(format!("{EVENTS_FILE_NAME}.unrelated.tmp"));
        std::fs::write(&unrelated, b"external file").unwrap();
        append_tokenize(path, &rec("existing", &now_ts(), Some("tokA"))).unwrap();

        assert_eq!(clear_all_logs(path).unwrap(), 1);

        for temp in temps.iter().flatten() {
            assert!(!temp.exists());
        }
        for name in names {
            assert!(std::fs::read(path.join(name)).unwrap().is_empty());
        }
        assert_eq!(std::fs::read(unrelated).unwrap(), b"external file");
    }

    #[cfg(unix)]
    #[test]
    fn full_clear_never_follows_a_temporary_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let outside = path.join("external-file");
        std::fs::write(&outside, b"external contents").unwrap();
        let temp = path.join(format!("{EVENTS_FILE_NAME}.tmp"));
        std::os::unix::fs::symlink(&outside, &temp).unwrap();

        assert!(matches!(clear(path), Err(PrivacyClearError::Write(_))));

        assert_eq!(std::fs::read(&outside).unwrap(), b"external contents");
        assert!(std::fs::symlink_metadata(&temp).unwrap().is_symlink());
    }

    #[cfg(windows)]
    #[test]
    fn windows_full_clear_never_follows_a_temporary_reparse_point() {
        use super::super::jsonl::{create_junction, is_reparse_point, try_create_file_symlink};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let outside_dir = path.join("external-dir");
        std::fs::create_dir(&outside_dir).unwrap();
        let sentinel = outside_dir.join("sentinel");
        std::fs::write(&sentinel, b"external contents").unwrap();
        let temp = path.join(format!("{EVENTS_FILE_NAME}.tmp"));
        create_junction(&outside_dir, &temp);

        assert!(matches!(clear(path), Err(PrivacyClearError::Write(_))));

        assert_eq!(std::fs::read(&sentinel).unwrap(), b"external contents");
        assert!(is_reparse_point(&temp));

        std::fs::remove_dir_all(&outside_dir).unwrap();
        assert!(matches!(clear(path), Err(PrivacyClearError::Write(_))));
        assert!(is_reparse_point(&temp));
        std::fs::remove_dir(&temp).unwrap();

        let outside_file = path.join("external-file");
        std::fs::write(&outside_file, b"external file contents").unwrap();
        if try_create_file_symlink(&outside_file, &temp) {
            assert!(matches!(clear(path), Err(PrivacyClearError::Write(_))));
            assert_eq!(
                std::fs::read(&outside_file).unwrap(),
                b"external file contents"
            );
            assert!(is_reparse_point(&temp));
            std::fs::remove_file(&temp).unwrap();
        }
    }

    #[test]
    fn clearing_all_logs_never_accepts_the_middle_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let old = write_generation(path);
        let mut middle = None;
        clear_all_logs_with(
            path,
            |path, log| {
                let generation = write_generation(path);
                middle = Some(generation);
                assert!(!accepts_write_generation(path, old));
                assert!(!accepts_write_generation(path, generation));
                super::super::request_log::clear_in_directory(path, log)
            },
            |path, log| {
                assert!(!accepts_write_generation(path, write_generation(path)));
                super::super::compatibility_log::clear_in_directory(path, log)
            },
        )
        .unwrap();
        let fresh = write_generation(path);
        assert_ne!(Some(fresh), middle);
        assert!(accepts_write_generation(path, fresh));
        assert!(!accepts_write_generation(path, middle.unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn clearing_all_logs_keeps_the_same_directory() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("gateway");
        let original = root.path().join("original");
        std::fs::create_dir(&dir).unwrap();
        let names = [
            EVENTS_FILE_NAME,
            super::super::request_log::REQUEST_EVENTS_FILE_NAME,
            super::super::compatibility_log::COMPATIBILITY_EVENTS_FILE_NAME,
        ];
        for name in names {
            std::fs::write(dir.join(name), b"{}\n").unwrap();
        }
        clear_all_logs_with(
            &dir,
            |path, log| {
                std::fs::rename(path, &original)?;
                std::fs::create_dir(path)?;
                for name in names {
                    std::fs::write(path.join(name), b"replacement\n")?;
                }
                super::super::request_log::clear_in_directory(path, log)
            },
            super::super::compatibility_log::clear_in_directory,
        )
        .unwrap();
        for name in names {
            assert_eq!(std::fs::read(original.join(name)).unwrap(), b"");
            assert_eq!(std::fs::read(dir.join(name)).unwrap(), b"replacement\n");
        }
    }

    #[test]
    fn sibling_clear_failure_still_reopens_logging_with_a_new_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let old = write_generation(path);
        let mut middle = None;
        let result = clear_all_logs_with(
            path,
            |path, _| {
                middle = Some(write_generation(path));
                Err(io::Error::other("fixture"))
            },
            |_, _| panic!("request clear failed"),
        );
        assert!(matches!(result, Err(ClearAllLogsError::Request(_))));
        let fresh = write_generation(path);
        assert_ne!(Some(fresh), middle);
        assert!(accepts_write_generation(path, fresh));
        assert!(!accepts_write_generation(path, old));
        assert!(!accepts_write_generation(path, middle.unwrap()));
    }

    #[test]
    fn last_restore_ts_compares_as_datetime_not_string() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(dir.path(), &rec("r1", "2026-10-21T01:00:00Z", Some("tokA"))).unwrap();
        // 毫秒精度的旧值:字典序上 "…05Z" > "…04.500Z"(`Z` > `.`),但
        // 时间上 04.500 < 05 —— 必须按 DateTime 比较才不会被旧值回退。
        append_restore(dir.path(), "tokA", "2026-10-21T01:00:05Z", 1).unwrap();
        append_restore(dir.path(), "tokA", "2026-10-21T01:00:04.500Z", 1).unwrap();
        let recs = load_records(dir.path());
        assert_eq!(recs[0].restore_count, 2);
        assert_eq!(
            recs[0].last_restore_ts.as_deref(),
            Some("2026-10-21T01:00:05Z")
        );
    }

    #[test]
    fn fifo_eviction_drops_oldest_with_patches() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..PRIVACY_MAX_RECORDS + 3 {
            append_tokenize(
                dir.path(),
                &rec(
                    &format!("r{i}"),
                    "2026-10-20T01:00:00Z",
                    Some(&format!("t{i}")),
                ),
            )
            .unwrap();
        }
        let recs = load_records(dir.path());
        assert_eq!(recs.len(), PRIVACY_MAX_RECORDS);
        assert_eq!(recs[0].id, "r3"); // 最旧三条被淘汰
    }

    #[test]
    fn eviction_with_interleaved_patches_leaves_no_orphans() {
        let dir = tempfile::tempdir().unwrap();
        // r0 / r1 将被淘汰,其 patch 夹在记录之间——预扫必须扫全文件收齐
        // token,淘汰后不得残留孤儿 patch。
        append_tokenize(dir.path(), &rec("r0", "2026-10-20T01:00:00Z", Some("t0"))).unwrap();
        append_restore(dir.path(), "t0", "2026-10-20T01:00:01Z", 1).unwrap();
        append_tokenize(dir.path(), &rec("r1", "2026-10-20T01:00:00Z", Some("t1"))).unwrap();
        append_restore(dir.path(), "t1", "2026-10-20T01:00:01Z", 1).unwrap();
        // 填满到上限:r2..r_{MAX-1},并给幸存记录 r2 挂一条 patch。
        for i in 2..PRIVACY_MAX_RECORDS {
            append_tokenize(
                dir.path(),
                &rec(
                    &format!("r{i}"),
                    "2026-10-20T01:00:00Z",
                    Some(&format!("t{i}")),
                ),
            )
            .unwrap();
        }
        append_restore(dir.path(), "t2", "2026-10-20T01:00:02Z", 3).unwrap();
        // 再写两条:各触发一次淘汰(r0、r1 出列)。
        append_tokenize(dir.path(), &rec("rA", "2026-10-20T02:00:00Z", Some("tA"))).unwrap();
        append_tokenize(dir.path(), &rec("rB", "2026-10-20T03:00:00Z", Some("tB"))).unwrap();

        let recs = load_records(dir.path());
        assert_eq!(recs.len(), PRIVACY_MAX_RECORDS);
        assert_eq!(recs[0].id, "r2");
        assert_eq!(recs[0].restore_count, 3); // 幸存记录的 patch 仍在

        // 物理层:t0 / t1 的 patch 行不残留,全文件只剩 t2 一条 patch。
        let text = std::fs::read_to_string(events_file(dir.path())).unwrap();
        let patch_lines: Vec<&str> = text
            .lines()
            .filter(|l| matches!(serde_json::from_str::<Line>(l), Ok(Line::Patch(_))))
            .collect();
        assert_eq!(patch_lines.len(), 1);
        assert!(patch_lines[0].contains("\"token\":\"t2\""));
    }

    #[test]
    fn eviction_keeps_patch_when_token_survives_on_newer_record() {
        let dir = tempfile::tempdir().unwrap();
        // 内容寻址:同一 secret 两次命中 = 两条同 token 记录。r0 将被淘汰,
        // 但 r1 携带同一 token 幸存——其 patch 不得随 r0 误删。
        append_tokenize(
            dir.path(),
            &rec("r0", "2026-10-20T01:00:00Z", Some("shared")),
        )
        .unwrap();
        append_tokenize(
            dir.path(),
            &rec("r1", "2026-10-20T01:00:10Z", Some("shared")),
        )
        .unwrap();
        // patch 挂在 r1(当时最近一条同 token 记录)之后。
        append_restore(dir.path(), "shared", "2026-10-20T01:00:20Z", 2).unwrap();
        // 填满到上限:f0..f_{MAX-3},此刻 count = 2 + (MAX-2) = MAX。
        for i in 0..PRIVACY_MAX_RECORDS - 2 {
            append_tokenize(
                dir.path(),
                &rec(
                    &format!("f{i}"),
                    "2026-10-20T02:00:00Z",
                    Some(&format!("f{i}")),
                ),
            )
            .unwrap();
        }
        // 再写一条触发淘汰:excess=1,r0 出列;token "shared" 在 r1 上幸存。
        append_tokenize(dir.path(), &rec("fX", "2026-10-20T03:00:00Z", Some("fX"))).unwrap();

        let recs = load_records(dir.path());
        assert_eq!(recs.len(), PRIVACY_MAX_RECORDS);
        assert_eq!(recs[0].id, "r1"); // r0 被淘汰
                                      // 幸存记录的恢复计数与时间戳不丢。
        assert_eq!(recs[0].restore_count, 2);
        assert_eq!(
            recs[0].last_restore_ts.as_deref(),
            Some("2026-10-20T01:00:20Z")
        );
        // 物理层:shared 的 patch 行仍在文件里。
        let text = std::fs::read_to_string(events_file(dir.path())).unwrap();
        let patch_lines: Vec<&str> = text
            .lines()
            .filter(|l| matches!(serde_json::from_str::<Line>(l), Ok(Line::Patch(_))))
            .collect();
        assert_eq!(patch_lines.len(), 1);
        assert!(patch_lines[0].contains("\"token\":\"shared\""));
    }

    #[test]
    fn expired_records_dropped_on_load() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(dir.path(), &rec("old", "2020-01-01T00:00:00Z", Some("t"))).unwrap();
        append_tokenize(dir.path(), &rec("new", &now_ts(), Some("t2"))).unwrap();
        let recs = load_records(dir.path());
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].id, "new");
    }

    #[test]
    fn expired_records_evicted_on_rewrite_with_patches() {
        let dir = tempfile::tempdir().unwrap();
        // 过期记录 + 其 patch:淘汰重写时一并清除。
        append_tokenize(
            dir.path(),
            &rec("old", "2020-01-01T00:00:00Z", Some("tOld")),
        )
        .unwrap();
        append_restore(dir.path(), "tOld", "2020-01-01T00:00:01Z", 1).unwrap();
        for i in 0..PRIVACY_MAX_RECORDS {
            append_tokenize(
                dir.path(),
                &rec(
                    &format!("r{i}"),
                    "2026-10-20T01:00:00Z",
                    Some(&format!("t{i}")),
                ),
            )
            .unwrap();
        }
        // 淘汰实际在追加 r4999 时即触发:此刻 count==MAX(old + r0..r4998),
        // excess=1,过期的 old 与最旧未过期的 r0 一并淘汰;随后 rNew 追加时
        // count 已回落到 MAX-1,不再触发淘汰。
        append_tokenize(
            dir.path(),
            &rec("rNew", "2026-10-21T01:00:00Z", Some("tNew")),
        )
        .unwrap();
        let recs = load_records(dir.path());
        assert!(recs.iter().all(|r| r.id != "old"));
        assert!(recs.iter().any(|r| r.id == "rNew"));
        let text = std::fs::read_to_string(events_file(dir.path())).unwrap();
        assert!(!text.contains("tOld"));
    }

    #[test]
    fn count_read_failure_is_not_cached_and_append_retries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(events_file(dir.path())).unwrap();
        let record = mk(
            "retry",
            &now_ts(),
            "codex",
            "email",
            "tokenized",
            "p:m",
            None,
        );
        assert!(append_tokenize(dir.path(), &record).is_err());
        assert!(
            !count_cache().lock().unwrap().contains_key(dir.path()),
            "读取错误不得缓存为零"
        );
        std::fs::remove_dir(events_file(dir.path())).unwrap();
        append_tokenize(dir.path(), &record).unwrap();
        assert_eq!(load_records(dir.path()).len(), 1);
    }

    #[test]
    fn count_cache_is_per_dir() {
        // per-dir 隔离:两个 tempdir 交错 append,各自计数互不干扰。
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        for i in 0..3 {
            append_tokenize(
                dir_a.path(),
                &rec(&format!("a{i}"), "2026-10-20T01:00:00Z", None),
            )
            .unwrap();
            if i < 2 {
                append_tokenize(
                    dir_b.path(),
                    &rec(&format!("b{i}"), "2026-10-20T01:00:00Z", None),
                )
                .unwrap();
            }
        }
        assert_eq!(load_records(dir_a.path()).len(), 3);
        assert_eq!(load_records(dir_b.path()).len(), 2);
        assert_eq!(stats(dir_a.path()).total, 3);
        assert_eq!(stats(dir_b.path()).total, 2);
        // clear 只影响自己目录的计数与文件。
        assert_eq!(clear(dir_a.path()).unwrap(), 3);
        assert!(load_records(dir_a.path()).is_empty());
        assert_eq!(load_records(dir_b.path()).len(), 2);
        append_tokenize(dir_b.path(), &rec("b2", "2026-10-20T02:00:00Z", None)).unwrap();
        assert_eq!(load_records(dir_b.path()).len(), 3);
    }

    #[test]
    fn stats_aggregates_category_day_agent() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(dir.path(), &rec("r1", &now_ts(), None)).unwrap();
        let s = stats(dir.path());
        assert_eq!(s.total, 1);
        assert_eq!(s.by_category[0].category, "email");
        assert_eq!(s.by_category[0].action, "tokenized");
        assert_eq!(s.by_agent[0].agent, "claude-code");
        assert_eq!(s.by_day.len(), 1);
    }

    #[test]
    fn legacy_record_without_occurrences_counts_as_one() {
        // v1 落盘记录没有 occurrences / first_seen / last_seen 键:反序列化
        // 必须缺省为 1(否则老用户升级后统计整片归零)。
        let dir = tempfile::tempdir().unwrap();
        let line = format!(
            r#"{{"record_type":"tokenize","id":"legacy1","ts":"{}","agent":"kimi-code","route_entry":"p_a:m1","category":"id-cn","action":"tokenized","original":"110101199003071234","restore_count":0}}"#,
            now_ts()
        );
        std::fs::write(events_file(dir.path()), format!("{line}\n")).unwrap();
        let recs = load_records(dir.path());
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].occurrences, 1);
        let s = stats(dir.path());
        assert_eq!(s.total, 1);
        assert_eq!(s.by_action[0].count, 1);
        assert_eq!(s.by_action[0].unique, 1);
    }

    // ── 2026-10-24 扩维度:route 维度 / action 进 by_day 与 by_agent 键 /
    // 恢复率指标 / 时间窗 / 过滤 / 选择性清除 ──────────────────────────

    /// 构造一条记录(维度可变:agent / category / action / route_entry)。
    fn mk(
        id: &str,
        ts: &str,
        agent: &str,
        category: &str,
        action: &str,
        route: &str,
        token: Option<&str>,
    ) -> PrivacyRecord {
        PrivacyRecord {
            record_type: "tokenize".into(),
            id: id.into(),
            ts: ts.into(),
            agent: agent.into(),
            route_entry: route.into(),
            category: category.into(),
            action: action.into(),
            original: "user-2xBl68hk@example.com".into(),
            token: token.map(|s| s.into()),
            restore_count: 0,
            last_restore_ts: None,
            occurrences: 1,
            first_seen: None,
            last_seen: None,
            schema_version: None,
            request_id: None,
            app_version: None,
            rule_version: None,
            protocol: None,
            field_path: None,
            content_kind: None,
            confidence: None,
            decision_reason: None,
        }
    }

    #[test]
    fn stats_by_route_counts_route_entry_times_category() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-20T01:00:00Z",
                "claude-code",
                "email",
                "tokenized",
                "p_a:m1",
                None,
            ),
        )
        .unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r2",
                "2026-10-20T02:00:00Z",
                "claude-code",
                "email",
                "tokenized",
                "p_a:m1",
                None,
            ),
        )
        .unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r3",
                "2026-10-20T03:00:00Z",
                "kimi-code",
                "phone-cn",
                "warned",
                "p_b:m2",
                None,
            ),
        )
        .unwrap();
        let s = stats(dir.path());
        assert_eq!(s.by_route.len(), 2);
        assert_eq!(s.by_route[0].route_entry, "p_a:m1");
        assert_eq!(s.by_route[0].category, "email");
        assert_eq!(s.by_route[0].count, 2);
        assert_eq!(s.by_route[1].route_entry, "p_b:m2");
        assert_eq!(s.by_route[1].count, 1);
        assert_eq!(s.total, 3);
    }

    #[test]
    fn stats_by_day_and_by_agent_carry_action() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-20T01:00:00Z",
                "claude-code",
                "email",
                "tokenized",
                "p_a:m1",
                None,
            ),
        )
        .unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r2",
                "2026-10-20T02:00:00Z",
                "claude-code",
                "email",
                "warned",
                "p_a:m1",
                None,
            ),
        )
        .unwrap();
        let s = stats(dir.path());
        // 同 agent 同 category 同日,但 action 不同 → 两行。
        assert_eq!(s.by_day.len(), 2);
        assert_eq!(s.by_agent.len(), 2);
        let expected_date = bucket_date("2026-10-20T01:00:00Z");
        for row in &s.by_day {
            assert_eq!(row.date, expected_date);
            assert_eq!(row.category, "email");
            assert_eq!(row.count, 1);
        }
        let actions: Vec<&str> = s.by_agent.iter().map(|r| r.action.as_str()).collect();
        assert!(actions.contains(&"tokenized"));
        assert!(actions.contains(&"warned"));
    }

    #[test]
    fn by_day_bucket_uses_local_calendar_date() {
        let east = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
        let west = chrono::FixedOffset::west_opt(7 * 3600).unwrap();
        assert_eq!(bucket_date_in("2026-10-20T23:30:00Z", &east), "2026-10-21");
        assert_eq!(bucket_date_in("2026-10-20T01:30:00Z", &west), "2026-10-19");
    }

    #[test]
    fn invalid_calendar_bucket_is_unknown() {
        assert_eq!(bucket_date("garbage"), "unknown");
        assert_eq!(bucket_date("2026-02-31-legacy"), "unknown");
    }

    #[test]
    fn by_day_bucket_falls_back_to_raw_prefix_on_bad_ts() {
        // 解析失败的旧 / 手写记录不淘汰(is_expired 保守),分桶回退前 10 字符。
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-20-legacy",
                "claude-code",
                "email",
                "tokenized",
                "p_a:m1",
                None,
            ),
        )
        .unwrap();
        assert_eq!(stats(dir.path()).by_day[0].date, "2026-10-20");
    }

    #[test]
    fn restore_window_follows_selected_record_not_patch_day() {
        let dir = tempfile::tempdir().unwrap();
        let date = chrono::Utc::now().date_naive();
        let ts = format!("{date}T23:00:00Z");
        let next = date.succ_opt().unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "cross-day",
                &ts,
                "codex",
                "email",
                "tokenized",
                "p:m",
                Some("fixture-token"),
            ),
        )
        .unwrap();
        append_restore(dir.path(), "fixture-token", &format!("{next}T01:00:00Z"), 2).unwrap();
        let selected = super::stats_window(
            dir.path(),
            Some(&format!("{date}T00:00:00Z")),
            Some(&format!("{next}T00:00:00Z")),
        )
        .unwrap();
        assert_eq!(selected.restore_events, 2);
        assert_eq!(selected.restored_records, 1);
        let next_day =
            super::stats_window(dir.path(), Some(&format!("{next}T00:00:00Z")), None).unwrap();
        assert_eq!(next_day.restore_events, 0);
    }

    #[test]
    fn stats_reports_restore_rate_counters() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-20T01:00:00Z",
                "claude-code",
                "email",
                "tokenized",
                "p_a:m1",
                Some("t1"),
            ),
        )
        .unwrap();
        append_restore(dir.path(), "t1", "2026-10-20T01:00:01Z", 2).unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r2",
                "2026-10-20T02:00:00Z",
                "claude-code",
                "email",
                "tokenized",
                "p_a:m1",
                Some("t2"),
            ),
        )
        .unwrap();
        append_restore(dir.path(), "t2", "2026-10-20T02:00:01Z", 1).unwrap();
        // 无恢复的记录。
        append_tokenize(
            dir.path(),
            &mk(
                "r3",
                "2026-10-20T03:00:00Z",
                "claude-code",
                "email",
                "warned",
                "p_a:m1",
                None,
            ),
        )
        .unwrap();
        let s = stats(dir.path());
        assert_eq!(s.total, 3);
        assert_eq!(s.restored_records, 2); // restore_count > 0 的记录数
        assert_eq!(s.restore_events, 3); // restore_count 之和
    }

    #[test]
    fn stats_window_is_half_open_interval() {
        let dir = tempfile::tempdir().unwrap();
        for (id, ts) in [
            ("r1", "2026-10-20T00:00:00Z"),
            ("r2", "2026-10-21T00:00:00Z"),
            ("r3", "2026-10-22T00:00:00Z"),
        ] {
            append_tokenize(
                dir.path(),
                &mk(id, ts, "claude-code", "email", "tokenized", "p_a:m1", None),
            )
            .unwrap();
        }
        // [since, until):since 含、until 不含。
        let s = stats_window(
            dir.path(),
            Some("2026-10-21T00:00:00Z"),
            Some("2026-10-22T00:00:00Z"),
        );
        assert_eq!(s.total, 1);
        assert_eq!(s.by_day[0].date, bucket_date("2026-10-21T00:00:00Z"));
        // 无 until → 上界不设限。
        let s = stats_window(dir.path(), Some("2026-10-21T00:00:00Z"), None);
        assert_eq!(s.total, 2);
        // 无 since → 下界不设限。
        let s = stats_window(dir.path(), None, Some("2026-10-22T00:00:00Z"));
        assert_eq!(s.total, 2);
        // 全量 = stats。
        assert_eq!(stats(dir.path()).total, 3);
    }

    #[test]
    fn stats_window_ignores_invalid_boundary_without_error() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-20T00:00:00Z",
                "claude-code",
                "email",
                "tokenized",
                "p_a:m1",
                None,
            ),
        )
        .unwrap();
        // 非法边界 = 该侧不设限:不报错、不 panic,另一侧仍生效。
        let s = stats_window(dir.path(), Some("not-a-date"), None);
        assert_eq!(s.total, 1);
        let s = stats_window(dir.path(), None, Some("!!!"));
        assert_eq!(s.total, 1);
        // 一侧非法 + 另一侧合法:合法侧仍生效。
        let s = stats_window(dir.path(), Some("not-a-date"), Some("2026-10-19T00:00:00Z"));
        assert_eq!(s.total, 0);
    }

    #[test]
    fn filtered_records_excludes_removed_record_restore_count() {
        let dir = tempfile::tempdir().unwrap();
        // 两条不同 token 的记录 + 各自的 patch。
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-20T01:00:00Z",
                "agent-a",
                "email",
                "tokenized",
                "p_a:m1",
                Some("t1"),
            ),
        )
        .unwrap();
        append_restore(dir.path(), "t1", "2026-10-20T01:00:01Z", 5).unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r2",
                "2026-10-20T02:00:00Z",
                "agent-b",
                "email",
                "tokenized",
                "p_a:m1",
                Some("t2"),
            ),
        )
        .unwrap();
        append_restore(dir.path(), "t2", "2026-10-20T02:00:01Z", 7).unwrap();

        let f = PrivacyFilter {
            agent: Some("agent-a".into()),
            ..Default::default()
        };
        let recs = filtered_records(dir.path(), &f);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].id, "r1");
        // 被筛掉记录的恢复计数不泄漏:agent-b 的 7 次恢复不在 agent-a 的视图里。
        assert_eq!(recs[0].restore_count, 5);
        let s = stats_window(dir.path(), None, None);
        assert_eq!(s.restore_events, 12); // 全量口径仍是 5 + 7
    }

    #[test]
    fn filtered_records_merges_patch_inside_the_view() {
        let dir = tempfile::tempdir().unwrap();
        // 同 token 两条记录(内容寻址:同一 secret 两次命中),patch 挂最近一条。
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-20T01:00:00Z",
                "agent-a",
                "email",
                "tokenized",
                "p_a:m1",
                Some("shared"),
            ),
        )
        .unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r2",
                "2026-10-20T02:00:00Z",
                "agent-b",
                "email",
                "tokenized",
                "p_a:m1",
                Some("shared"),
            ),
        )
        .unwrap();
        append_restore(dir.path(), "shared", "2026-10-20T02:00:10Z", 3).unwrap();

        // 全量视图:patch 挂最近一条(r2)。
        let all = filtered_records(dir.path(), &PrivacyFilter::default());
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].restore_count, 0);
        assert_eq!(all[1].restore_count, 3);

        // 只看 agent-a:视图内重新合并 —— patch 挂到视图内幸存的同 token
        // 记录上(「过滤先于合并」顺序的刻意取舍,见
        // load_records_filtered_inner 的说明)。
        let f = PrivacyFilter {
            agent: Some("agent-a".into()),
            ..Default::default()
        };
        let recs = filtered_records(dir.path(), &f);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].restore_count, 3);
    }

    #[test]
    fn filtered_records_window_and_dimension_filters_compose() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-20T01:00:00Z",
                "agent-a",
                "email",
                "tokenized",
                "p_a:m1",
                None,
            ),
        )
        .unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r2",
                "2026-10-21T01:00:00Z",
                "agent-a",
                "email",
                "tokenized",
                "p_a:m1",
                None,
            ),
        )
        .unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r3",
                "2026-10-21T02:00:00Z",
                "agent-b",
                "phone-cn",
                "warned",
                "p_b:m2",
                None,
            ),
        )
        .unwrap();
        let f = PrivacyFilter {
            agent: Some("agent-a".into()),
            category: Some("email".into()),
            action: Some("tokenized".into()),
            route_entry: Some("p_a:m1".into()),
            since: Some("2026-10-21T00:00:00Z".into()),
            until: Some("2026-10-22T00:00:00Z".into()),
            ..Default::default()
        };
        let recs = filtered_records(dir.path(), &f);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].id, "r2");
    }

    #[test]
    fn clear_filtered_removes_only_matching_records() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-20T01:00:00Z",
                "agent-a",
                "email",
                "tokenized",
                "p_a:m1",
                Some("t1"),
            ),
        )
        .unwrap();
        append_restore(dir.path(), "t1", "2026-10-20T01:00:01Z", 2).unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r2",
                "2026-10-20T02:00:00Z",
                "agent-b",
                "email",
                "tokenized",
                "p_a:m1",
                Some("t2"),
            ),
        )
        .unwrap();
        append_restore(dir.path(), "t2", "2026-10-20T02:00:01Z", 4).unwrap();

        let f = PrivacyFilter {
            agent: Some("agent-a".into()),
            ..Default::default()
        };
        let temp = dir.path().join(format!("{EVENTS_FILE_NAME}.tmp"));
        let other_temp = dir.path().join(format!(
            "{}.tmp",
            super::super::request_log::REQUEST_EVENTS_FILE_NAME
        ));
        std::fs::write(&temp, b"stale privacy rewrite data").unwrap();
        std::fs::write(&other_temp, b"stale request rewrite data").unwrap();
        let n = clear_filtered(dir.path(), &f).unwrap();
        assert_eq!(n, 1);
        assert!(!temp.exists());
        assert_eq!(
            std::fs::read(other_temp).unwrap(),
            b"stale request rewrite data"
        );
        let recs = load_records(dir.path());
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].id, "r2");
        assert_eq!(recs[0].restore_count, 4); // 未命中的记录恢复计数不丢
                                              // 物理层:t1 的 patch 不得残留(t1 的记录已被清且无幸存同 token 记录)。
        let text = std::fs::read_to_string(events_file(dir.path())).unwrap();
        assert!(!text.contains("t1"));
        assert!(text.contains("t2"));
    }

    #[test]
    fn clear_filtered_keeps_patch_when_token_survives_on_other_record() {
        let dir = tempfile::tempdir().unwrap();
        // 同 token 两条记录:被清的是 r1,r2 幸存 —— patch 必须保留,
        // 否则幸存记录会丢掉恢复计数。
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-20T01:00:00Z",
                "agent-a",
                "email",
                "tokenized",
                "p_a:m1",
                Some("shared"),
            ),
        )
        .unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r2",
                "2026-10-20T02:00:00Z",
                "agent-b",
                "email",
                "tokenized",
                "p_a:m1",
                Some("shared"),
            ),
        )
        .unwrap();
        append_restore(dir.path(), "shared", "2026-10-20T02:00:10Z", 3).unwrap();

        let f = PrivacyFilter {
            agent: Some("agent-a".into()),
            ..Default::default()
        };
        assert_eq!(clear_filtered(dir.path(), &f).unwrap(), 1);
        let recs = load_records(dir.path());
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].id, "r2");
        assert_eq!(recs[0].restore_count, 3);
        let text = std::fs::read_to_string(events_file(dir.path())).unwrap();
        assert!(text.contains("shared"));
    }

    #[test]
    fn clear_filtered_by_window_keeps_out_of_window_records() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-20T01:00:00Z",
                "agent-a",
                "email",
                "tokenized",
                "p_a:m1",
                None,
            ),
        )
        .unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r2",
                "2026-10-22T01:00:00Z",
                "agent-a",
                "email",
                "tokenized",
                "p_a:m1",
                None,
            ),
        )
        .unwrap();
        let f = PrivacyFilter {
            since: Some("2026-10-21T00:00:00Z".into()),
            until: Some("2026-10-22T00:00:00Z".into()),
            ..Default::default()
        };
        // 窗口内没有记录(r2 恰好等于 until,不含)→ 不清任何东西。
        assert_eq!(clear_filtered(dir.path(), &f).unwrap(), 0);
        assert_eq!(load_records(dir.path()).len(), 2);

        let f = PrivacyFilter {
            since: Some("2026-10-21T00:00:00Z".into()),
            until: None,
            ..Default::default()
        };
        assert_eq!(clear_filtered(dir.path(), &f).unwrap(), 1);
        let recs = load_records(dir.path());
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].id, "r1");
    }

    #[test]
    fn clear_filtered_window_keeps_records_with_unparsable_ts() {
        // 删除路径与读路径口径相反:读路径把坏 ts 计入视图(保守展示),
        // 删除路径必须视为不命中 —— 否则任何带时间窗的选择性清空都会把
        // 唯一副本删掉。
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-21T01:00:00Z",
                "claude-code",
                "email",
                "tokenized",
                "p_a:m1",
                None,
            ),
        )
        .unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "bad",
                "2026-10-21-broken",
                "claude-code",
                "email",
                "tokenized",
                "p_a:m1",
                None,
            ),
        )
        .unwrap();
        let f = PrivacyFilter {
            since: Some("2026-10-21T00:00:00Z".into()),
            ..Default::default()
        };
        assert_eq!(clear_filtered(dir.path(), &f).unwrap(), 1);
        let recs = load_records(dir.path());
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].id, "bad");
    }

    #[test]
    fn count_clearable_matches_clear_filtered_for_mixed_timestamps() {
        // 计数与删除同源:带时间窗时坏 ts 可见(2 条)但只可删 1 条;
        // 无时间窗时维度命中,两条都可删。
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-21T01:00:00Z",
                "claude-code",
                "email",
                "tokenized",
                "p_a:m1",
                None,
            ),
        )
        .unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "bad",
                "2026-10-21-broken",
                "claude-code",
                "email",
                "tokenized",
                "p_a:m1",
                None,
            ),
        )
        .unwrap();
        let window = PrivacyFilter {
            since: Some("2026-10-21T00:00:00Z".into()),
            ..Default::default()
        };
        let visible = filtered_records(dir.path(), &window);
        assert_eq!(visible.len(), 2);
        assert_eq!(count_clearable(&visible, &window), 1);
        assert_eq!(clear_filtered(dir.path(), &window).unwrap(), 1);

        let by_agent = PrivacyFilter {
            agent: Some("claude-code".into()),
            ..Default::default()
        };
        let visible = filtered_records(dir.path(), &by_agent);
        assert_eq!(visible.len(), 1);
        assert_eq!(count_clearable(&visible, &by_agent), 1);

        // 非法时间边界:读取侧仍可见(该侧不设限),但删除侧会整体拒绝,
        // 可清除数必须报 0 而不是夸大。
        let invalid = PrivacyFilter {
            since: Some("not-a-date".into()),
            ..Default::default()
        };
        let visible = filtered_records(dir.path(), &invalid);
        assert_eq!(visible.len(), 1);
        assert_eq!(count_clearable(&visible, &invalid), 0);
    }

    #[test]
    fn clear_all_still_wipes_everything() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-20T01:00:00Z",
                "agent-a",
                "email",
                "tokenized",
                "p_a:m1",
                Some("t1"),
            ),
        )
        .unwrap();
        append_restore(dir.path(), "t1", "2026-10-20T01:00:01Z", 1).unwrap();
        assert_eq!(clear(dir.path()).unwrap(), 1);
        assert!(load_records(dir.path()).is_empty());
        let text = std::fs::read_to_string(events_file(dir.path())).unwrap();
        assert!(text.trim().is_empty());
    }

    #[test]
    fn privacy_filter_is_empty_detection() {
        let mut f = PrivacyFilter::default();
        assert!(f.is_empty());
        f.agent = Some("a".into());
        assert!(!f.is_empty());
        // 空白 / 空串时间边界不是过滤条件(parse_boundary 视同不设限):
        // 若算作非空,命令层会走「按筛选清空」分支却命中全部记录。
        let blank = PrivacyFilter {
            agent: None,
            since: Some("  ".into()),
            until: Some(String::new()),
            ..Default::default()
        };
        assert!(blank.is_empty());
        // 非空但非法 = 有筛选意图(删除侧据此 fail-closed,不得退化成
        // 全量清空 —— 2026-10-24 review 阻塞-2)。
        let invalid = PrivacyFilter {
            agent: None,
            since: Some("not-a-date".into()),
            ..Default::default()
        };
        assert!(!invalid.is_empty());
        assert_eq!(invalid.invalid_time_boundary(), Some("since"));
        assert_eq!(
            PrivacyFilter {
                until: Some("nope".into()),
                ..Default::default()
            }
            .invalid_time_boundary(),
            Some("until")
        );
        assert_eq!(PrivacyFilter::default().invalid_time_boundary(), None);
    }

    #[test]
    fn clear_filtered_rejects_invalid_time_boundary_without_deleting() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(dir.path(), &rec("r1", "2026-10-20T01:00:00Z", None)).unwrap();
        append_tokenize(dir.path(), &rec("r2", "2026-10-21T01:00:00Z", None)).unwrap();
        for filter in [
            PrivacyFilter {
                since: Some("not-a-date".into()),
                ..Default::default()
            },
            PrivacyFilter {
                agent: Some("a".into()),
                until: Some("2026-13-01T00:00:00Z".into()),
                ..Default::default()
            },
        ] {
            let err = clear_filtered(dir.path(), &filter).unwrap_err();
            assert!(matches!(
                err,
                PrivacyClearError::InvalidTimeBoundary("since" | "until")
            ));
            assert!(err.to_string().starts_with("privacy_invalid_time_boundary"));
            assert_eq!(
                load_records(dir.path()).len(),
                2,
                "非法边界不得删除任何记录"
            );
        }
    }

    #[test]
    fn clear_truncates_and_returns_count() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(dir.path(), &rec("r1", "2026-10-20T01:00:00Z", None)).unwrap();
        let n = clear(dir.path()).unwrap();
        assert_eq!(n, 1);
        assert!(load_records(dir.path()).is_empty());
    }

    /// 冷路径(目录尚不存在)的 clear 必须把目录建成 0o700,而不是
    /// write_atomic_0600 内部 create_dir_all 的默认 umask(2026-10-22 终审)。
    #[cfg(unix)]
    #[test]
    fn clear_creates_dir_with_0700_on_cold_path() {
        let dir = tempfile::tempdir().unwrap();
        let cold = dir.path().join("gateway");
        let n = clear(&cold).unwrap();
        assert_eq!(n, 0);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(cold.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        assert!(cold.join(EVENTS_FILE_NAME).exists());
    }

    /// 目录准备失败必须归为 `Write`,不能吞掉后继续写 —— 隐私 fail-closed:
    /// 目录权限未收敛时写成功等于「已清空」谎报(2026-10-25 PR #133 review)。
    ///
    /// 用常规文件冒充目录,制造**真实**的 `create_dir_all` 失败(tempdir 隔离,
    /// 不依赖 root / chmod / 机器状态,macOS 与 Windows 同款语义);metadata /
    /// 权限收紧分支与创建分支共用同一处映射,回到 `let _ =` 吞错本测试即失败。
    #[test]
    fn prepare_clear_dir_maps_preparation_failure_to_write() {
        let root = tempfile::tempdir().unwrap();
        let blocked = root.path().join("gateway");
        std::fs::write(&blocked, b"not a directory").unwrap();

        let err = prepare_clear_dir(&blocked).unwrap_err();
        assert!(
            matches!(err, PrivacyClearError::Write(_)),
            "目录准备失败必须归为 Write,got {err:?}"
        );
    }

    #[test]
    fn debug_redacts_original_and_token() {
        let r = rec(
            "r1",
            "2026-10-21T01:00:00Z",
            Some("kaytok_email-string_Ab3f"),
        );
        let dbg = format!("{r:?}");
        assert!(!dbg.contains("a@b.com"));
        assert!(!dbg.contains("kaytok_email-string_Ab3f"));
        assert!(dbg.contains("<redacted>"));

        let p = RestorePatch {
            record_type: "restore".into(),
            token: "kaytok_email-string_Ab3f".into(),
            ts: "2026-10-21T01:00:05Z".into(),
            count: 2,
            request_id: None,
        };
        let dbg = format!("{p:?}");
        assert!(!dbg.contains("kaytok_email-string_Ab3f"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn next_record_id_is_unique_and_shaped() {
        let a = next_record_id();
        let b = next_record_id();
        assert_ne!(a, b);
        assert!(a.starts_with("pr_"));
    }

    #[test]
    fn now_ts_is_millis_precision_rfc3339() {
        let ts = &now_ts();
        // 形如 2026-10-21T01:00:00.123Z
        assert!(ts.ends_with('Z'));
        assert!(ts.len() == 24, "unexpected ts shape: {ts}");
        chrono::DateTime::parse_from_rfc3339(ts).unwrap();
    }
}

/// 2026-10-24 隐私统计 v2:搜索 / 置信度过滤、内容聚合、请求内去重、
/// 淘汰优先删重复。独立 mod 避免与既有夹具互相影响。
#[cfg(test)]
mod v2_tests {
    use super::*;

    fn load_records(dir: &Path) -> Vec<PrivacyRecord> {
        super::load_records(dir).unwrap()
    }

    fn filtered_records(dir: &Path, filter: &PrivacyFilter) -> Vec<PrivacyRecord> {
        super::filtered_records(dir, filter).unwrap()
    }

    fn stats(dir: &Path) -> PrivacyStats {
        super::stats(dir).unwrap()
    }

    fn mk(
        id: &str,
        ts: &str,
        agent: &str,
        route: &str,
        category: &str,
        action: &str,
        original: &str,
    ) -> PrivacyRecord {
        PrivacyRecord {
            record_type: "tokenize".into(),
            id: id.into(),
            ts: ts.into(),
            agent: agent.into(),
            route_entry: route.into(),
            category: category.into(),
            action: action.into(),
            original: original.into(),
            token: None,
            restore_count: 0,
            last_restore_ts: None,
            occurrences: 1,
            first_seen: None,
            last_seen: None,
            schema_version: None,
            request_id: None,
            app_version: None,
            rule_version: None,
            protocol: None,
            field_path: None,
            content_kind: None,
            confidence: None,
            decision_reason: None,
        }
    }

    #[test]
    fn query_matches_original_case_insensitive_and_counts_as_filter() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-20T01:00:00Z",
                "a",
                "p_a:m1",
                "email",
                "tokenized",
                "user-vLx9qIau@example.com",
            ),
        )
        .unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r2",
                "2026-10-20T02:00:00Z",
                "a",
                "p_a:m1",
                "email",
                "tokenized",
                "user-htkHAYvV@example.com",
            ),
        )
        .unwrap();
        let f = PrivacyFilter {
            query: Some("VLX9QIAU".into()),
            ..Default::default()
        };
        // 只带 query 也算「有过滤」:选择性清除不得退化为全量清空。
        assert!(!f.is_empty());
        let recs = filtered_records(dir.path(), &f);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].id, "r1");
        // 空白 query = 无过滤。
        let blank = PrivacyFilter {
            query: Some("   ".into()),
            ..Default::default()
        };
        assert!(blank.is_empty());
        assert_eq!(filtered_records(dir.path(), &blank).len(), 2);
        // 未命中 = 空集。
        let miss = PrivacyFilter {
            query: Some("no-such-content".into()),
            ..Default::default()
        };
        assert_eq!(filtered_records(dir.path(), &miss).len(), 0);
    }

    #[test]
    fn query_also_matches_the_replacement_token() {
        let dir = tempfile::tempdir().unwrap();
        let mut record = mk(
            "r1",
            "2026-10-20T01:00:00Z",
            "a",
            "p_a:m1",
            "email",
            "tokenized",
            "original-content",
        );
        record.token = Some("kaytok_email_NEEDLE".into());
        append_tokenize(dir.path(), &record).unwrap();
        let filter = PrivacyFilter {
            query: Some("needle".into()),
            ..Default::default()
        };
        let recs = filtered_records(dir.path(), &filter);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].id, "r1");
    }

    #[test]
    fn privacy_filter_debug_redacts_the_search_query() {
        let filter = PrivacyFilter {
            query: Some("needle-secret".into()),
            ..Default::default()
        };
        let debug = format!("{filter:?}");
        assert!(!debug.contains("needle-secret"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn confidence_filter_splits_heuristic_entropy_from_named_rules() {
        let dir = tempfile::tempdir().unwrap();
        for (id, cat) in [("r1", "entropy-string"), ("r2", "email")] {
            append_tokenize(
                dir.path(),
                &mk(
                    id,
                    "2026-10-20T01:00:00Z",
                    "a",
                    "p_a:m1",
                    cat,
                    "tokenized",
                    "x",
                ),
            )
            .unwrap();
        }
        let named = PrivacyFilter {
            confidence: Some("named".into()),
            ..Default::default()
        };
        let recs = filtered_records(dir.path(), &named);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].category, "email");
        let heuristic = PrivacyFilter {
            confidence: Some("heuristic".into()),
            ..Default::default()
        };
        let recs = filtered_records(dir.path(), &heuristic);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].category, "entropy-string");
        assert!(!heuristic.is_empty());
    }

    #[test]
    fn unknown_confidence_matches_nothing_and_stays_a_clear_filter() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(
            dir.path(),
            &mk(
                "r1",
                "2026-10-20T01:00:00Z",
                "a",
                "p_a:m1",
                "email",
                "tokenized",
                "x",
            ),
        )
        .unwrap();
        let filter = PrivacyFilter {
            confidence: Some("typo".into()),
            ..Default::default()
        };
        assert!(!filter.is_empty());
        assert!(filtered_records(dir.path(), &filter).is_empty());
    }

    #[test]
    fn aggregate_by_content_merges_replay_and_keeps_dimensions() {
        let grouped = aggregate_by_content(vec![
            mk(
                "a1",
                "2026-10-20T01:00:00Z",
                "kimi",
                "p_a:m1",
                "entropy-string",
                "warned",
                "call_abc",
            ),
            mk(
                "a2",
                "2026-10-21T01:00:00Z",
                "kimi",
                "p_a:m1",
                "entropy-string",
                "warned",
                "call_abc",
            ),
            // 同内容、不同模型:必须独立成行,否则按模型筛选计数失真。
            mk(
                "b1",
                "2026-10-22T01:00:00Z",
                "kimi",
                "p_a:m2",
                "entropy-string",
                "warned",
                "call_abc",
            ),
        ]);
        assert_eq!(grouped.len(), 2);
        let g = grouped.iter().find(|r| r.route_entry == "p_a:m1").unwrap();
        assert_eq!(g.id, "a2"); // 代表 = 最新一条
        assert_eq!(g.occurrences, 2);
        assert_eq!(g.first_seen.as_deref(), Some("2026-10-20T01:00:00Z"));
        assert_eq!(g.last_seen.as_deref(), Some("2026-10-21T01:00:00Z"));
    }

    #[test]
    fn aggregate_uses_timestamp_order_not_file_order() {
        let grouped = aggregate_by_content(vec![
            mk(
                "newer",
                "2026-10-21T01:00:00Z",
                "a",
                "p_a:m1",
                "email",
                "tokenized",
                "same",
            ),
            mk(
                "older",
                "2026-10-20T01:00:00Z",
                "a",
                "p_a:m1",
                "email",
                "tokenized",
                "same",
            ),
        ]);
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].id, "newer");
        assert_eq!(grouped[0].ts, "2026-10-21T01:00:00Z");
        assert_eq!(
            grouped[0].first_seen.as_deref(),
            Some("2026-10-20T01:00:00Z")
        );
        assert_eq!(
            grouped[0].last_seen.as_deref(),
            Some("2026-10-21T01:00:00Z")
        );
    }

    #[test]
    fn aggregate_sums_occurrences_and_restore_counts() {
        let mut r1 = mk(
            "r1",
            "2026-10-20T01:00:00Z",
            "a",
            "p_a:m1",
            "email",
            "tokenized",
            "x",
        );
        r1.occurrences = 3;
        r1.restore_count = 1;
        r1.token = Some("t".into());
        r1.last_restore_ts = Some("2026-10-20T02:00:00Z".into());
        let mut r2 = mk(
            "r2",
            "2026-10-21T01:00:00Z",
            "a",
            "p_a:m1",
            "email",
            "tokenized",
            "x",
        );
        r2.occurrences = 2;
        r2.restore_count = 2;
        r2.token = Some("t".into());
        r2.last_restore_ts = Some("2026-10-21T02:00:00Z".into());
        let grouped = aggregate_by_content(vec![r1, r2]);
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].occurrences, 5);
        assert_eq!(grouped[0].restore_count, 3);
        assert_eq!(
            grouped[0].last_restore_ts.as_deref(),
            Some("2026-10-21T02:00:00Z")
        );
    }

    #[test]
    fn coalesce_same_request_counts_duplicate_hits_once() {
        let out = coalesce_same_request(vec![
            mk(
                "r1",
                "2026-10-20T01:00:00Z",
                "a",
                "p_a:m1",
                "entropy-string",
                "warned",
                "call_a",
            ),
            mk(
                "r2",
                "2026-10-20T01:00:00Z",
                "a",
                "p_a:m1",
                "entropy-string",
                "warned",
                "call_a",
            ),
            mk(
                "r3",
                "2026-10-20T01:00:00Z",
                "a",
                "p_a:m1",
                "entropy-string",
                "warned",
                "call_b",
            ),
        ]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].id, "r1");
        assert_eq!(out[0].occurrences, 2);
        assert_eq!(out[1].occurrences, 1);
    }

    #[test]
    fn stats_exposes_action_uniques_and_route_action() {
        let dir = tempfile::tempdir().unwrap();
        for (id, original) in [("w1", "call_a"), ("w2", "call_a")] {
            append_tokenize(
                dir.path(),
                &mk(
                    id,
                    "2026-10-20T01:00:00Z",
                    "a",
                    "p_a:m1",
                    "entropy-string",
                    "warned",
                    original,
                ),
            )
            .unwrap();
        }
        append_tokenize(
            dir.path(),
            &mk(
                "t1",
                "2026-10-20T01:00:00Z",
                "a",
                "p_a:m1",
                "email",
                "tokenized",
                "user-Lrkp1Va3@example.com",
            ),
        )
        .unwrap();
        let s = stats(dir.path());
        let warned = s.by_action.iter().find(|a| a.action == "warned").unwrap();
        assert_eq!(warned.count, 2);
        assert_eq!(warned.unique, 1); // 同内容重放只算一个不同内容
        let tokenized = s
            .by_action
            .iter()
            .find(|a| a.action == "tokenized")
            .unwrap();
        assert_eq!(tokenized.count, 1);
        assert_eq!(tokenized.unique, 1);
        assert!(s.by_route.iter().all(|r| !r.action.is_empty()));
    }

    #[test]
    fn eviction_prefers_duplicates_over_unique_history() {
        let dir = tempfile::tempdir().unwrap();
        let limits = PrivacyLogLimits {
            max_warned_records: 3,
            ..PrivacyLogLimits::per_record()
        };
        let ts = now_ts();
        let record = |id, original, token: Option<&str>| {
            let mut r = mk(id, &ts, "a", "p_a:m1", "entropy-string", "warned", original);
            r.token = token.map(str::to_owned);
            r
        };
        // r0 与重复记录同池。触发淘汰时应先移除 r1，保留更早的唯一记录。
        append_batch_with_limits(
            dir.path(),
            &[
                record("r0", "unique_old", None),
                record("r1", "call_hot", Some("hot-old")),
                record("hot2", "call_hot", Some("hot-new")),
            ],
            limits,
        )
        .unwrap();
        append_restore(dir.path(), "hot-old", &ts, 1).unwrap();
        append_batch_with_limits(
            dir.path(),
            &[record("trigger", "unique_trigger", None)],
            limits,
        )
        .unwrap();
        let recs = load_records(dir.path());
        assert!(recs.iter().any(|r| r.id == "r0"), "唯一内容不得被重放挤掉");
        assert!(
            !recs.iter().any(|r| r.id == "r1"),
            "有更新副本的旧记录先淘汰"
        );
        assert!(recs.iter().any(|r| r.id == "hot2"));
        // r1 的 patch 随其唯一 token 消失,不得留孤儿。
        let text = std::fs::read_to_string(events_file(dir.path())).unwrap();
        assert!(!text.contains("\"record_type\":\"restore\""));
    }

    /// 2026-10-24 review 阻塞-3:满 5000 条**唯一**记录时重放一个已存在
    /// 身份,淘汰器必须把 incoming 算作该身份的最新副本 —— 先淘汰盘上旧
    /// 副本,而不是 FIFO 删掉最旧的唯一记录(否则唯一历史被重放挤掉)。
    #[test]
    fn eviction_counts_incoming_replay_as_the_newer_copy() {
        let dir = tempfile::tempdir().unwrap();
        let mk = |id: &str, original: &str| PrivacyRecord {
            record_type: "tokenize".into(),
            id: id.into(),
            ts: "2026-10-20T01:00:00Z".into(),
            agent: "a".into(),
            route_entry: "p_a:m1".into(),
            category: "email".into(),
            action: "tokenized".into(),
            original: original.into(),
            token: None,
            restore_count: 0,
            last_restore_ts: None,
            occurrences: 1,
            first_seen: None,
            last_seen: None,
            schema_version: None,
            request_id: None,
            app_version: None,
            rule_version: None,
            protocol: None,
            field_path: None,
            content_kind: None,
            confidence: None,
            decision_reason: None,
        };
        for i in 0..PRIVACY_MAX_RECORDS {
            let id = format!("r{i}");
            append_tokenize(dir.path(), &mk(&id, &format!("original-{id}"))).unwrap();
        }
        // 重放 r1 的身份(同 agent / route / category / action / original)。
        append_tokenize(dir.path(), &mk("r1-replay", "original-r1")).unwrap();

        let recs = load_records(dir.path());
        assert_eq!(recs.len(), PRIVACY_MAX_RECORDS);
        assert!(
            recs.iter().any(|r| r.id == "r0"),
            "最旧的唯一记录不得被重放挤掉"
        );
        assert!(
            !recs.iter().any(|r| r.id == "r1"),
            "被重放的盘上旧副本才应先淘汰"
        );
        assert_eq!(
            recs.iter().filter(|r| r.original == "original-r1").count(),
            1,
            "同一身份只留最新一条"
        );
        assert!(recs.iter().any(|r| r.id == "r1-replay"));
    }

    /// 2026-10-24 review 第二轮阻塞-2:同 token 重放时,incoming 的 token 也
    /// 算幸存 —— 被淘汰旧副本的 restore patch 不得当孤儿删除,新副本必须
    /// 继承恢复计数与时间。
    #[test]
    fn eviction_keeps_restore_patch_for_incoming_replay_same_token() {
        let dir = tempfile::tempdir().unwrap();
        let mk = |id: &str, original: &str, token: Option<&str>| PrivacyRecord {
            record_type: "tokenize".into(),
            id: id.into(),
            ts: "2026-10-20T01:00:00Z".into(),
            agent: "a".into(),
            route_entry: "p_a:m1".into(),
            category: "email".into(),
            action: "tokenized".into(),
            original: original.into(),
            token: token.map(str::to_string),
            restore_count: 0,
            last_restore_ts: None,
            occurrences: 1,
            first_seen: None,
            last_seen: None,
            schema_version: None,
            request_id: None,
            app_version: None,
            rule_version: None,
            protocol: None,
            field_path: None,
            content_kind: None,
            confidence: None,
            decision_reason: None,
        };
        // r1 携带 token "shared" 与一条 restore patch(3 次)。
        append_tokenize(dir.path(), &mk("r1", "original-r1", Some("shared"))).unwrap();
        append_restore(dir.path(), "shared", "2026-10-20T01:00:05Z", 3).unwrap();
        // 补满到上限(r2..=r5000,共 4999 条 → 合计 5000)。
        for i in 2..=PRIVACY_MAX_RECORDS {
            let id = format!("r{i}");
            append_tokenize(dir.path(), &mk(&id, &format!("original-{id}"), None)).unwrap();
        }
        // 满员重放同身份 + 同 token。
        append_tokenize(dir.path(), &mk("r1-replay", "original-r1", Some("shared"))).unwrap();

        let recs = load_records(dir.path());
        assert_eq!(recs.len(), PRIVACY_MAX_RECORDS);
        assert!(!recs.iter().any(|r| r.id == "r1"), "旧副本先淘汰");
        let replay = recs
            .iter()
            .find(|r| r.id == "r1-replay")
            .expect("重放副本应在");
        assert_eq!(replay.restore_count, 3, "恢复计数不得被清空");
        assert_eq!(
            replay.last_restore_ts.as_deref(),
            Some("2026-10-20T01:00:05Z")
        );
        // patch 行仍在文件里(未被当孤儿删除)。
        let text = std::fs::read_to_string(events_file(dir.path())).unwrap();
        assert!(text.contains("\"record_type\":\"restore\""));
    }

    #[test]
    fn eviction_does_not_treat_an_expired_newest_copy_as_a_survivor() {
        let dir = tempfile::tempdir().unwrap();
        let limits = PrivacyLogLimits {
            max_records: 4,
            tokenized_evict_batch: 2,
            ..PrivacyLogLimits::per_record()
        };
        let ts = now_ts();
        let record = |id, ts, original| mk(id, ts, "a", "p_a:m1", "email", "tokenized", original);
        // 淘汰须腾两项。过期副本占一个，另一个应由有较新有效副本的记录腾出。
        append_batch_with_limits(
            dir.path(),
            &[
                record("valid-old", &ts, "survives"),
                record("expired-new", "2000-01-01T00:00:00Z", "survives"),
                record("other-old", &ts, "other"),
                record("other-new", &ts, "other"),
            ],
            limits,
        )
        .unwrap();
        append_batch_with_limits(
            dir.path(),
            &[record("trigger", &ts, "unique_trigger")],
            limits,
        )
        .unwrap();

        let recs = load_records(dir.path());
        assert!(recs.iter().any(|r| r.id == "valid-old"));
        assert!(!recs.iter().any(|r| r.id == "expired-new"));
        assert!(!recs.iter().any(|r| r.id == "other-old"));
        assert!(recs.iter().any(|r| r.id == "trigger"));
    }
}

/// 2026-10-26 Task 5(spec §10.1/§10.2):明细 schema v2 可选字段、置信度
/// 词表、新过滤维度(进匹配与内容聚合身份)、warned / tokenized 独立配额。
#[cfg(test)]
mod v3_tests {
    use super::*;

    fn load_records(dir: &Path) -> Vec<PrivacyRecord> {
        super::load_records(dir).unwrap()
    }

    fn filtered_records(dir: &Path, filter: &PrivacyFilter) -> Vec<PrivacyRecord> {
        super::filtered_records(dir, filter).unwrap()
    }

    /// v2 记录夹具(全部新字段带值;维度可按测试覆写)。
    fn mk2(id: &str, ts: impl AsRef<str>, action: &str, original: &str) -> PrivacyRecord {
        PrivacyRecord {
            record_type: "tokenize".into(),
            id: id.into(),
            ts: ts.as_ref().into(),
            agent: "a".into(),
            route_entry: "p_a:m1".into(),
            category: "email".into(),
            action: action.into(),
            original: original.into(),
            token: None,
            restore_count: 0,
            last_restore_ts: None,
            occurrences: 1,
            first_seen: None,
            last_seen: None,
            schema_version: Some(PRIVACY_RECORD_SCHEMA_VERSION),
            request_id: Some("req-1".into()),
            app_version: Some("3.2.1".into()),
            rule_version: Some(crate::gateway::request_log::RULE_VERSION.into()),
            protocol: Some("openai-chat".into()),
            field_path: Some("messages[0].content".into()),
            content_kind: Some("prose".into()),
            confidence: Some("pattern_pii".into()),
            decision_reason: Some("prose_pattern_pii_tokenized".into()),
        }
    }

    #[test]
    fn legacy_lines_deserialize_v2_fields_as_none() {
        // 旧 JSONL 行(无 v2 字段)必须原样可读:新字段一律 None,不因升级
        // 被清空或改写(spec §11「已有记录不因升级被清空」)。
        let dir = tempfile::tempdir().unwrap();
        let ts = &now_ts();
        let legacy_rec = format!(
            r#"{{"record_type":"tokenize","id":"legacy1","ts":"{ts}","agent":"kimi-code","route_entry":"p_a:m1","category":"id-cn","action":"tokenized","original":"626932201109058735","token":"kaytok_x","restore_count":0}}"#
        );
        let legacy_patch =
            format!(r#"{{"record_type":"restore","token":"kaytok_x","ts":"{ts}","count":2}}"#);
        std::fs::write(
            events_file(dir.path()),
            format!("{legacy_rec}\n{legacy_patch}\n"),
        )
        .unwrap();
        let recs = load_records(dir.path());
        assert_eq!(recs.len(), 1);
        let r = &recs[0];
        assert_eq!(r.restore_count, 2, "旧 patch 仍按 token 合并");
        for (name, v) in [
            ("request_id", &r.request_id),
            ("app_version", &r.app_version),
            ("rule_version", &r.rule_version),
            ("protocol", &r.protocol),
            ("field_path", &r.field_path),
            ("content_kind", &r.content_kind),
            ("confidence", &r.confidence),
            ("decision_reason", &r.decision_reason),
        ] {
            assert!(v.is_none(), "旧行 {name} 必须反序列化为 None");
        }
        assert!(r.schema_version.is_none(), "旧行无 schema_version");
        // 旧 patch 行:request_id 缺省 None。
        let p: RestorePatch = serde_json::from_str(&legacy_patch).unwrap();
        assert!(p.request_id.is_none());
    }

    #[test]
    fn v2_fields_roundtrip_and_absent_when_none() {
        let dir = tempfile::tempdir().unwrap();
        append_tokenize(dir.path(), &mk2("v2", now_ts(), "tokenized", "x")).unwrap();
        let text = std::fs::read_to_string(events_file(dir.path())).unwrap();
        let v: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(v["schema_version"], PRIVACY_RECORD_SCHEMA_VERSION);
        assert_eq!(v["rule_version"], "gateway-privacy-actions-v3");
        assert_eq!(v["content_kind"], "prose");
        assert_eq!(v["confidence"], "pattern_pii");
        assert_eq!(v["decision_reason"], "prose_pattern_pii_tokenized");
        let recs = load_records(dir.path());
        assert_eq!(recs[0].content_kind.as_deref(), Some("prose"));
        assert_eq!(recs[0].request_id.as_deref(), Some("req-1"));

        // 全 None 的记录:序列化**不产生**新键(旧形状逐字节不变)。
        let mut legacy_shaped = mk2("v1shape", now_ts(), "tokenized", "y");
        legacy_shaped.schema_version = None;
        legacy_shaped.request_id = None;
        legacy_shaped.app_version = None;
        legacy_shaped.rule_version = None;
        legacy_shaped.protocol = None;
        legacy_shaped.field_path = None;
        legacy_shaped.content_kind = None;
        legacy_shaped.confidence = None;
        legacy_shaped.decision_reason = None;
        let text = serde_json::to_string(&legacy_shaped).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let obj = v.as_object().unwrap();
        for key in [
            "schema_version",
            "request_id",
            "app_version",
            "rule_version",
            "protocol",
            "field_path",
            "content_kind",
            "confidence",
            "decision_reason",
        ] {
            assert!(!obj.contains_key(key), "None 字段不得落盘: {key}");
        }
    }

    #[test]
    fn restore_patch_optional_request_id_roundtrip() {
        // 新 patch 带 request_id;append_restore(未接 request_id 的旧调用)
        // 落盘仍无该键。
        let dir = tempfile::tempdir().unwrap();
        append_restore(dir.path(), "tok", &now_ts(), 1).unwrap();
        let text = std::fs::read_to_string(events_file(dir.path())).unwrap();
        let v: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
        assert!(!v.as_object().unwrap().contains_key("request_id"));
        let p = RestorePatch {
            record_type: "restore".into(),
            token: "tok".into(),
            ts: now_ts(),
            count: 1,
            request_id: Some("req-9".into()),
        };
        let text = serde_json::to_string(&p).unwrap();
        let back: RestorePatch = serde_json::from_str(&text).unwrap();
        assert_eq!(back.request_id.as_deref(), Some("req-9"));
    }

    #[test]
    fn confidence_filter_vocabulary() {
        let dir = tempfile::tempdir().unwrap();
        let ts = &now_ts();
        let cases = [
            ("r1", "anthropic-key", Some("named_secret")),
            ("r2", "id-cn", Some("validated_pii")),
            ("r3", "email", Some("pattern_pii")),
            ("r4", "entropy-string", Some("heuristic")),
            // 旧记录:无 confidence 字段,按 category 只能分出 heuristic / 非。
            ("r5", "email", None),
            ("r6", "entropy-string", None),
        ];
        for (id, cat, conf) in cases {
            let mut r = mk2(id, ts, "tokenized", &format!("orig-{id}"));
            r.category = cat.into();
            r.confidence = conf.map(str::to_string);
            append_tokenize(dir.path(), &r).unwrap();
        }
        let ids = |conf: &str| -> Vec<String> {
            let f = PrivacyFilter {
                confidence: Some(conf.into()),
                ..Default::default()
            };
            let mut v: Vec<String> = filtered_records(dir.path(), &f)
                .into_iter()
                .map(|r| r.id)
                .collect();
            v.sort();
            v
        };
        assert_eq!(ids("named_secret"), ["r1"]);
        assert_eq!(ids("validated_pii"), ["r2"]);
        assert_eq!(ids("pattern_pii"), ["r3"]);
        assert_eq!(
            ids("heuristic"),
            ["r4", "r6"],
            "旧 entropy 行仍归 heuristic"
        );
        assert_eq!(
            ids("named"),
            ["r1", "r2", "r3", "r5"],
            "旧 named = 全部非 entropy(含 v2 细分)"
        );
        assert!(
            ids("typo").is_empty(),
            "未知置信度 fail-closed 不匹配任何行"
        );
    }

    #[test]
    fn new_filter_dimensions_exact_match_and_count_as_nonempty() {
        let dir = tempfile::tempdir().unwrap();
        let ts = &now_ts();
        append_tokenize(dir.path(), &mk2("v2", ts, "tokenized", "x")).unwrap();
        // 旧记录(新字段全 None):任何新维度过滤都不得命中它。
        let mut legacy = mk2("legacy", ts, "tokenized", "y");
        legacy.content_kind = None;
        legacy.decision_reason = None;
        legacy.app_version = None;
        legacy.protocol = None;
        append_tokenize(dir.path(), &legacy).unwrap();

        // 四维筛选的取值组合(每维一个 Some,其余 None)。
        type DimCase = (
            Option<&'static str>,
            Option<&'static str>,
            Option<&'static str>,
            Option<&'static str>,
        );
        let cases: [DimCase; 4] = [
            (Some("prose"), None, None, None),
            (None, Some("prose_pattern_pii_tokenized"), None, None),
            (None, None, Some("3.2.1"), None),
            (None, None, None, Some("openai-chat")),
        ];
        for (ck, dr, av, proto) in cases {
            let f = PrivacyFilter {
                content_kind: ck.map(str::to_string),
                decision_reason: dr.map(str::to_string),
                app_version: av.map(str::to_string),
                protocol: proto.map(str::to_string),
                ..Default::default()
            };
            assert!(!f.is_empty(), "新维度必须计入 is_empty");
            let got = filtered_records(dir.path(), &f);
            assert_eq!(got.len(), 1, "{f:?}");
            assert_eq!(got[0].id, "v2");
        }
        // 失配维度:一行都不中。
        let f = PrivacyFilter {
            content_kind: Some("tool_result".into()),
            ..Default::default()
        };
        assert!(filtered_records(dir.path(), &f).is_empty());
    }

    #[test]
    fn identity_includes_new_dimensions_no_cross_context_merge() {
        // 同一段原文在不同 content_kind / decision_reason / app_version /
        // protocol 下是独立的行,聚合与请求内去重都不得压成一条(spec §10.1
        // 「不能把不同 content_kind 或不同决策原因的命中压成不可区分的一条」)。
        let ts = &now_ts();
        let base = mk2("a1", ts, "warned", "same-original");
        let mut other_kind = mk2("a2", ts, "warned", "same-original");
        other_kind.content_kind = Some("tool_result".into());
        let mut other_reason = mk2("a3", ts, "warned", "same-original");
        other_reason.decision_reason = Some("tool_payload_pattern_pii_observed".into());
        let mut other_version = mk2("a4", ts, "warned", "same-original");
        other_version.app_version = Some("3.2.0".into());
        let mut other_protocol = mk2("a5", ts, "warned", "same-original");
        other_protocol.protocol = Some("anthropic".into());

        let grouped = aggregate_by_content(vec![
            base.clone(),
            other_kind.clone(),
            other_reason.clone(),
            other_version.clone(),
            other_protocol.clone(),
        ]);
        assert_eq!(grouped.len(), 5, "不同语境不得合并: {grouped:?}");

        // 同身份(新维度也全同)仍合并。
        let grouped = aggregate_by_content(vec![base.clone(), base.clone()]);
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].occurrences, 2);

        // 请求内去重同口径:不同 content_kind 不合并,同身份合并。
        let out = coalesce_same_request(vec![base.clone(), other_kind, base]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].occurrences, 2);
        assert_eq!(out[1].occurrences, 1);
    }

    #[test]
    fn unicode_query_and_clear_agree_for_large_history() {
        let dir = tempfile::tempdir().unwrap();
        let ts = now_ts();
        let records: Vec<_> = (0..2000)
            .map(|i| {
                let content = if i % 4 == 0 { "İSTANBUL" } else { "OTHER" };
                mk2(&format!("r{i}"), &ts, "tokenized", content)
            })
            .collect();
        append_batch(dir.path(), &records).unwrap();
        let filter = PrivacyFilter {
            query: Some("  i\u{307}stanbul  ".into()),
            ..Default::default()
        };
        let matches = super::filtered_records(dir.path(), &filter).unwrap();
        assert_eq!(matches.len(), 500);
        assert_eq!(count_clearable(&matches, &filter), 500);
        assert_eq!(clear_filtered(dir.path(), &filter).unwrap(), 500);
        assert_eq!(load_records(dir.path()).len(), 1500);
        assert!(super::filtered_records(dir.path(), &filter)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn confidence_is_preserved_across_grouping_and_eviction() {
        let ts = &now_ts();
        let mut first = mk2("first", ts, "warned", "shared");
        first.confidence = Some("pattern_pii".into());
        let mut second = mk2("second", ts, "warned", "shared");
        second.confidence = Some("heuristic".into());
        let duplicate = first.clone();

        let grouped = aggregate_by_content(vec![first.clone(), second.clone(), duplicate.clone()]);
        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped[0].occurrences, 2);
        assert_eq!(grouped[1].confidence.as_deref(), Some("heuristic"));
        let coalesced = coalesce_same_request(vec![first.clone(), second.clone(), duplicate]);
        assert_eq!(coalesced.len(), 2);
        assert_eq!(coalesced[0].occurrences, 2);
        assert_eq!(coalesced[1].confidence.as_deref(), Some("heuristic"));

        // 实际重放优先出列，不把不同置信度的记录误认为重复。
        let oldest = mk2("oldest", ts, "warned", "other");
        let replay = oldest.clone();
        let incoming = mk2("incoming", ts, "warned", "new");
        let rows = [(0, &first), (1, &second), (2, &oldest), (3, &replay)];
        let limits = PrivacyLogLimits {
            max_records: 10,
            max_warned_records: 4,
            tokenized_evict_batch: 1,
            warned_evict_batch: 1,
        };
        assert_eq!(
            count_evictions(&rows, std::iter::once(&incoming), limits),
            HashSet::from([2])
        );
    }

    #[test]
    fn warned_pool_eviction_does_not_touch_tokenized_history() {
        // 独立配额(spec §10.2):>500 条 warned 不挤掉 5000 条 tokenized 存量;
        // warned 池自己收敛到 500(最旧的先出)。
        let dir = tempfile::tempdir().unwrap();
        let ts = &now_ts();
        for i in 0..PRIVACY_MAX_RECORDS {
            append_tokenize(
                dir.path(),
                &mk2(&format!("t{i}"), ts, "tokenized", &format!("tok-{i}")),
            )
            .unwrap();
        }
        for i in 0..(PRIVACY_MAX_WARNED_RECORDS + 100) {
            let mut r = mk2(&format!("w{i}"), ts, "warned", &format!("warn-{i}"));
            r.category = "entropy-string".into();
            r.confidence = Some("heuristic".into());
            r.content_kind = Some("code_or_tool_payload".into());
            append_tokenize(dir.path(), &r).unwrap();
        }
        let recs = load_records(dir.path());
        let tokenized = recs.iter().filter(|r| r.action == "tokenized").count();
        let warned = recs.iter().filter(|r| r.action == "warned").count();
        assert_eq!(
            tokenized, PRIVACY_MAX_RECORDS,
            "warned 淘汰不得挤掉 tokenized 存量"
        );
        assert_eq!(
            warned, PRIVACY_MAX_WARNED_RECORDS,
            "warned 池独立收敛到自己的上限"
        );
        assert!(recs.iter().any(|r| r.id == "t0"), "最旧 tokenized 仍在");
        assert!(recs.iter().any(|r| r.id == "w100"));
        assert!(!recs.iter().any(|r| r.id == "w99"), "最旧 warned 先淘汰");
    }
}
