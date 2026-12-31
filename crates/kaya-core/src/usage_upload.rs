//! 云端 Token 用量上传:本地聚合与归一化(Task 1)。
//!
//! 契约真源:`docs/api/usage-stats.md` v1.2(§2.4 归一化 / §3.2 上传契约
//! / §9.1-§9.2 验收夹具)。本模块是**纯核心层**:只读既有
//! `~/.kaya/usage/events-YYYY-MM-DD.jsonl`,产出本地聚合桶与分批 DTO;
//! JWT / 网络 / 游标由 Tauri 壳层负责。
//!
//! 隐私硬边界(spec §1 / §2.4):
//! - 只出聚合桶,**不出**原始事件 / 事件内容 / 文件路径 / base_url /
//!   供应商显示名 / 密钥;
//! - `provider_id` 是每设备随机的 `p_xxxxxxxx`,**绝不能原样上传** ——
//!   只允许 `preset:<id>` / `builtin` / `cli` / `custom` 四种形状,
//!   其余一律 fail-closed 归一为 `custom`;
//! - `model_key` 超长 / 空 / 含控制字符归一为 `default`(超长会让整批
//!   400 并永久卡死该设备的上传)。
//!
//! 既有采集口径(写盘字段 / 切文件 / 滚动删除)**一律不改**:本模块只读。

use chrono::{DateTime, Duration, SecondsFormat, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::usage_stats::{read_event_line, EventLineRead};

/// 单批最多桶数(spec §3.2:1–500 条)。
pub const MAX_BATCH_BUCKETS: usize = 500;

/// 单批 body 字节上限(spec §3.2:整个 body ≤ 256 KiB)。
pub const MAX_BATCH_BODY_BYTES: usize = 256 * 1024;

/// 上传契约版本(spec §3.2:必须为 1)。
pub const SCHEMA_VERSION: u32 = 1;

/// 回填天数上限 = 本地用量事件保留窗口(spec §2.1:180 天滚动)。
///
/// 本地只留 `USAGE_KEEP_DAYS` 天,回填再久也没有本地数据可聚;
/// 调用方按服务端 `retention_days` 与本地窗口取小。
pub const MAX_BACKFILL_DAYS: u32 = crate::usage_stats::USAGE_KEEP_DAYS;

/// `batch_id` 定长(uuid v4 simple = 32 hex;spec §3.2:≤64 字符
/// `[A-Za-z0-9_-]`)。
const BATCH_ID_LEN: usize = 32;

/// 默认用量目录(`~/.kaya/usage`);HOME 缺失时 None。
///
/// 单一路径源:`usage_stats::usage_dir_at`(本模块不自己拼路径)。
pub fn default_usage_dir() -> Option<std::path::PathBuf> {
    crate::data_root::kaya_root().map(|root| crate::usage_stats::usage_dir_at(&root))
}

/// 桶粒度(spec §3.1:`hour` | `day`;部署级固定值,同一设备不得混用)。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum UploadBucketSize {
    Hour,
    Day,
}

impl UploadBucketSize {
    /// wire 值(`hour` / `day`)。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hour => "hour",
            Self::Day => "day",
        }
    }

    /// 桶时长(1 小时 / 1 天)。
    pub fn duration(self) -> Duration {
        match self {
            Self::Hour => Duration::hours(1),
            Self::Day => Duration::days(1),
        }
    }

    /// 桶下取整 = `ts` 所在桶的**起点**(UTC;对齐点返回自身)。
    ///
    /// 这是 **date_trunc** 语义:hour → 整点;day → UTC 00:00。
    ///
    /// 与契约 §3.4 的 `ceil_to_bucket` 的关系:§3.4 的
    /// `ceil_to_bucket(t)` 取的是「**不早于 t 的下一边界**」(对齐时 = t
    /// 自身,非对齐时 = 当前桶的结束边界)。本方法只在 **t 恰好对齐**时
    /// 等于它 —— 非对齐时 §3.4 落在桶的**结束边界**,而 `floor` 落在桶的
    /// **起点**。与之相对,[`UploadBucketSize::ceil`] 恒取桶的排他结束
    /// 边界(见其文档)。
    pub fn floor(self, ts: DateTime<Utc>) -> DateTime<Utc> {
        match self {
            Self::Hour => ts
                .with_minute(0)
                .and_then(|t| t.with_second(0))
                .and_then(|t| t.with_nanosecond(0))
                .unwrap_or(ts),
            Self::Day => ts
                .with_hour(0)
                .and_then(|t| t.with_minute(0))
                .and_then(|t| t.with_second(0))
                .and_then(|t| t.with_nanosecond(0))
                .unwrap_or(ts),
        }
    }

    /// 桶上取整 = `ts` 所在桶的**排他结束边界**(恒 > ts;**对齐点也返回
    /// 下一个边界**)。
    ///
    /// ⚠ **与契约 §3.4 的 `ceil_to_bucket` 同名不同义**:§3.4 的
    /// `ceil_to_bucket(t)` 取的是「**不早于 t 的下一边界**」——
    /// 对齐时返回 t 自身,非对齐时返回当前桶的结束边界。本方法恒取
    /// 当前桶的**排他结束边界**,因此:
    /// - **非对齐**时两者相同(都落在当前桶的结束边界);
    /// - **对齐**时 §3.4 返回 t 自身,本方法返回**下一个**桶的起点 ——
    ///   比 §3.4 晚一个桶。
    ///
    /// [`UploadBucketSize::floor`] 是 date_trunc(桶起点),只在 t 对齐时
    /// 等于 §3.4 的 `ceil_to_bucket`。
    ///
    /// 本方法的语义由游标口径钉死(Task 2:`cursor = ceil(now)`):
    /// - 关上传时游标必须落在**下一个**桶边界,否则关闭期间的事件会
    ///   被下次同步补传(plan Task 2「关闭期间事件不补传」);若改用
    ///   §3.4 的对齐语义,`now` 恰在桶边界时游标会停在当前桶起点,
    ///   关闭期间的事件会被补传;
    /// - spec §3.1 要求「当前桶每次拿到完整累计值」,聚合窗口的上界
    ///   必须越过当前桶 —— 若上界取整点边界,当前桶会整桶漏传。
    pub fn ceil(self, ts: DateTime<Utc>) -> DateTime<Utc> {
        self.floor(ts)
            .checked_add_signed(self.duration())
            .unwrap_or(ts)
    }
}

/// 上传桶(spec §3.2 请求体里的一个桶)。
///
/// 字段与契约逐字对应;桶值是**累计值**(不是增量)—— 同一桶后续有
/// 新事件时重新发完整累计值,服务端覆盖不累加(spec §3.3)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UploadBucket {
    /// 桶起点(RFC3339 UTC,`hour` 整点 / `day` UTC 00:00)。
    pub bucket_start: String,
    /// 桶粒度。
    pub bucket_size: UploadBucketSize,
    /// 采集路径(`chat` / `gateway`)。
    pub source: String,
    /// 使用方(agent 目录 id / `chat` / `cli`)。
    pub agent_key: String,
    /// 归一化后的供应商键(只允许 `preset:<id>` / `builtin` / `cli` /
    /// `custom` 四种形状)。
    pub provider_key: String,
    /// 归一化后的模型键(1–200 字符,无控制字符)。
    pub model_key: String,
    /// 输入侧 token 累计值。
    pub prompt_tokens: u64,
    /// 输出侧 token 累计值。
    pub completion_tokens: u64,
    /// 有效 total 累计值(spec §2.5 的 p+c 兜底已在聚合侧算好)。
    pub total_tokens: u64,
    /// 该桶聚合的原始事件行数。
    pub requests: u64,
}

/// 一次聚合的结果。
#[derive(Clone, Debug, Default)]
pub struct Aggregation {
    /// 聚合桶(按桶 key 字典序,确定性)。
    pub buckets: Vec<UploadBucket>,
    /// 跳过的坏行数(解析失败 / 非法 source / 非法 agent)。
    ///
    /// 日文件**逐行**容错:单个非法 UTF-8 字节只丢那一行。坏行是
    /// **可跳过**的(契约允许),调用方照常上传其余桶并记计数。
    pub skipped_bad_lines: u64,
    /// 跳过的未来事件数(`ts` > server_now + 1h)。
    pub skipped_future_events: u64,
    /// **文件级**读取失败数(权限 / EISDIR / EIO 等)。
    ///
    /// 与「坏行」是**两件事**:坏行只丢那一行,文件读不动则整天的数据
    /// 都不可信 —— 调用方必须让本轮**整体失败**(零摄入、零游标推进)
    /// 并走可重试路径,不得当成功把整天悄悄漏掉。
    pub read_failures: u64,
    /// 命中 provider 归一化**兜底**(未知 / 空串 / 非 `p_` 形状 ⇒
    /// `custom`)的事件数。
    ///
    /// 契约 §2.4 要求这种 fail-closed 归一化**本地记 warn**(防自由文本
    /// —— 甚至误填的 base_url —— 上云);这里只计数(零原文),由调用方
    /// 落 app_log。`p_` 无 preset 归 `custom` 是**正常**路径,不计。
    pub normalized_providers: u64,
    /// 命中 model 归一化**兜底**(空 / 超 200 字符 / 含控制字符 ⇒
    /// `default`)的事件数(契约 §2.4 要求本地记 warn;只计数,零原文)。
    pub normalized_models: u64,
    /// 实际贡献到桶里的事件所携带的非空原始 `provider_id`。
    ///
    /// 调用方据此为「已不在模型库里的本地供应商」补首见映射,防止旧桶
    /// 在后续同步中换供应商维度;窗口外或未通过校验的事件不收录。
    pub seen_provider_ids: BTreeSet<String>,
    /// 本轮首次归正的落后时钟事件，按文件名保存字节区间与固定桶。
    pub new_clock_corrections: BTreeMap<String, Vec<crate::usage_stats::EventClockCorrection>>,
    /// 本轮实际读完的事件文件高水位；只在整轮上传成功后持久化。
    pub observed_event_watermarks: BTreeMap<String, crate::usage_stats::EventFileWatermark>,
    /// 本轮完整读取且身份变化或截短的文件；成功同步后按新身份隔离现存前缀。
    pub replaced_event_files: Vec<String>,
    /// 已确认从目录删除、可以随成功同步退休的本地事件元数据文件名。
    pub missing_event_files: Vec<String>,
}

/// `provider_id` → `provider_key`(spec §2.4;隐私硬边界)。
///
/// 只出四种形状:`preset:<preset_id>` / `builtin` / `cli` / `custom`。
/// `p_xxxxxxxx` 是每设备随机的设备级标识,**绝不能原样上传**;查不到
/// provider / 没有 preset_id / preset_id 形状不合 → 一律 `custom`。
pub fn provider_key(provider_id: &str, presets: &BTreeMap<String, Option<String>>) -> String {
    match provider_id {
        "builtin" => "builtin".to_string(),
        "cli" => "cli".to_string(),
        "custom" => "custom".to_string(),
        id if is_local_provider_id(id) => match presets.get(id).and_then(|p| p.as_deref()) {
            Some(preset) if is_valid_preset_id(preset) => format!("preset:{preset}"),
            _ => "custom".to_string(),
        },
        _ => "custom".to_string(),
    }
}

/// `model_id` → `model_key`(spec §2.4)。
///
/// trim 后为空 / 超 200 字符 / 含控制字符 → `default`(超长会让整批
/// 400 并永久卡死该设备的上传);其余原样保留大小写与 Unicode。
pub fn model_key(model_id: &str) -> String {
    if model_id_needs_default(model_id) {
        "default".to_string()
    } else {
        model_id.trim().to_string()
    }
}

/// `model_id` 是否需要归一为 `default`(trim 后为空 / 超 200 字符 /
/// 含控制字符)。
///
/// 与 [`model_key`] 同一份判定(单一来源):聚合侧用它给「命中归一化
/// 兜底」计数(契约 §2.4 要求本地记 warn),不靠比对输出字符串反推
/// (真实模型 id 恰好叫 `default` 时不算兜底)。
pub fn model_id_needs_default(model_id: &str) -> bool {
    let trimmed = model_id.trim();
    trimmed.is_empty() || trimmed.chars().count() > 200 || trimmed.chars().any(|c| c.is_control())
}

/// `provider_id` 是否命中归一化**兜底**(契约 §2.4「其他 / 空串 /
/// 未知值」⇒ `custom` + 本地记 warn)。
///
/// `builtin` / `cli` / `custom` 是字面直通,`p_` 形状但无 preset 归
/// `custom` 是**正常**路径(自定义供应商)—— 两者都不算兜底。
pub fn provider_id_is_unknown(provider_id: &str) -> bool {
    !matches!(provider_id, "builtin" | "cli" | "custom") && !is_local_provider_id(provider_id)
}

/// 本地供应商 id 形状:`p_` + 8 位小写 hex(**整串**判定)。
fn is_local_provider_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("p_") else {
        return false;
    };
    rest.len() == 8
        && rest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `preset_id` 形状(spec §3.2:`[a-z0-9][a-z0-9._-]{0,63}`)。
fn is_valid_preset_id(preset: &str) -> bool {
    let mut chars = preset.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    preset.chars().count() <= 64
        && preset
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

/// `source` 合法值(spec §3.2:只有 `chat` / `gateway`)。
fn is_valid_source(source: &str) -> bool {
    matches!(source, "chat" | "gateway")
}

/// `agent_key` 合法值(spec §3.2:1–64 字符 `[A-Za-z0-9._-]`)。
///
/// 未知 agent id 允许(保留原文),但形状不合会让整批 400 —— 本地
/// fail-closed 跳过并计数。
fn is_valid_agent(agent: &str) -> bool {
    !agent.is_empty()
        && agent.len() <= 64
        && agent
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// 桶 key(spec §3.2:同一请求内不允许重复)。
type BucketKey = (String, UploadBucketSize, String, String, String, String);

/// 扫描 `[from, to)` 聚合用量桶(spec §3.1 / §9.2)。
///
/// - 只扫 `from` 所在 UTC 日到窗口内最后一个可能事件所在 UTC 日的
///   `events-YYYY-MM-DD.jsonl`;**事件时间以 `ts` 为准**,文件名只用来
///   定位候选文件。
/// - `to` 排他;`from` 闭。日常游标必须传桶边界,保证当前桶每次拿到
///   完整累计值(桶值是累计值,不是增量)。
/// - 坏行 / 非法 source / 非法 agent 跳过并计数;`ts` 晚于
///   `server_now + 1h` 的事件跳过并单独计数(服务端会判 `future_bucket`)。
/// - 日文件**逐行**读:单个非法 UTF-8 字节只丢那一行,不会带走整天
///   数据;整文件读不动(权限 / EISDIR)算**文件级失败**
///   ([`Aggregation::read_failures`]),调用方必须让本轮整体失败。
/// - 目录不存在 = 空数据(不是错误)。
pub fn aggregate_range(
    deployment: crate::usage_stats::UsageDeployment,
    dir: &Path,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    size: UploadBucketSize,
    presets: &BTreeMap<String, Option<String>>,
    server_now: DateTime<Utc>,
) -> Aggregation {
    aggregate_range_with_exclusions(
        deployment,
        dir,
        from,
        to,
        size,
        presets,
        server_now,
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        None,
    )
}

/// 单文件的**排除区间**索引:把「每行扫全表」变成对数级判定。
///
/// 判定与旧的全表 `any` **逐字等价**:区间 `[range.start, range.end)` 与
/// 本行字节区间 `[line_start, line_end)` 相交即命中。
struct ExclusionIndex {
    /// 区间起点(升序)。
    starts: Vec<u64>,
    /// 前缀最大终点:`prefix_max_end[i]` = 起点落在 `starts[0..=i]` 里的
    /// 区间的最大终点。
    prefix_max_end: Vec<u64>,
}

impl ExclusionIndex {
    /// 建索引(空集合 ⇒ 永不命中)。
    fn new(ranges: &[crate::usage_stats::EventByteRange]) -> Self {
        let mut sorted: Vec<(u64, u64)> = ranges
            .iter()
            .map(|range| (range.start, range.end))
            .collect();
        sorted.sort_unstable();
        let mut prefix_max_end = Vec::with_capacity(sorted.len());
        let mut running = 0u64;
        for (_, end) in &sorted {
            running = running.max(*end);
            prefix_max_end.push(running);
        }
        Self {
            starts: sorted.into_iter().map(|(start, _)| start).collect(),
            prefix_max_end,
        }
    }

    /// 本行字节区间是否与任一排除区间相交。
    fn overlaps(&self, line_start: u64, line_end: u64) -> bool {
        // 起点早于行尾的区间构成前缀;前缀里的最大终点晚于行首 ⇒ 相交。
        let count = self.starts.partition_point(|start| *start < line_end);
        count > 0 && self.prefix_max_end[count - 1] > line_start
    }
}

/// 单个文件身份的**时钟归正**索引。
struct FileClockIndex {
    /// 按 `(start, end)` 升序的记录下标。
    sorted: Vec<(u64, u64, usize)>,
    /// 前缀最大终点:`prefix_max_end[i]` = `sorted[0..=i]` 里的最大终点
    /// (覆盖判定的一次性否证)。
    prefix_max_end: Vec<u64>,
    /// 精确字节键 → **第一个**同键记录下标(旧「首个匹配」语义)。
    exact: BTreeMap<(u64, u64), usize>,
}

/// 单个文件的**时钟归正**索引(按 `file_id` 分组)。
///
/// 归正记录的命中要求 `file_id` 逐字相等 ⇒ 同一文件里可能同时存在旧身份
/// (文件删除重建前)与当前身份的记录,必须按身份分组索引。
struct ClockCorrectionsIndex<'a> {
    by_file: BTreeMap<&'a str, FileClockIndex>,
}

impl<'a> ClockCorrectionsIndex<'a> {
    /// 建索引。
    fn new(corrections: &'a [crate::usage_stats::EventClockCorrection]) -> Self {
        let mut by_file: BTreeMap<&'a str, FileClockIndex> = BTreeMap::new();
        for (position, correction) in corrections.iter().enumerate() {
            let index = by_file
                .entry(correction.file_id.as_str())
                .or_insert_with(|| FileClockIndex {
                    sorted: Vec::new(),
                    prefix_max_end: Vec::new(),
                    exact: BTreeMap::new(),
                });
            index
                .sorted
                .push((correction.start, correction.end, position));
            // 「首个匹配」语义:同键只记**第一条**。
            index
                .exact
                .entry((correction.start, correction.end))
                .or_insert(position);
        }
        for index in by_file.values_mut() {
            index.sorted.sort_unstable();
            let mut prefix_max_end = Vec::with_capacity(index.sorted.len());
            let mut running = 0u64;
            for (_, end, _) in &index.sorted {
                running = running.max(*end);
                prefix_max_end.push(running);
            }
            index.prefix_max_end = prefix_max_end;
        }
        Self { by_file }
    }

    /// 命中本行字节区间的归正记录。
    ///
    /// 判定顺序(向后兼容):
    /// 1. **精确命中**(字节区间逐字相等)⇒ 取**第一个**同键记录
    ///    (旧实现「首个匹配」语义,逐字保留);
    /// 2. 没有精确命中时,取**覆盖**本行字节区间的记录 —— 落盘状态把同桶
    ///    相邻归正合并成一条 span 后,由这条语义命中(见
    ///    [`merge_clock_corrections`] 与 [`crate::usage_stats::EventClockCorrection`])。
    ///
    /// 覆盖判定取「起点 ≤ 行首的记录里,**从后往前第一条真正覆盖行尾**的」:
    /// 区间互不相交时它唯一(与旧「最后一条起点 ≤ 行首且覆盖」等价),而
    /// 出现嵌套(**外层 `[0,100)` 内含内层 `[10,20)`**)时内层不会遮蔽
    /// 外层。落盘合并只并**字节相邻**的同桶 span ⇒ 当前产不出嵌套区间,
    /// 这里只是防御:任何来源的嵌套 / 重叠记录都不得让外层失效。
    fn lookup(
        &self,
        corrections: &'a [crate::usage_stats::EventClockCorrection],
        file_id: &str,
        start: u64,
        end: u64,
    ) -> Option<&'a crate::usage_stats::EventClockCorrection> {
        let index = self.by_file.get(file_id)?;
        if let Some(position) = index.exact.get(&(start, end)) {
            return Some(&corrections[*position]);
        }
        // 覆盖判定:前缀里**没有**任何记录覆盖行尾 ⇒ 一次比较即可否证
        // (互不相交的常态保持 O(log n));有覆盖时才从后往前找最近一条。
        let count = index.sorted.partition_point(|item| item.0 <= start);
        if count == 0 || index.prefix_max_end[count - 1] < end {
            return None;
        }
        index.sorted[..count]
            .iter()
            .rev()
            .find(|(_, span_end, _)| *span_end >= end)
            .map(|&(_, _, position)| &corrections[position])
    }
}

/// 把同 `file_id`、同 `bucket_start` 且**字节相邻**的归正记录合并成一条
/// span(落盘状态的有界表示)。
///
/// - **无损**:只在「前一条的 `end` == 后一条的 `start`」时合并 ⇒ 合并后
///   的区间恰好是两条区间的并集,中间不夹任何未归正的字节 ⇒ 覆盖判定
///   (见 [`ClockCorrectionsIndex::lookup`])与逐条归正等价。
/// - **不截断**:不用「条数上限」丢记录(那会少计)—— 连续归正合并成一条,
///   记录数随「不连续段数」增长,而不是随「事件条数」增长。
/// - 同一字节区间存在**不同桶**的归正属于损坏状态(系统不会产生:每个
///   事件行最多归正一次)⇒ 此类记录**不参与合并**,原样保留(避免改变
///   「首个匹配」的归属)。
///
/// 输出保持输入的相对顺序(合并后的记录落在被合并段的**第一条**位置上)
/// ⇒ 「首个匹配」语义不变。
pub fn merge_clock_corrections(
    corrections: &[crate::usage_stats::EventClockCorrection],
) -> Vec<crate::usage_stats::EventClockCorrection> {
    // 同一字节区间出现不同桶 ⇒ 损坏状态:不参与合并。
    let mut buckets_by_key: BTreeMap<(String, u64, u64), BTreeSet<DateTime<Utc>>> = BTreeMap::new();
    for correction in corrections {
        buckets_by_key
            .entry((correction.file_id.clone(), correction.start, correction.end))
            .or_default()
            .insert(correction.bucket_start);
    }
    let ambiguous: BTreeSet<(String, u64, u64)> = buckets_by_key
        .into_iter()
        .filter(|(_, buckets)| buckets.len() > 1)
        .map(|(key, _)| key)
        .collect();

    // 按 (file_id, bucket_start) 分组,组内按字节起点升序。
    let mut groups: BTreeMap<(&str, DateTime<Utc>), Vec<usize>> = BTreeMap::new();
    for (position, correction) in corrections.iter().enumerate() {
        groups
            .entry((correction.file_id.as_str(), correction.bucket_start))
            .or_default()
            .push(position);
    }
    for members in groups.values_mut() {
        members.sort_by_key(|&position| {
            (
                corrections[position].start,
                corrections[position].end,
                position,
            )
        });
    }

    // 组内把「字节相邻」的连续段合并成一条。
    let mut merged_at: BTreeMap<usize, crate::usage_stats::EventClockCorrection> = BTreeMap::new();
    let mut absorbed: BTreeSet<usize> = BTreeSet::new();
    for members in groups.values() {
        let mut run: Vec<usize> = Vec::new();
        {
            let flush =
                |run: &mut Vec<usize>,
                 merged_at: &mut BTreeMap<usize, crate::usage_stats::EventClockCorrection>,
                 absorbed: &mut BTreeSet<usize>| {
                    if run.len() < 2 {
                        run.clear();
                        return;
                    }
                    let mut merged = corrections[run[0]].clone();
                    for &position in run.iter().skip(1) {
                        merged.end = corrections[position].end;
                        absorbed.insert(position);
                    }
                    merged_at.insert(run[0], merged);
                    run.clear();
                };
            for &position in members {
                let correction = &corrections[position];
                let key = (correction.file_id.clone(), correction.start, correction.end);
                if ambiguous.contains(&key) {
                    flush(&mut run, &mut merged_at, &mut absorbed);
                    continue;
                }
                if let Some(&last) = run.last() {
                    if corrections[last].end == correction.start {
                        run.push(position);
                        continue;
                    }
                }
                flush(&mut run, &mut merged_at, &mut absorbed);
                run.push(position);
            }
            flush(&mut run, &mut merged_at, &mut absorbed);
        }
    }

    // 按输入顺序输出:合并段落在段首位置,被吸收的记录不再单独输出。
    let mut out = Vec::with_capacity(corrections.len());
    for (position, correction) in corrections.iter().enumerate() {
        if absorbed.contains(&position) {
            continue;
        }
        match merged_at.get(&position) {
            Some(merged) => out.push(merged.clone()),
            None => out.push(correction.clone()),
        }
    }
    out
}

/// 同 [`aggregate_range`]，另按本地 JSONL 字节区间排除授权前或关闭期间已落盘的事件。
/// 有授权下界或成功扫描基线时也扫描目录内其它事件日文件，使跨 UTC 日的落后时钟事件能经字节校验后归桶。
/// `scan_watermarks` 区分已成功扫描的旧字节与新追加字节；None 是旧状态或新授权边界，保守不新增归正。
pub fn aggregate_range_with_exclusions(
    deployment: crate::usage_stats::UsageDeployment,
    dir: &Path,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    size: UploadBucketSize,
    presets: &BTreeMap<String, Option<String>>,
    server_now: DateTime<Utc>,
    exclusions: &BTreeMap<String, Vec<crate::usage_stats::EventByteRange>>,
    clock_corrections: &BTreeMap<String, Vec<crate::usage_stats::EventClockCorrection>>,
    scan_watermarks: Option<&BTreeMap<String, crate::usage_stats::EventFileWatermark>>,
    authorization_floor: Option<DateTime<Utc>>,
) -> Aggregation {
    aggregate_range_with_file_exclusions(
        deployment,
        dir,
        from,
        to,
        size,
        presets,
        server_now,
        exclusions,
        clock_corrections,
        scan_watermarks,
        authorization_floor,
        &BTreeMap::new(),
    )
}

/// 另按逐文件桶级时间范围隔离替换时仍开放的云端桶，避免不完整累计值覆盖旧值。
pub fn aggregate_range_with_file_exclusions(
    deployment: crate::usage_stats::UsageDeployment,
    dir: &Path,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    size: UploadBucketSize,
    presets: &BTreeMap<String, Option<String>>,
    server_now: DateTime<Utc>,
    exclusions: &BTreeMap<String, Vec<crate::usage_stats::EventByteRange>>,
    clock_corrections: &BTreeMap<String, Vec<crate::usage_stats::EventClockCorrection>>,
    scan_watermarks: Option<&BTreeMap<String, crate::usage_stats::EventFileWatermark>>,
    authorization_floor: Option<DateTime<Utc>>,
    bucket_exclusions: &BTreeMap<String, Vec<crate::usage_stats::EventBucketExclusion>>,
) -> Aggregation {
    aggregate_range_with_file_exclusions_with_hook(
        deployment,
        dir,
        from,
        to,
        size,
        presets,
        server_now,
        exclusions,
        clock_corrections,
        scan_watermarks,
        authorization_floor,
        bucket_exclusions,
        || {},
    )
}

fn aggregate_range_with_file_exclusions_with_hook(
    deployment: crate::usage_stats::UsageDeployment,
    dir: &Path,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    size: UploadBucketSize,
    presets: &BTreeMap<String, Option<String>>,
    server_now: DateTime<Utc>,
    exclusions: &BTreeMap<String, Vec<crate::usage_stats::EventByteRange>>,
    clock_corrections: &BTreeMap<String, Vec<crate::usage_stats::EventClockCorrection>>,
    scan_watermarks: Option<&BTreeMap<String, crate::usage_stats::EventFileWatermark>>,
    authorization_floor: Option<DateTime<Utc>>,
    bucket_exclusions: &BTreeMap<String, Vec<crate::usage_stats::EventBucketExclusion>>,
    after_enumerate: impl FnOnce(),
) -> Aggregation {
    let mut out = Aggregation::default();
    if deployment == crate::usage_stats::UsageDeployment::Local || from >= to {
        return out;
    }
    let future_limit = server_now
        .checked_add_signed(Duration::hours(1))
        .unwrap_or(server_now);
    let mut acc: BTreeMap<BucketKey, UploadBucket> = BTreeMap::new();
    let mut file_names = BTreeSet::new();
    let mut day = from.date_naive();
    let last_day = to
        .checked_sub_signed(Duration::nanoseconds(1))
        .map(|last_event| last_event.date_naive())
        .unwrap_or(day);
    loop {
        file_names.insert(format!("events-{}.jsonl", day.format("%Y-%m-%d")));
        if day >= last_day {
            break;
        }
        // 溢出保护:9999-12-31 + 1 天会 panic(chrono 的 Add 溢出即 panic)。
        let Some(next) = day.checked_add_signed(Duration::days(1)) else {
            break;
        };
        day = next;
    }
    if authorization_floor.is_some()
        || !exclusions.is_empty()
        || !clock_corrections.is_empty()
        || !bucket_exclusions.is_empty()
        || scan_watermarks.is_some()
    {
        // 目录枚举同时用于退休已删除文件的元数据。有时钟归正时，额外候选
        // 只含新字节/身份变化文件，以及当前桶需要累计的既有归正文件。
        match std::fs::read_dir(dir) {
            Ok(entries) => {
                let mut present = BTreeSet::new();
                for entry in entries {
                    let Ok(entry) = entry else {
                        out.read_failures += 1;
                        return out;
                    };
                    let name = entry.file_name();
                    let Ok(name) = name.into_string() else {
                        continue;
                    };
                    let valid = name
                        .strip_prefix("events-")
                        .and_then(|s| s.strip_suffix(".jsonl"))
                        .is_some_and(|date| {
                            chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok()
                        });
                    if !valid {
                        continue;
                    }
                    present.insert(name.clone());
                    let has_scan_baseline = scan_watermarks
                        .and_then(|watermarks| watermarks.get(&name))
                        .is_some();
                    if (authorization_floor.is_some()
                        || has_scan_baseline
                        || clock_corrections.contains_key(&name))
                        && !file_names.contains(&name)
                    {
                        let Ok(handle) = std::fs::File::open(entry.path()) else {
                            out.read_failures += 1;
                            return out;
                        };
                        let Ok(metadata) = handle.metadata() else {
                            out.read_failures += 1;
                            return out;
                        };
                        let Ok(file_id) = crate::usage_stats::event_file_id(&handle) else {
                            out.read_failures += 1;
                            return out;
                        };
                        let known_end = exclusions
                            .get(&name)
                            .into_iter()
                            .flatten()
                            .map(|range| range.end)
                            .chain(
                                clock_corrections
                                    .get(&name)
                                    .into_iter()
                                    .flatten()
                                    .map(|correction| correction.end),
                            )
                            .chain(
                                scan_watermarks
                                    .and_then(|watermarks| watermarks.get(&name))
                                    .map(|watermark| watermark.offset),
                            )
                            .max()
                            .unwrap_or(0);
                        let identity_changed =
                            exclusions.get(&name).into_iter().flatten().any(|range| {
                                range.file_id.as_deref().is_some_and(|id| id != file_id)
                            }) || clock_corrections
                                .get(&name)
                                .into_iter()
                                .flatten()
                                .any(|correction| correction.file_id != file_id)
                                || scan_watermarks
                                    .and_then(|watermarks| watermarks.get(&name))
                                    .is_some_and(|watermark| watermark.file_id != file_id);
                        let needs_cumulative = clock_corrections
                            .get(&name)
                            .into_iter()
                            .flatten()
                            .any(|correction| {
                                correction.bucket_start >= size.floor(from)
                                    && correction.bucket_start < to
                            });
                        if (authorization_floor.is_some() || has_scan_baseline)
                            && (identity_changed || metadata.len() != known_end)
                            || needs_cumulative
                        {
                            file_names.insert(name);
                        }
                    }
                }
                out.missing_event_files.extend(
                    exclusions
                        .keys()
                        .chain(clock_corrections.keys())
                        .chain(bucket_exclusions.keys())
                        .chain(
                            scan_watermarks
                                .into_iter()
                                .flat_map(|watermarks| watermarks.keys()),
                        )
                        .filter(|name| !present.contains(*name))
                        .cloned(),
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                out.missing_event_files = exclusions
                    .keys()
                    .chain(clock_corrections.keys())
                    .chain(bucket_exclusions.keys())
                    .chain(
                        scan_watermarks
                            .into_iter()
                            .flat_map(|watermarks| watermarks.keys()),
                    )
                    .cloned()
                    .collect();
            }
            Err(_) => {
                out.read_failures += 1;
                return out;
            }
        }
        out.missing_event_files.sort();
        out.missing_event_files.dedup();
    }
    after_enumerate();
    for file_name in file_names {
        let file = dir.join(&file_name);
        let excluded_ranges = exclusions.get(&file_name);
        match std::fs::File::open(&file) {
            Ok(handle) => {
                let Ok(metadata) = handle.metadata() else {
                    out.read_failures += 1;
                    continue;
                };
                let Ok(file_id) = crate::usage_stats::event_file_id(&handle) else {
                    out.read_failures += 1;
                    continue;
                };
                let active_corrections = clock_corrections.get(&file_name);
                // 逐行查找改成**按文件建索引**(旧实现每行扫全表 ⇒ O(n²)):
                // 排除区间走前缀最大值,时钟归正走「精确键 + 覆盖」两级判定。
                let active_correction_list: &[crate::usage_stats::EventClockCorrection] =
                    active_corrections.map_or(&[], |list| list.as_slice());
                let correction_index = ClockCorrectionsIndex::new(active_correction_list);
                let exclusion_index =
                    excluded_ranges.map(|ranges| ExclusionIndex::new(ranges.as_slice()));
                let previous_watermark =
                    scan_watermarks.and_then(|watermarks| watermarks.get(&file_name));
                let known_end = excluded_ranges
                    .into_iter()
                    .flatten()
                    .map(|range| range.end)
                    .chain(
                        active_corrections
                            .into_iter()
                            .flatten()
                            .map(|correction| correction.end),
                    )
                    .chain(previous_watermark.map(|watermark| watermark.offset))
                    .max()
                    .unwrap_or(0);
                let file_replaced = excluded_ranges.is_some_and(|ranges| {
                    ranges
                        .iter()
                        .any(|range| range.file_id.as_deref().is_some_and(|id| id != file_id))
                }) || active_corrections.is_some_and(|corrections| {
                    corrections
                        .iter()
                        .any(|correction| correction.file_id != file_id)
                }) || previous_watermark
                    .is_some_and(|watermark| watermark.file_id != file_id)
                    || metadata.len() < known_end;
                let mut reader = std::io::BufReader::new(handle);
                let mut raw: Vec<u8> = Vec::new();
                let mut byte_offset = 0u64;
                let mut read_complete = true;
                loop {
                    let line_start = byte_offset;
                    match read_event_line(&mut reader, &mut raw) {
                        Ok(EventLineRead::Eof) => break,
                        Ok(EventLineRead::Line(read)) => byte_offset += read as u64,
                        Ok(EventLineRead::TooLong(read)) => {
                            byte_offset += read as u64;
                            if file_replaced
                                || exclusion_index
                                    .as_ref()
                                    .is_some_and(|index| index.overlaps(line_start, byte_offset))
                            {
                                continue;
                            }
                            out.skipped_bad_lines += 1;
                            continue;
                        }
                        // 读错误不可恢复(EIO / EISDIR 等):停止读这个
                        // 文件(继续迭代会无限报错)。这是**文件级**失败
                        // (不是坏行)—— 整天的数据都不可信,调用方必须
                        // 让本轮整体失败(零摄入、零游标推进)。
                        Err(_) => {
                            out.read_failures += 1;
                            read_complete = false;
                            break;
                        }
                    }
                    if file_replaced
                        || exclusion_index
                            .as_ref()
                            .is_some_and(|index| index.overlaps(line_start, byte_offset))
                    {
                        continue;
                    }
                    while matches!(raw.last(), Some(b'\n') | Some(b'\r')) {
                        raw.pop();
                    }
                    let payload_end = line_start + raw.len() as u64;
                    if raw.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    // 逐行解码:单个非法 UTF-8 字节只丢**那一行**,
                    // 不再像整块 read_to_string 那样静默丢掉整天数据
                    // (与项目 read_jsonl 的单行容错纪律一致)。
                    let Ok(line) = std::str::from_utf8(&raw) else {
                        out.skipped_bad_lines += 1;
                        continue;
                    };
                    let Ok(ev) = serde_json::from_str::<crate::usage_stats::UsageEvent>(line)
                    else {
                        out.skipped_bad_lines += 1;
                        continue;
                    };
                    if ev
                        .deployment
                        .as_deref()
                        .is_some_and(|tag| tag != deployment.as_str())
                    {
                        continue;
                    }
                    let Ok(mut ts) =
                        DateTime::parse_from_rfc3339(&ev.ts).map(|d| d.with_timezone(&Utc))
                    else {
                        out.skipped_bad_lines += 1;
                        continue;
                    };
                    if ts > future_limit {
                        out.skipped_future_events += 1;
                        continue;
                    }
                    let original_ts = ts;
                    let mut new_correction = None;
                    let new_physical_event = scan_watermarks.is_some_and(|watermarks| {
                        match watermarks.get(&file_name) {
                            Some(watermark) => {
                                // 追加修复有时只给已扫描的旧行补换行，旧正文没有变化。
                                watermark.file_id == file_id && payload_end > watermark.offset
                            }
                            // 有授权下界时，基线后新文件的全部字节都是新事件；
                            // 无下界时必须有该文件的既有基线，不能把目录里
                            // 从未纳入扫描的旧文件误当成新增内容。
                            None => authorization_floor.is_some(),
                        }
                    });
                    let correction = correction_index
                        .lookup(active_correction_list, &file_id, line_start, byte_offset)
                        .or_else(|| {
                            // 已归正的完整旧行当时可能还没有分隔符。
                            if payload_end == byte_offset {
                                return None;
                            }
                            correction_index.lookup(
                                active_correction_list,
                                &file_id,
                                line_start,
                                payload_end,
                            )
                        });
                    if let Some(correction) = correction {
                        // 非对齐窗口必须保留一个桶内可见时间；跨桶后则沿用
                        // 原桶起点并被窗口过滤，不能重新归入当前桶。
                        ts = if size.floor(from) == correction.bucket_start {
                            from
                        } else {
                            correction.bucket_start
                        };
                    } else if authorization_floor.is_some_and(|floor| ts < floor)
                        || (ts < from && new_physical_event)
                    {
                        // 授权前的落后时间戳可以直接归正；其他落后事件必须
                        // 是上次成功扫描之后新增的物理字节。无授权下界时同样
                        // 适用，避免同文件已正常上传的旧前缀被重新归正。
                        ts = from;
                        new_correction = Some(crate::usage_stats::EventClockCorrection {
                            start: line_start,
                            end: byte_offset,
                            file_id: file_id.clone(),
                            bucket_start: size.floor(from),
                        });
                    }
                    let bucket_excluded = bucket_exclusions.get(&file_name).is_some_and(|ranges| {
                        ranges.iter().any(|range| {
                            (original_ts >= range.bucket_start && original_ts < range.bucket_end)
                                || (ts >= range.bucket_start && ts < range.bucket_end)
                        })
                    });
                    if bucket_excluded {
                        continue;
                    }
                    if ts < from || ts >= to {
                        continue;
                    }
                    if !is_valid_source(&ev.source) || !is_valid_agent(&ev.agent) {
                        out.skipped_bad_lines += 1;
                        continue;
                    }
                    if let Some(correction) = new_correction {
                        out.new_clock_corrections
                            .entry(file_name.clone())
                            .or_default()
                            .push(correction);
                    }
                    if !ev.provider_id.is_empty() {
                        out.seen_provider_ids.insert(ev.provider_id.clone());
                    }
                    // spec §2.5:有效 total = total>0 ? total : prompt+completion。
                    let prompt = ev.prompt_tokens.unwrap_or(0) as u64;
                    let completion = ev.completion_tokens.unwrap_or(0) as u64;
                    let total = ev
                        .total_tokens
                        .filter(|v| *v > 0)
                        .map(|v| v as u64)
                        .unwrap_or(prompt + completion);
                    let bucket_start = format_bucket_start(size.floor(ts));
                    let source = ev.source.clone();
                    let agent = ev.agent.clone();
                    let provider = provider_key(&ev.provider_id, presets);
                    let model = model_key(&ev.model_id);
                    // 归一化兜底计数(契约 §2.4 要求本地记 warn;只计数,
                    // 零原文 —— 原文可能形如误填的 base_url)。
                    if provider_id_is_unknown(&ev.provider_id) {
                        out.normalized_providers += 1;
                    }
                    if model_id_needs_default(&ev.model_id) {
                        out.normalized_models += 1;
                    }
                    let key = (
                        bucket_start.clone(),
                        size,
                        source.clone(),
                        agent.clone(),
                        provider.clone(),
                        model.clone(),
                    );
                    let bucket = acc.entry(key).or_insert_with(|| UploadBucket {
                        bucket_start,
                        bucket_size: size,
                        source,
                        agent_key: agent,
                        provider_key: provider,
                        model_key: model,
                        prompt_tokens: 0,
                        completion_tokens: 0,
                        total_tokens: 0,
                        requests: 0,
                    });
                    bucket.prompt_tokens = bucket.prompt_tokens.saturating_add(prompt);
                    bucket.completion_tokens = bucket.completion_tokens.saturating_add(completion);
                    bucket.total_tokens = bucket.total_tokens.saturating_add(total);
                    bucket.requests = bucket.requests.saturating_add(1);
                }
                if read_complete {
                    out.missing_event_files.retain(|f| f != &file_name);
                    if file_replaced {
                        out.replaced_event_files.push(file_name.clone());
                    }
                    out.observed_event_watermarks.insert(
                        file_name.clone(),
                        crate::usage_stats::EventFileWatermark {
                            file_id,
                            offset: byte_offset,
                        },
                    );
                }
            }
            // 文件不存在 = 空数据(不是错误);非 NotFound 的读错误
            // (权限 / EISDIR 等)是**文件级**失败 —— 不得静默丢掉整天,
            // 调用方必须让本轮整体失败。
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if (excluded_ranges.is_some()
                    || clock_corrections.contains_key(&file_name)
                    || bucket_exclusions.contains_key(&file_name)
                    || scan_watermarks
                        .is_some_and(|watermarks| watermarks.contains_key(&file_name)))
                    && !out.missing_event_files.contains(&file_name)
                {
                    out.missing_event_files.push(file_name);
                }
            }
            Err(_) => {
                out.read_failures += 1;
            }
        }
    }
    out.buckets = acc.into_values().collect();
    out
}

/// 桶起点格式(RFC3339 UTC,秒精度,`Z` 后缀)。
fn format_bucket_start(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// 上传批次(spec §3.2 请求体)。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UploadBatch {
    /// 契约版本(恒 1)。
    pub schema_version: u32,
    /// 设备 id(`d_[a-z0-9]{8,32}`;由调用方生成并本地持久化)。
    pub device_id: String,
    /// 批次追踪 id(≤64 字符 `[A-Za-z0-9_-]`;不是幂等键)。
    pub batch_id: String,
    /// 本批的桶(1–500 条,同批内不得有重复桶 key)。
    pub buckets: Vec<UploadBucket>,
    /// 回填标记(仅回填批次带;普通同步批次不带)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backfill: Option<bool>,
    /// 回填天数上限(仅回填批次带)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_days: Option<u32>,
}

impl UploadBatch {
    /// 造一个新批次:生成合法 `batch_id`、写死 `schema_version: 1`。
    pub fn new(device_id: &str, buckets: Vec<UploadBucket>, backfill: Option<u32>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            device_id: device_id.to_string(),
            batch_id: uuid::Uuid::new_v4().simple().to_string(),
            buckets,
            backfill: backfill.map(|_| true),
            max_days: backfill,
        }
    }
}

/// 把桶切成若干批:每批 ≤500 桶,且**实际序列化后的 body** ≤256 KiB。
///
/// 体积闸不靠固定估算:逐桶序列化累加 + 封批后按真实 envelope 复核,
/// 超限就拆批(spec §3.2:body ≤ 256 KiB、`buckets` ≤ 500)。
pub fn batches(
    device_id: &str,
    buckets: Vec<UploadBucket>,
    backfill: Option<u32>,
) -> Vec<UploadBatch> {
    // 同一请求内不得有重复桶 key(spec §3.2:重复直接 400 整批拒绝)——
    // 先合并同键桶,保证请求恒合法。
    let buckets = merge_duplicate_keys(buckets);
    // envelope 固定开销(前缀 + 后缀):`{"schema_version":1,"device_id":…,
    // "batch_id":…,"buckets":[` + `]` + 可选回填字段 + `}`。
    let prefix_len = envelope_prefix_len(device_id);
    let suffix_len = envelope_suffix_len(backfill);
    let mut out: Vec<UploadBatch> = Vec::new();
    let mut current: Vec<UploadBucket> = Vec::new();
    let mut current_len = prefix_len + suffix_len;
    for bucket in buckets {
        let bucket_len = serde_json::to_vec(&bucket).map(|v| v.len()).unwrap_or(0);
        let sep = usize::from(!current.is_empty());
        let over = current.len() >= MAX_BATCH_BUCKETS
            || current_len + sep + bucket_len > MAX_BATCH_BODY_BYTES;
        if over && !current.is_empty() {
            push_batch(&mut out, device_id, std::mem::take(&mut current), backfill);
            current_len = prefix_len + suffix_len;
        }
        let sep = usize::from(!current.is_empty());
        current.push(bucket);
        current_len += sep + bucket_len;
    }
    push_batch(&mut out, device_id, current, backfill);

    // 体积闸复核:真实 envelope 超限(归一化后各字段有界,理论上到不了)
    // 就把该批对半拆开重来 —— 绝不让 body 超过服务端上限。
    let mut verified: Vec<UploadBatch> = Vec::new();
    for batch in out {
        split_oversized(device_id, batch, backfill, &mut verified);
    }
    verified
}

/// 封上一批(空批直接丢弃 —— 服务端对 0 桶返回 `invalid_request`)。
fn push_batch(
    out: &mut Vec<UploadBatch>,
    device_id: &str,
    buckets: Vec<UploadBucket>,
    backfill: Option<u32>,
) {
    if buckets.is_empty() {
        return;
    }
    out.push(UploadBatch::new(device_id, buckets, backfill));
}

/// 同键桶合并(指标累加)。
///
/// 服务端对「同一请求内重复桶 key」整批 400(spec §3.2),客户端必须先
/// 合并。正常调用路径(一次 `aggregate_range`)不会产生重复;这里做
/// 防御,免得一次重复把整设备的上传卡死。合并值是**临时**的:下一轮
/// 同步重新聚合并发完整累计值,会自愈(spec §3.3 覆盖语义)。
fn merge_duplicate_keys(buckets: Vec<UploadBucket>) -> Vec<UploadBucket> {
    // BTreeMap 只负责同键定位;输出 Vec 保留输入顺序,供回填按新到旧发送。
    let mut indices: BTreeMap<BucketKey, usize> = BTreeMap::new();
    let mut merged: Vec<UploadBucket> = Vec::new();
    for bucket in buckets {
        let key = (
            bucket.bucket_start.clone(),
            bucket.bucket_size,
            bucket.source.clone(),
            bucket.agent_key.clone(),
            bucket.provider_key.clone(),
            bucket.model_key.clone(),
        );
        if let Some(index) = indices.get(&key).copied() {
            let existing = &mut merged[index];
            existing.prompt_tokens = existing.prompt_tokens.saturating_add(bucket.prompt_tokens);
            existing.completion_tokens = existing
                .completion_tokens
                .saturating_add(bucket.completion_tokens);
            existing.total_tokens = existing.total_tokens.saturating_add(bucket.total_tokens);
            existing.requests = existing.requests.saturating_add(bucket.requests);
        } else {
            indices.insert(key, merged.len());
            merged.push(bucket);
        }
    }
    merged
}

/// envelope 前缀字节数(与 serde_json 实际输出一致)。
fn envelope_prefix_len(device_id: &str) -> usize {
    let device_json = serde_json::to_string(device_id)
        .map(|s| s.len())
        .unwrap_or(device_id.len() + 2);
    const HEAD: &str = r#"{"schema_version":1,"device_id":"#;
    const MID: &str = r#","batch_id":""#;
    const TAIL: &str = r#"","buckets":["#;
    HEAD.len() + device_json + MID.len() + BATCH_ID_LEN + TAIL.len()
}

/// envelope 后缀字节数(`]` + 可选回填字段 + `}`)。
fn envelope_suffix_len(backfill: Option<u32>) -> usize {
    match backfill {
        Some(days) => {
            const FIELD: &str = r#","backfill":true,"max_days":"#;
            1 + FIELD.len() + days.to_string().len() + 1
        }
        None => 2,
    }
}

/// 真实 body 超限的批对半拆开(单桶超限不可能发生:归一化后各字段有界,
/// 最坏单桶 < 1 KiB —— 此时原样保留,宁可一批 400 也不静默丢桶)。
fn split_oversized(
    device_id: &str,
    batch: UploadBatch,
    backfill: Option<u32>,
    out: &mut Vec<UploadBatch>,
) {
    let len = serde_json::to_vec(&batch).map(|v| v.len()).unwrap_or(0);
    if len <= MAX_BATCH_BODY_BYTES || batch.buckets.len() <= 1 {
        out.push(batch);
        return;
    }
    let mut buckets = batch.buckets;
    let right = buckets.split_off(buckets.len() / 2);
    split_oversized(
        device_id,
        UploadBatch::new(device_id, buckets, backfill),
        backfill,
        out,
    );
    split_oversized(
        device_id,
        UploadBatch::new(device_id, right, backfill),
        backfill,
        out,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use std::collections::BTreeMap;
    use std::path::Path;

    fn dt(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn write_lines(dir: &Path, day: &str, lines: &[&str]) {
        std::fs::write(
            dir.join(format!("events-{day}.jsonl")),
            format!("{}\n", lines.join("\n")),
        )
        .unwrap();
    }

    fn presets_of(pairs: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
        pairs
            .iter()
            .map(|(id, preset)| ((*id).to_string(), preset.map(|s| s.to_string())))
            .collect()
    }

    /// 只取某桶的 model_key(归一化断言用)。
    fn model_key_of(out: &Aggregation, idx: usize) -> &str {
        &out.buckets[idx].model_key
    }

    #[test]
    fn aggregate_excludes_authorization_and_disabled_byte_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("events-2026-10-20.jsonl");
        for ts in [
            "2026-10-20T01:00:00Z",
            "2026-10-20T02:00:00Z",
            "2026-10-20T03:00:00Z",
        ] {
            crate::usage_stats::append_event(
                dir.path(),
                &crate::usage_stats::UsageEvent {
                    deployment: Some("cn".into()),
                    ts: ts.into(),
                    source: "chat".into(),
                    agent: "cli".into(),
                    provider_id: "cli".into(),
                    model_id: "default".into(),
                    prompt_tokens: None,
                    completion_tokens: None,
                    total_tokens: Some(15),
                },
            )
            .unwrap();
        }
        let bytes = std::fs::read(&file).unwrap();
        let first_end = bytes.iter().position(|b| *b == b'\n').unwrap() as u64 + 1;
        let second_end = bytes[..]
            .iter()
            .enumerate()
            .filter(|(_, b)| **b == b'\n')
            .nth(1)
            .unwrap()
            .0 as u64
            + 1;
        let aggregate = |ranges| {
            aggregate_range_with_exclusions(
                crate::usage_stats::UsageDeployment::Cn,
                dir.path(),
                dt("2026-10-20T00:00:00Z"),
                dt("2026-10-21T00:00:00Z"),
                UploadBucketSize::Hour,
                &BTreeMap::new(),
                dt("2026-10-21T00:00:00Z"),
                &BTreeMap::from([("events-2026-10-20.jsonl".into(), ranges)]),
                &BTreeMap::new(),
                None,
                None,
            )
        };
        let initial = aggregate(vec![crate::usage_stats::EventByteRange {
            start: 0,
            end: first_end,
            file_id: None,
        }]);
        assert_eq!(initial.buckets.len(), 2);
        assert_eq!(
            initial.buckets.iter().map(|b| b.total_tokens).sum::<u64>(),
            30
        );

        let with_disabled = aggregate(vec![
            crate::usage_stats::EventByteRange {
                start: 0,
                end: first_end,
                file_id: None,
            },
            crate::usage_stats::EventByteRange {
                start: first_end,
                end: second_end,
                file_id: None,
            },
        ]);
        assert_eq!(with_disabled.buckets.len(), 1);
        assert_eq!(
            with_disabled.buckets[0].bucket_start,
            "2026-10-20T03:00:00Z"
        );
        assert_eq!(with_disabled.buckets[0].total_tokens, 15);

        let replaced = aggregate(vec![crate::usage_stats::EventByteRange {
            start: 0,
            end: 1,
            file_id: Some("deleted-file".into()),
        }]);
        assert!(
            replaced.buckets.is_empty(),
            "删除重建后旧偏移不得泄漏新文件前缀"
        );
    }

    #[test]
    fn byte_verified_events_with_behind_local_clock_join_current_window() {
        let dir = tempfile::tempdir().unwrap();
        crate::usage_stats::append_event(
            dir.path(),
            &crate::usage_stats::UsageEvent {
                deployment: Some("cn".into()),
                ts: "2026-10-20T07:00:00Z".into(),
                source: "chat".into(),
                agent: "cli".into(),
                provider_id: "cli".into(),
                model_id: "default".into(),
                prompt_tokens: None,
                completion_tokens: None,
                total_tokens: Some(15),
            },
        )
        .unwrap();
        let out = aggregate_range_with_exclusions(
            crate::usage_stats::UsageDeployment::Cn,
            dir.path(),
            dt("2026-10-20T09:00:00Z"),
            dt("2026-10-20T10:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-20T10:00:00Z"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
            Some(dt("2026-10-20T08:00:00Z")),
        );
        assert_eq!(out.buckets.len(), 1);
        assert_eq!(out.buckets[0].bucket_start, "2026-10-20T09:00:00Z");
        assert_eq!(out.buckets[0].total_tokens, 15);
    }

    #[test]
    fn byte_verified_behind_clock_event_is_found_across_utc_days() {
        let dir = tempfile::tempdir().unwrap();
        crate::usage_stats::append_event(
            dir.path(),
            &crate::usage_stats::UsageEvent {
                deployment: Some("cn".into()),
                ts: "2026-10-20T23:50:00Z".into(),
                source: "chat".into(),
                agent: "cli".into(),
                provider_id: "cli".into(),
                model_id: "default".into(),
                prompt_tokens: None,
                completion_tokens: None,
                total_tokens: Some(15),
            },
        )
        .unwrap();
        let out = aggregate_range_with_exclusions(
            crate::usage_stats::UsageDeployment::Cn,
            dir.path(),
            dt("2026-10-21T01:00:00Z"),
            dt("2026-10-21T02:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T02:00:00Z"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
            Some(dt("2026-10-21T00:10:00Z")),
        );
        assert_eq!(out.read_failures, 0);
        assert_eq!(out.buckets.len(), 1);
        assert_eq!(out.buckets[0].bucket_start, "2026-10-21T01:00:00Z");
        assert_eq!(out.buckets[0].total_tokens, 15);
        assert_eq!(
            out.new_clock_corrections["events-2026-10-20.jsonl"].len(),
            1
        );

        let repeat = aggregate_range_with_exclusions(
            crate::usage_stats::UsageDeployment::Cn,
            dir.path(),
            dt("2026-10-21T01:00:00Z"),
            dt("2026-10-21T02:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T02:00:00Z"),
            &BTreeMap::new(),
            &out.new_clock_corrections,
            None,
            Some(dt("2026-10-21T00:10:00Z")),
        );
        assert_eq!(repeat.buckets.len(), 1, "同桶重试保留首次归正结果");
        assert!(repeat.new_clock_corrections.is_empty());

        for (from, to) in [
            ("2026-10-21T02:00:00Z", "2026-10-21T03:00:00Z"),
            ("2026-10-21T03:00:00Z", "2026-10-21T04:00:00Z"),
        ] {
            let later = aggregate_range_with_exclusions(
                crate::usage_stats::UsageDeployment::Cn,
                dir.path(),
                dt(from),
                dt(to),
                UploadBucketSize::Hour,
                &BTreeMap::new(),
                dt(to),
                &BTreeMap::new(),
                &out.new_clock_corrections,
                None,
                Some(dt("2026-10-21T00:10:00Z")),
            );
            assert!(later.buckets.is_empty(), "同一事件不得在后一桶再次计数");
            assert!(later.new_clock_corrections.is_empty());
        }
    }

    #[test]
    fn no_floor_behind_event_is_found_across_utc_days_with_file_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let event = |ts: &str, total| crate::usage_stats::UsageEvent {
            deployment: Some("cn".into()),
            ts: ts.into(),
            source: "chat".into(),
            agent: "cli".into(),
            provider_id: "cli".into(),
            model_id: "default".into(),
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: Some(total),
        };
        crate::usage_stats::append_event(dir.path(), &event("2026-10-20T23:50:00Z", 10)).unwrap();
        let initial = aggregate_range_with_exclusions(
            crate::usage_stats::UsageDeployment::Cn,
            dir.path(),
            dt("2026-10-20T23:00:00Z"),
            dt("2026-10-20T23:59:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-20T23:59:00Z"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            Some(&BTreeMap::new()),
            None,
        );
        assert_eq!(initial.buckets[0].total_tokens, 10);

        crate::usage_stats::append_event(dir.path(), &event("2026-10-20T23:58:00Z", 20)).unwrap();
        let out = aggregate_range_with_exclusions(
            crate::usage_stats::UsageDeployment::Cn,
            dir.path(),
            dt("2026-10-21T01:00:00Z"),
            dt("2026-10-21T01:10:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T01:10:00Z"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            Some(&initial.observed_event_watermarks),
            None,
        );
        assert_eq!(out.read_failures, 0);
        assert_eq!(out.buckets.len(), 1, "无 floor 也要扫描跨日旧文件的新字节");
        assert_eq!(out.buckets[0].bucket_start, "2026-10-21T01:00:00Z");
        assert_eq!(
            out.buckets[0].total_tokens, 20,
            "已扫描的 23:50 前缀不得双计"
        );
        assert_eq!(
            out.new_clock_corrections["events-2026-10-20.jsonl"].len(),
            1
        );
    }

    #[test]
    fn new_behind_event_uses_watermark_without_recorrecting_uploaded_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let event = |ts: &str, total| crate::usage_stats::UsageEvent {
            deployment: Some("cn".into()),
            ts: ts.into(),
            source: "chat".into(),
            agent: "cli".into(),
            provider_id: "cli".into(),
            model_id: "default".into(),
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: Some(total),
        };
        crate::usage_stats::append_event(dir.path(), &event("2026-10-20T09:00:00Z", 10)).unwrap();
        let initial = aggregate_range_with_exclusions(
            crate::usage_stats::UsageDeployment::Cn,
            dir.path(),
            dt("2026-10-20T08:00:00Z"),
            dt("2026-10-20T10:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-20T10:00:00Z"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            Some(&BTreeMap::new()),
            Some(dt("2026-10-20T08:00:00Z")),
        );
        assert_eq!(initial.buckets[0].bucket_start, "2026-10-20T09:00:00Z");
        assert_eq!(initial.buckets[0].total_tokens, 10);

        crate::usage_stats::append_event(dir.path(), &event("2026-10-20T09:59:00Z", 15)).unwrap();
        let first = aggregate_range_with_exclusions(
            crate::usage_stats::UsageDeployment::Cn,
            dir.path(),
            dt("2026-10-20T10:00:00Z"),
            dt("2026-10-20T10:05:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-20T10:05:00Z"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            Some(&initial.observed_event_watermarks),
            Some(dt("2026-10-20T08:00:00Z")),
        );
        assert_eq!(first.buckets.len(), 1, "已上传的 09:00 前缀不得双计");
        assert_eq!(first.buckets[0].bucket_start, "2026-10-20T10:00:00Z");
        assert_eq!(first.buckets[0].total_tokens, 15);
        assert_eq!(
            first.new_clock_corrections["events-2026-10-20.jsonl"].len(),
            1
        );

        let repeat = aggregate_range_with_exclusions(
            crate::usage_stats::UsageDeployment::Cn,
            dir.path(),
            dt("2026-10-20T10:00:00Z"),
            dt("2026-10-20T10:20:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-20T10:20:00Z"),
            &BTreeMap::new(),
            &first.new_clock_corrections,
            Some(&first.observed_event_watermarks),
            Some(dt("2026-10-20T08:00:00Z")),
        );
        assert_eq!(repeat.buckets.len(), 1, "同桶重试必须保留首次归正桶");
        assert_eq!(repeat.buckets[0].total_tokens, 15);
        assert!(repeat.new_clock_corrections.is_empty());

        let later = aggregate_range_with_exclusions(
            crate::usage_stats::UsageDeployment::Cn,
            dir.path(),
            dt("2026-10-20T11:00:00Z"),
            dt("2026-10-20T11:10:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-20T11:10:00Z"),
            &BTreeMap::new(),
            &first.new_clock_corrections,
            Some(&repeat.observed_event_watermarks),
            Some(dt("2026-10-20T08:00:00Z")),
        );
        assert!(later.buckets.is_empty(), "跨桶后不得再次归正旧事件");
    }

    #[test]
    fn adding_a_missing_line_delimiter_does_not_rebucket_scanned_usage() {
        use crate::usage_stats::{append_event, UsageDeployment, UsageEvent};

        let event = |ts: &str, total| UsageEvent {
            deployment: Some("cn".into()),
            ts: ts.into(),
            source: "gateway".into(),
            agent: "codex".into(),
            provider_id: "p_example".into(),
            model_id: "test-model".into(),
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: Some(total),
        };
        for floor in [None, Some(dt("2026-10-20T09:30:00Z"))] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("events-2026-10-20.jsonl");
            let old = serde_json::to_vec(&event("2026-10-20T09:00:00Z", 10)).unwrap();
            std::fs::write(&path, &old).unwrap();
            let initial = aggregate_range_with_exclusions(
                UsageDeployment::Cn,
                dir.path(),
                dt("2026-10-20T08:00:00Z"),
                dt("2026-10-20T10:05:00Z"),
                UploadBucketSize::Hour,
                &BTreeMap::new(),
                dt("2026-10-20T10:05:00Z"),
                &BTreeMap::new(),
                &BTreeMap::new(),
                Some(&BTreeMap::new()),
                floor,
            );
            assert_eq!(initial.buckets[0].total_tokens, 10);
            assert_eq!(initial.new_clock_corrections.is_empty(), floor.is_none());

            // 追加新事件会补上旧行缺失的分隔符。
            append_event(dir.path(), &event("2026-10-20T10:10:00Z", 20)).unwrap();
            let next = aggregate_range_with_exclusions(
                UsageDeployment::Cn,
                dir.path(),
                dt("2026-10-20T11:00:00Z"),
                dt("2026-10-20T11:05:00Z"),
                UploadBucketSize::Hour,
                &BTreeMap::new(),
                dt("2026-10-20T11:05:00Z"),
                &BTreeMap::new(),
                &initial.new_clock_corrections,
                Some(&initial.observed_event_watermarks),
                floor,
            );
            assert_eq!(next.buckets.len(), 1);
            assert_eq!(next.buckets[0].total_tokens, 20);
            assert_eq!(next.buckets[0].requests, 1);
        }
    }

    #[test]
    fn behind_event_watermark_never_crosses_replaced_file_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events-2026-10-20.jsonl");
        let event = |ts: &str| {
            format!(
                r#"{{"deployment":"cn","ts":"{ts}","source":"chat","agent":"cli","provider_id":"cli","model_id":"default","total_tokens":15}}"#
            )
        };
        std::fs::write(&path, format!("{}\n", event("2026-10-20T09:00:00Z"))).unwrap();
        let initial = aggregate_range_with_exclusions(
            crate::usage_stats::UsageDeployment::Cn,
            dir.path(),
            dt("2026-10-20T08:00:00Z"),
            dt("2026-10-20T10:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-20T10:00:00Z"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            Some(&BTreeMap::new()),
            Some(dt("2026-10-20T08:00:00Z")),
        );
        let old_watermark = initial.observed_event_watermarks["events-2026-10-20.jsonl"].clone();

        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, format!("{}\n", event("2026-10-20T09:59:00Z"))).unwrap();
        let replaced = aggregate_range_with_exclusions(
            crate::usage_stats::UsageDeployment::Cn,
            dir.path(),
            dt("2026-10-20T10:00:00Z"),
            dt("2026-10-20T10:05:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-20T10:05:00Z"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            Some(&initial.observed_event_watermarks),
            Some(dt("2026-10-20T08:00:00Z")),
        );
        assert!(
            replaced.buckets.is_empty(),
            "新文件不得继承旧文件的新增字节身份"
        );
        assert!(replaced.new_clock_corrections.is_empty());
        let new_watermark = &replaced.observed_event_watermarks["events-2026-10-20.jsonl"];
        assert_ne!(new_watermark.file_id, old_watermark.file_id);

        crate::usage_stats::append_event(
            dir.path(),
            &crate::usage_stats::UsageEvent {
                deployment: Some("cn".into()),
                ts: "2026-10-20T09:58:00Z".into(),
                source: "chat".into(),
                agent: "cli".into(),
                provider_id: "cli".into(),
                model_id: "default".into(),
                prompt_tokens: None,
                completion_tokens: None,
                total_tokens: Some(20),
            },
        )
        .unwrap();
        let appended = aggregate_range_with_exclusions(
            crate::usage_stats::UsageDeployment::Cn,
            dir.path(),
            dt("2026-10-20T10:00:00Z"),
            dt("2026-10-20T10:20:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-20T10:20:00Z"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            Some(&replaced.observed_event_watermarks),
            Some(dt("2026-10-20T08:00:00Z")),
        );
        assert_eq!(appended.buckets.len(), 1);
        assert_eq!(
            appended.buckets[0].total_tokens, 20,
            "只归正新身份下追加的字节"
        );
    }

    #[test]
    fn same_size_file_replacement_isolated_by_scan_watermark_alone() {
        let dir = tempfile::tempdir().unwrap();
        let name = "events-2026-10-20.jsonl";
        let path = dir.path().join(name);
        let replacement = dir.path().join("replacement");
        let event = |tokens: u32| {
            format!(
                "{{\"deployment\":\"cn\",\"ts\":\"2026-10-20T10:00:00Z\",\"source\":\"gateway\",\"agent\":\"codex\",\"provider_id\":\"custom\",\"model_id\":\"default\",\"total_tokens\":{tokens}}}\n"
            )
        };
        let aggregate = |watermarks| {
            aggregate_range_with_exclusions(
                crate::usage_stats::UsageDeployment::Cn,
                dir.path(),
                dt("2026-10-20T10:00:00Z"),
                dt("2026-10-20T10:05:00Z"),
                UploadBucketSize::Hour,
                &BTreeMap::new(),
                dt("2026-10-20T10:05:00Z"),
                &BTreeMap::new(),
                &BTreeMap::new(),
                watermarks,
                None,
            )
        };
        std::fs::write(&path, event(90)).unwrap();
        let initial = aggregate(None);
        assert_eq!(initial.buckets[0].total_tokens, 90);

        // 先创建替换文件，确保旧新文件的身份不同，即使文件系统可立刻复用 inode。
        std::fs::write(&replacement, event(10)).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        let current = aggregate(Some(&initial.observed_event_watermarks));
        let before = &initial.observed_event_watermarks[name];
        let after = &current.observed_event_watermarks[name];
        assert_eq!(after.offset, before.offset);
        assert_ne!(after.file_id, before.file_id);
        assert!(current.buckets.is_empty());
        assert_eq!(current.replaced_event_files, [name]);
    }

    /// 合并 span 语义:落盘状态把「同 bucket_start 的相邻字节归正」合并成
    /// 一条区间后,聚合结果必须与逐条归正**完全一致**。
    ///
    /// 旧实现只认「字节区间逐字相等」的归正 ⇒ 合并后的 span 命不中任何
    /// 行 ⇒ 落后事件回到原始时间桶(要么被漏计,要么被重复计数)。
    #[test]
    fn merged_clock_correction_span_keeps_aggregation_equivalent() {
        let dir = tempfile::tempdir().unwrap();
        let event = |ts: &str, total: u32| crate::usage_stats::UsageEvent {
            deployment: Some("cn".into()),
            ts: ts.into(),
            source: "chat".into(),
            agent: "cli".into(),
            provider_id: "cli".into(),
            model_id: "default".into(),
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: Some(total),
        };
        for (ts, total) in [
            ("2026-10-20T23:50:00Z", 10),
            ("2026-10-20T23:51:00Z", 20),
            ("2026-10-20T23:52:00Z", 30),
        ] {
            crate::usage_stats::append_event(dir.path(), &event(ts, total)).unwrap();
        }
        let aggregate =
            |corrections: &BTreeMap<String, Vec<crate::usage_stats::EventClockCorrection>>| {
                aggregate_range_with_exclusions(
                    crate::usage_stats::UsageDeployment::Cn,
                    dir.path(),
                    dt("2026-10-21T01:00:00Z"),
                    dt("2026-10-21T02:00:00Z"),
                    UploadBucketSize::Hour,
                    &BTreeMap::new(),
                    dt("2026-10-21T02:00:00Z"),
                    &BTreeMap::new(),
                    corrections,
                    None,
                    Some(dt("2026-10-21T00:10:00Z")),
                )
            };
        let first = aggregate(&BTreeMap::new());
        let per_line = first
            .new_clock_corrections
            .get("events-2026-10-20.jsonl")
            .unwrap();
        assert_eq!(per_line.len(), 3, "三条连续落后事件各归正一次");
        let per_line_aggregate = aggregate(&first.new_clock_corrections);
        assert_eq!(per_line_aggregate.buckets.len(), 1);
        assert_eq!(
            per_line_aggregate.buckets[0].bucket_start,
            "2026-10-21T01:00:00Z"
        );
        assert_eq!(per_line_aggregate.buckets[0].total_tokens, 60);
        assert!(
            per_line_aggregate.new_clock_corrections.is_empty(),
            "逐条归正命中的事件不得再新增归正"
        );

        // 合并成一条 span(相邻、同 bucket_start、同 file_id)。
        let span = vec![crate::usage_stats::EventClockCorrection {
            start: per_line[0].start,
            end: per_line[per_line.len() - 1].end,
            file_id: per_line[0].file_id.clone(),
            bucket_start: per_line[0].bucket_start,
        }];
        let merged = BTreeMap::from([("events-2026-10-20.jsonl".to_string(), span)]);
        let after_merge = aggregate(&merged);
        assert_eq!(
            after_merge.buckets, per_line_aggregate.buckets,
            "合并 span 后聚合结果必须与逐条归正等价"
        );
        assert!(
            after_merge.new_clock_corrections.is_empty(),
            "合并 span 命中的事件不得再新增归正"
        );
    }

    /// 落盘状态的无损合并:同 `file_id`、同 `bucket_start` 且**字节相邻**的
    /// 归正合并成一条 span;不同桶 / 不同文件 / 不相邻(中间夹了未归正字节)
    /// 的都不合并(合并会吞掉未归正的字节 ⇒ 少计)。
    #[test]
    fn merge_clock_corrections_merges_only_adjacent_same_bucket() {
        let file_id = "file-a".to_string();
        let bucket = dt("2026-10-21T01:00:00Z");
        let other_bucket = dt("2026-10-21T02:00:00Z");
        let correction = |start: u64, end: u64, bucket_start: DateTime<Utc>| {
            crate::usage_stats::EventClockCorrection {
                start,
                end,
                file_id: file_id.clone(),
                bucket_start,
            }
        };
        // 相邻同桶 ⇒ 合并成一条。
        let merged = merge_clock_corrections(&[
            correction(0, 100, bucket),
            correction(100, 200, bucket),
            correction(200, 300, bucket),
        ]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].start, 0);
        assert_eq!(merged[0].end, 300);
        assert_eq!(merged[0].bucket_start, bucket);
        assert_eq!(merged[0].file_id, file_id);

        // 不同桶 ⇒ 不合并。
        let kept = merge_clock_corrections(&[
            correction(0, 100, bucket),
            correction(100, 200, other_bucket),
        ]);
        assert_eq!(kept.len(), 2);

        // 不相邻(中间夹了未归正的字节)⇒ 不合并。
        let kept =
            merge_clock_corrections(&[correction(0, 100, bucket), correction(150, 250, bucket)]);
        assert_eq!(kept.len(), 2);

        // 不同文件身份 ⇒ 不合并。
        let other_file = crate::usage_stats::EventClockCorrection {
            start: 100,
            end: 200,
            file_id: "file-b".to_string(),
            bucket_start: bucket,
        };
        let kept = merge_clock_corrections(&[correction(0, 100, bucket), other_file]);
        assert_eq!(kept.len(), 2);

        // 同一字节区间、不同桶(损坏状态)⇒ 原样保留,不参与合并。
        let ambiguous = crate::usage_stats::EventClockCorrection {
            start: 0,
            end: 100,
            file_id: file_id.clone(),
            bucket_start: other_bucket,
        };
        let kept = merge_clock_corrections(&[correction(0, 100, bucket), ambiguous.clone()]);
        assert_eq!(kept, vec![correction(0, 100, bucket), ambiguous]);
    }

    /// 嵌套归正区间的**覆盖判定**(台账 2026-11-11):外层 `[0,100)` 覆盖
    /// 整段、内层 `[10,20)` 落在其中时,内层**不得遮蔽**外层 —— 否则落在
    /// 外层但不在内层的行被判成「未归正」,回到原始时间桶(漏计 / 重复计)。
    ///
    /// 当前落盘合并只并**字节相邻**的同桶 span ⇒ 产不出嵌套区间(由
    /// [`merge_clock_corrections_merges_only_adjacent_same_bucket`] 锁定);
    /// 这里直接构造嵌套记录,为将来放开重叠 / 嵌套归正留边界。
    #[test]
    fn nested_clock_correction_spans_do_not_shadow_outer_covering_span() {
        let file_id = "file-a".to_string();
        let outer_bucket = dt("2026-10-21T01:00:00Z");
        let inner_bucket = dt("2026-10-21T02:00:00Z");
        let outer = crate::usage_stats::EventClockCorrection {
            start: 0,
            end: 100,
            file_id: file_id.clone(),
            bucket_start: outer_bucket,
        };
        let inner = crate::usage_stats::EventClockCorrection {
            start: 10,
            end: 20,
            file_id: file_id.clone(),
            bucket_start: inner_bucket,
        };
        let corrections = vec![outer, inner];
        let index = ClockCorrectionsIndex::new(&corrections);

        // 精确命中内层区间 ⇒ 仍取内层(「首个精确匹配」语义不变)。
        assert_eq!(
            index
                .lookup(&corrections, &file_id, 10, 20)
                .map(|correction| correction.bucket_start),
            Some(inner_bucket),
            "内层区间本身仍归内层桶"
        );
        // 落在外层、不在内层 ⇒ 必须命中外层(内层不得遮蔽)。
        for (start, end) in [(0, 100), (0, 10), (30, 40), (21, 99)] {
            assert_eq!(
                index
                    .lookup(&corrections, &file_id, start, end)
                    .map(|correction| correction.bucket_start),
                Some(outer_bucket),
                "外层 span 必须覆盖 {start}..{end}"
            );
        }
        // 外层之外 ⇒ 未命中(不得命中任何一条)。
        assert!(index.lookup(&corrections, &file_id, 100, 120).is_none());
        // 另一文件身份 ⇒ 未命中。
        assert!(index.lookup(&corrections, "file-b", 30, 40).is_none());
    }

    // ── 契约夹具(spec §9.1 / §9.2) ──────────────────────────────────────

    #[test]
    fn minor_cloud_aggregation_excludes_other_deployments_and_local() {
        let dir = tempfile::tempdir().unwrap();
        let lines: Vec<String> = [None, Some("cn"), Some("intl"), Some("local"), Some("unknown")]
            .into_iter().map(|deployment| {
                let mut ev = serde_json::json!({"ts":"2026-10-20T01:00:00Z", "source":"chat", "agent":"cli", "provider_id":"cli", "model_id":"test", "total_tokens":10});
                if let Some(tag) = deployment { ev["deployment"] = serde_json::json!(tag); }
                ev.to_string()
            }).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        write_lines(dir.path(), "2026-10-20", &refs);
        for deployment in [
            crate::usage_stats::UsageDeployment::Cn,
            crate::usage_stats::UsageDeployment::Intl,
        ] {
            let out = aggregate_range(
                deployment,
                dir.path(),
                dt("2026-10-20T00:00:00Z"),
                dt("2026-10-21T00:00:00Z"),
                UploadBucketSize::Hour,
                &BTreeMap::new(),
                dt("2026-10-21T00:00:00Z"),
            );
            assert_eq!(out.buckets.iter().map(|b| b.total_tokens).sum::<u64>(), 20);
        }
        let day = chrono::NaiveDate::from_ymd_opt(2026, 10, 20).unwrap();
        let local = crate::usage_stats::query_range(dir.path(), day, day);
        assert_eq!(local.iter().map(|row| row.total_tokens).sum::<u64>(), 50);
    }

    #[test]
    fn contract_fixture_aggregates_hour_buckets() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10,"completion_tokens":5,"total_tokens":15}"#,
                r#"{"ts":"2026-10-20T02:10:00+00:00","source":"gateway","agent":"claude-code","provider_id":"p_aaaa1111","model_id":"deepseek-v4-pro","prompt_tokens":20,"completion_tokens":8,"total_tokens":0}"#,
                r#"{"ts":"2026-10-20T02:40:00+00:00","source":"gateway","agent":"claude-code","provider_id":"p_aaaa1111","model_id":"deepseek-v4-pro","prompt_tokens":7}"#,
            ],
        );
        let presets = BTreeMap::from([("p_aaaa1111".into(), Some("deepseek".into()))]);
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &presets,
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.buckets.len(), 2);
        assert_eq!(out.buckets[1].provider_key, "preset:deepseek");
        assert_eq!(out.buckets[1].total_tokens, 35);
        assert_eq!(out.buckets[1].requests, 2);
    }

    #[test]
    fn contract_fixture_bucket_fields_match_spec() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10,"completion_tokens":5,"total_tokens":15}"#,
                r#"{"ts":"2026-10-20T02:10:00+00:00","source":"gateway","agent":"claude-code","provider_id":"p_aaaa1111","model_id":"deepseek-v4-pro","prompt_tokens":20,"completion_tokens":8,"total_tokens":0}"#,
                r#"{"ts":"2026-10-20T02:40:00+00:00","source":"gateway","agent":"claude-code","provider_id":"p_aaaa1111","model_id":"deepseek-v4-pro","prompt_tokens":7}"#,
            ],
        );
        let presets = BTreeMap::from([("p_aaaa1111".into(), Some("deepseek".into()))]);
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &presets,
            dt("2026-10-21T00:00:00Z"),
        );
        let b0 = &out.buckets[0];
        assert_eq!(b0.bucket_start, "2026-10-20T01:00:00Z");
        assert_eq!(b0.bucket_size, UploadBucketSize::Hour);
        assert_eq!(b0.source, "chat");
        assert_eq!(b0.agent_key, "chat");
        assert_eq!(b0.provider_key, "builtin");
        assert_eq!(b0.model_key, "default");
        assert_eq!(b0.prompt_tokens, 10);
        assert_eq!(b0.completion_tokens, 5);
        assert_eq!(b0.total_tokens, 15);
        assert_eq!(b0.requests, 1);

        let b1 = &out.buckets[1];
        assert_eq!(b1.bucket_start, "2026-10-20T02:00:00Z");
        assert_eq!(b1.source, "gateway");
        assert_eq!(b1.agent_key, "claude-code");
        assert_eq!(b1.provider_key, "preset:deepseek");
        assert_eq!(b1.model_key, "deepseek-v4-pro");
        assert_eq!(b1.prompt_tokens, 27);
        assert_eq!(b1.completion_tokens, 8);
        assert_eq!(b1.total_tokens, 35);
        assert_eq!(b1.requests, 2);

        // spec §9.3:整窗 total 50 / requests 3。
        assert_eq!(out.buckets.iter().map(|b| b.total_tokens).sum::<u64>(), 50);
        assert_eq!(out.buckets.iter().map(|b| b.requests).sum::<u64>(), 3);
        assert_eq!(out.skipped_bad_lines, 0);
        assert_eq!(out.skipped_future_events, 0);
    }

    // ── provider 隐私边界(spec §2.4) ────────────────────────────────────

    #[test]
    fn provider_id_never_leaks_and_unknown_shapes_fail_closed() {
        let empty = BTreeMap::new();
        assert_eq!(provider_key("p_aaaa1111", &empty), "custom");
        assert_eq!(provider_key("builtin", &empty), "builtin");
        assert_eq!(provider_key("cli", &empty), "cli");
        assert_eq!(provider_key("https://secret.example", &empty), "custom");
        let bad = BTreeMap::from([("p_aaaa1111".into(), Some("Bad Preset".into()))]);
        assert_eq!(provider_key("p_aaaa1111", &bad), "custom");
    }

    #[test]
    fn provider_key_only_accepts_four_shapes() {
        let presets = presets_of(&[("p_aaaa1111", Some("deepseek"))]);
        // 合法 preset 形态。
        assert_eq!(provider_key("p_aaaa1111", &presets), "preset:deepseek");
        assert_eq!(provider_key("custom", &presets), "custom");
        // `p_` 形态按整串判定:多一位 / 少一位 / 大写 hex / 前后有字符
        // 一律不当作本地 provider id(且绝不能原样上传)。
        assert_eq!(provider_key("p_aaaa111", &presets), "custom");
        assert_eq!(provider_key("p_aaaa11111", &presets), "custom");
        assert_eq!(provider_key("p_AAAA1111", &presets), "custom");
        assert_eq!(provider_key("xp_aaaa1111", &presets), "custom");
        assert_eq!(provider_key("p_aaaa1111x", &presets), "custom");
        assert_eq!(provider_key("", &presets), "custom");
        assert_eq!(provider_key("my-provider", &presets), "custom");
        // preset_id 缺失 → custom。
        let no_preset = presets_of(&[("p_aaaa1111", None)]);
        assert_eq!(provider_key("p_aaaa1111", &no_preset), "custom");
    }

    #[test]
    fn preset_id_must_match_server_charset() {
        let presets = presets_of(&[
            ("p_00000001", Some("ok.v1_x-2")),
            ("p_00000002", Some("-leading")),
            ("p_00000003", Some("Upper")),
            ("p_00000004", Some("")),
        ]);
        assert_eq!(provider_key("p_00000001", &presets), "preset:ok.v1_x-2");
        assert_eq!(provider_key("p_00000002", &presets), "custom");
        assert_eq!(provider_key("p_00000003", &presets), "custom");
        assert_eq!(provider_key("p_00000004", &presets), "custom");
    }

    #[test]
    fn aggregated_bucket_never_contains_raw_provider_id() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"p_aaaa1111","model_id":"m1","prompt_tokens":1}"#,
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"https://secret.example","model_id":"m1","prompt_tokens":1}"#,
            ],
        );
        let presets = presets_of(&[("p_aaaa1111", None)]);
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &presets,
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.buckets.len(), 1);
        assert_eq!(out.buckets[0].provider_key, "custom");
        let json = serde_json::to_string(&out.buckets[0]).unwrap();
        assert!(!json.contains("p_aaaa1111"), "桶里不得出现原始 provider id");
        assert!(!json.contains("secret.example"), "桶里不得出现 base_url");
    }

    // ── model 归一化(spec §2.4) ──────────────────────────────────────────

    #[test]
    fn model_key_normalizes_empty_long_and_control_chars() {
        let t = tempfile::tempdir().unwrap();
        let long = "m".repeat(201);
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"","prompt_tokens":1}"#,
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"   ","prompt_tokens":1}"#,
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"ok-model","prompt_tokens":1}"#,
            ],
        );
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.buckets.len(), 2, "空 model 与合法 model 分两桶");
        assert_eq!(model_key_of(&out, 0), "default");
        assert_eq!(model_key_of(&out, 1), "ok-model");

        // 超长(201 字符)与含控制字符 → default。
        let t2 = tempfile::tempdir().unwrap();
        write_lines(
            t2.path(),
            "2026-10-20",
            &[
                &format!(
                    r#"{{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"{long}","prompt_tokens":1}}"#
                ),
                r#"{"ts":"2026-10-20T02:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"bad\u0007model","prompt_tokens":1}"#,
            ],
        );
        let out2 = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t2.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out2.buckets.len(), 2);
        assert_eq!(model_key_of(&out2, 0), "default");
        assert_eq!(model_key_of(&out2, 1), "default");
    }

    #[test]
    fn model_key_keeps_case_and_unicode_and_200_chars() {
        let t = tempfile::tempdir().unwrap();
        let exact200 = "m".repeat(200);
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"DeepSeek-V4/Pro","prompt_tokens":1}"#,
                r#"{"ts":"2026-10-20T02:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"中文模型名","prompt_tokens":1}"#,
                &format!(
                    r#"{{"ts":"2026-10-20T03:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"{exact200}","prompt_tokens":1}}"#
                ),
            ],
        );
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.buckets.len(), 3);
        assert_eq!(model_key_of(&out, 0), "DeepSeek-V4/Pro");
        assert_eq!(model_key_of(&out, 1), "中文模型名");
        assert_eq!(model_key_of(&out, 2), exact200);
    }

    // ── 解析宽容度(spec §2.2 向前兼容) ──────────────────────────────────

    #[test]
    fn unknown_fields_and_null_tokens_are_readable() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":null,"completion_tokens":null,"total_tokens":null,"cache_read_tokens":42,"future_field":{"a":1}}"#,
            ],
        );
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.skipped_bad_lines, 0);
        assert_eq!(out.buckets.len(), 1);
        assert_eq!(out.buckets[0].requests, 1);
        assert_eq!(out.buckets[0].prompt_tokens, 0);
        assert_eq!(out.buckets[0].total_tokens, 0);
    }

    /// token 字段**整个缺失**(不是 null)⇒ 仍必须被当成一条有效事件
    /// 计入请求数,token 数按 0 计。
    ///
    /// 契约回归:老版本 / 第三方写入的事件可能根本没有这几个字段 —— 缺失
    /// 与 null 一样是「未知」,不得把整条事件当坏行丢掉(否则那一次请求
    /// 在云端就凭空消失了)。
    #[test]
    fn missing_token_fields_are_counted_as_a_request_with_zero_tokens() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default"}"#,
            ],
        );
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.skipped_bad_lines, 0, "字段缺失不得算坏行");
        assert_eq!(out.buckets.len(), 1);
        assert_eq!(out.buckets[0].requests, 1, "字段缺失仍算一次请求");
        assert_eq!(out.buckets[0].prompt_tokens, 0);
        assert_eq!(out.buckets[0].completion_tokens, 0);
        assert_eq!(out.buckets[0].total_tokens, 0);
    }

    #[test]
    fn rfc3339_fraction_digits_are_tolerated() {
        let t = tempfile::tempdir().unwrap();
        let lines: Vec<String> = [
            "2026-10-20T01:00:00+00:00",
            "2026-10-20T01:00:00.123+00:00",
            "2026-10-20T01:00:00.123456+00:00",
            "2026-10-20T01:00:00.123456789+00:00",
        ]
        .iter()
        .map(|ts| {
            format!(
                r#"{{"ts":"{ts}","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":1}}"#
            )
        })
        .collect();
        let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        write_lines(t.path(), "2026-10-20", &refs);
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.skipped_bad_lines, 0);
        assert_eq!(out.buckets.len(), 1);
        assert_eq!(out.buckets[0].requests, 4);
    }

    // ── 坏行 / 缺文件(spec §2.1) ────────────────────────────────────────

    #[test]
    fn invalid_source_or_agent_is_skipped_and_only_counted() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10}"#,
                r#"{"ts":"2026-10-20T01:30:00+00:00","source":"weird","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10}"#,
                r#"{"ts":"2026-10-20T01:40:00+00:00","source":"chat","agent":"bad agent!","provider_id":"builtin","model_id":"default","prompt_tokens":10}"#,
            ],
        );
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.skipped_bad_lines, 2, "非法 source / agent 只计数");
        assert_eq!(out.buckets.len(), 1);
        assert_eq!(out.buckets[0].requests, 1);
        assert_eq!(out.buckets[0].total_tokens, 10);
    }

    #[test]
    fn seen_provider_ids_only_include_contributing_events() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"p_aaaa1111","model_id":"default","prompt_tokens":10}"#,
                r#"{"ts":"2026-10-20T01:10:00+00:00","source":"chat","agent":"chat","provider_id":"","model_id":"default","prompt_tokens":1}"#,
                r#"{"ts":"2026-10-20T01:20:00+00:00","source":"weird","agent":"chat","provider_id":"p_invalid","model_id":"default","prompt_tokens":1}"#,
                r#"{"ts":"2026-10-21T00:00:00+00:00","source":"chat","agent":"chat","provider_id":"p_outside","model_id":"default","prompt_tokens":1}"#,
            ],
        );
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert!(out.seen_provider_ids.contains("p_aaaa1111"));
        assert!(!out.seen_provider_ids.contains("p_invalid"));
        assert!(!out.seen_provider_ids.contains("p_outside"));
        assert!(!out.seen_provider_ids.contains(""));
    }

    // ── 归一化兜底计数(契约 §2.4「本地记 warn」的数据源)────────────────

    #[test]
    fn normalization_predicates_classify_fallback_cases() {
        // provider:字面直通与「p_ 形状但无 preset ⇒ custom」都是**正常**
        // 路径,不算兜底;自由文本(疑似误填的 base_url)才算。
        assert!(!provider_id_is_unknown("builtin"));
        assert!(!provider_id_is_unknown("cli"));
        assert!(!provider_id_is_unknown("custom"));
        assert!(!provider_id_is_unknown("p_aaaa1111"));
        assert!(provider_id_is_unknown("https://evil.example"));
        assert!(provider_id_is_unknown("p_tooshort"));
        assert!(provider_id_is_unknown(""));

        // model:trim 后空 / 超 200 字符 / 含控制字符 ⇒ default。
        assert!(!model_id_needs_default("deepseek-v4-pro"));
        assert!(model_id_needs_default(""));
        assert!(model_id_needs_default("   "));
        assert!(model_id_needs_default(&"m".repeat(201)));
        assert!(!model_id_needs_default(&"m".repeat(200)));
        assert!(model_id_needs_default("bad\nmodel"));
    }

    #[test]
    fn aggregation_counts_normalization_fallbacks() {
        let t = tempfile::tempdir().unwrap();
        // 超长 model id(201 字符)⇒ `default` + 计数。
        let long_model_line = format!(
            r#"{{"ts":"2026-10-20T02:20:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"{}","prompt_tokens":1,"completion_tokens":1}}"#,
            "m".repeat(201)
        );
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                // 正常行:不计数。
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10,"completion_tokens":5}"#,
                // 未知 provider(自由文本)⇒ `custom` + 计数。
                r#"{"ts":"2026-10-20T01:10:00+00:00","source":"chat","agent":"chat","provider_id":"https://evil.example","model_id":"ok","prompt_tokens":1,"completion_tokens":1}"#,
                &long_model_line,
            ],
        );
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.normalized_providers, 1, "未知 provider id 必须计数");
        assert_eq!(out.normalized_models, 1, "超长 model id 必须计数");
        assert_eq!(out.buckets.len(), 3, "兜底不丢桶(归一化后照常聚合)");
    }

    #[test]
    fn missing_directory_is_empty_not_an_error() {
        let t = tempfile::tempdir().unwrap();
        let missing = t.path().join("usage");
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            &missing,
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert!(out.buckets.is_empty());
        assert_eq!(out.skipped_bad_lines, 0);
        assert_eq!(out.skipped_future_events, 0);
    }

    #[test]
    fn corrupt_and_half_lines_are_skipped_and_counted() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10}"#,
                "not json at all",
                r#"{"ts":"2026-10-20T02:00:00+00:00","source":"chat","agent":"chat""#,
            ],
        );
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.skipped_bad_lines, 2, "坏行 / 半行跳过并计数");
        assert_eq!(out.buckets.len(), 1);
        assert_eq!(out.buckets[0].requests, 1);
    }

    /// 单行非法 UTF-8 只丢**那一行**:整块 `read_to_string` 会因为一个
    /// 非法字节丢掉整天数据(逐行容错纪律,同 `memory::store::read_jsonl`)。
    #[test]
    fn invalid_utf8_line_only_skips_that_line() {
        let t = tempfile::tempdir().unwrap();
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(
            br#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10}"#,
        );
        bytes.push(b'\n');
        bytes.extend_from_slice(
            b"{\"ts\":\"2026-10-20T01:30:00+00:00\",\"source\":\"chat\",\"agent\":\"chat\",\"provider_id\":\"builtin\",\"model_id\":\"default\",\"prompt_tokens\":\xff}",
        );
        bytes.push(b'\n');
        bytes.extend_from_slice(
            br#"{"ts":"2026-10-20T02:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":20}"#,
        );
        bytes.push(b'\n');
        std::fs::write(t.path().join("events-2026-10-20.jsonl"), bytes).unwrap();
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.skipped_bad_lines, 1, "非法 UTF-8 只丢那一行");
        assert_eq!(out.buckets.len(), 2, "坏行不得带走整天数据");
        assert_eq!(out.buckets[0].requests, 1);
        assert_eq!(out.buckets[1].requests, 1);
        assert_eq!(out.buckets.iter().map(|b| b.total_tokens).sum::<u64>(), 30);
    }

    /// 非 NotFound 的读错误不得静默丢掉整天:计入**文件级**失败计数
    /// (调用方据此让本轮整体失败,而不是当成成功推进游标)。
    ///
    /// 用「日文件路径被目录占住」制造必然的读失败:Unix 上 open 成功
    /// 但读报 EISDIR,Windows 上 open 直接失败 —— 两种都走「读错误」
    /// 分支,都不得 panic、不得静默。
    #[test]
    fn unreadable_day_file_is_counted_as_read_failure_not_bad_line() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("events-2026-10-20.jsonl")).unwrap();
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert!(out.buckets.is_empty());
        assert_eq!(
            out.read_failures, 1,
            "文件级读失败必须单独计数(不得混进坏行): {:?}",
            out
        );
        assert_eq!(out.skipped_bad_lines, 0, "文件级读失败不是坏行: {:?}", out);
    }

    /// 半开窗口的排他上界所在日不是候选文件:即使该路径读失败,也不得
    /// 影响窗口内事件聚合。
    #[test]
    fn exclusive_to_day_file_is_not_read() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10}"#,
            ],
        );
        std::fs::create_dir(t.path().join("events-2026-10-21.jsonl")).unwrap();
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.read_failures, 0, "不得读取排他上界所在日: {out:?}");
        assert_eq!(out.buckets.len(), 1);
        assert_eq!(out.buckets[0].total_tokens, 10);
    }

    /// 超限行只计一个坏行;丢弃其剩余字节后,后续合法事件仍须入桶。
    #[test]
    fn oversized_line_is_skipped_without_read_failure() {
        for payload_bytes in [1024 * 1024, 1024 * 1024 + 1] {
            let t = tempfile::tempdir().unwrap();
            let mut bytes = vec![b'x'; payload_bytes];
            bytes.push(b'\n');
            bytes.extend_from_slice(
                br#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10}"#,
            );
            bytes.push(b'\n');
            std::fs::write(t.path().join("events-2026-10-20.jsonl"), bytes).unwrap();
            let out = aggregate_range(
                crate::usage_stats::UsageDeployment::Cn,
                t.path(),
                dt("2026-10-20T00:00:00Z"),
                dt("2026-10-21T00:00:00Z"),
                UploadBucketSize::Hour,
                &BTreeMap::new(),
                dt("2026-10-21T00:00:00Z"),
            );
            assert_eq!(out.skipped_bad_lines, 1);
            assert_eq!(out.read_failures, 0);
            assert_eq!(out.buckets.len(), 1, "损坏正文长度 {payload_bytes}");
            assert_eq!(out.buckets[0].total_tokens, 10);
        }
    }

    /// 可跳过的坏行**不得**被算成文件级失败(两者语义不同:坏行照常
    /// 上传其余桶,文件级失败让整轮失败)。
    #[test]
    fn bad_lines_are_not_read_failures() {
        let t = tempfile::tempdir().unwrap();
        write_lines(t.path(), "2026-10-20", &["not json at all"]);
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.skipped_bad_lines, 1);
        assert_eq!(out.read_failures, 0, "坏行不是文件级失败");
    }

    // ── 有效 total(spec §2.5) ───────────────────────────────────────────

    #[test]
    fn total_zero_and_missing_fall_back_to_prompt_plus_completion() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":20,"completion_tokens":8,"total_tokens":0}"#,
                r#"{"ts":"2026-10-20T01:30:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":7}"#,
            ],
        );
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.buckets.len(), 1);
        assert_eq!(out.buckets[0].prompt_tokens, 27);
        assert_eq!(out.buckets[0].completion_tokens, 8);
        assert_eq!(out.buckets[0].total_tokens, 35, "0 与缺失都按 p+c 兜底");
        assert_eq!(out.buckets[0].requests, 2);
    }

    #[test]
    fn upstream_total_is_kept_when_positive() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10,"completion_tokens":5,"total_tokens":99}"#,
            ],
        );
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.buckets[0].total_tokens, 99);
    }

    // ── 桶边界 ───────────────────────────────────────────────────────────

    #[test]
    fn hour_and_day_buckets_align_to_utc() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T02:10:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10}"#,
            ],
        );
        let hour = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(hour.buckets[0].bucket_start, "2026-10-20T02:00:00Z");
        let day = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Day,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(day.buckets[0].bucket_start, "2026-10-20T00:00:00Z");
        assert_eq!(day.buckets[0].bucket_size, UploadBucketSize::Day);
    }

    #[test]
    fn bucket_size_floor_and_ceil_use_utc_boundaries() {
        let t = dt("2026-10-20T02:10:00Z");
        assert_eq!(UploadBucketSize::Hour.floor(t), dt("2026-10-20T02:00:00Z"));
        assert_eq!(UploadBucketSize::Hour.ceil(t), dt("2026-10-20T03:00:00Z"));
        assert_eq!(UploadBucketSize::Day.floor(t), dt("2026-10-20T00:00:00Z"));
        assert_eq!(UploadBucketSize::Day.ceil(t), dt("2026-10-21T00:00:00Z"));
        assert_eq!(UploadBucketSize::Hour.duration().num_seconds(), 3600);
        assert_eq!(UploadBucketSize::Day.duration().num_seconds(), 86400);
        // ceil = ts 所在桶的**排他结束边界**(恒 > ts):对齐时刻也返回
        // 下一个边界,否则当前桶会整桶漏传(当前桶必须每次拿到完整
        // 累计值 —— spec §3.1)。
        assert_eq!(
            UploadBucketSize::Hour.ceil(dt("2026-10-20T02:00:00Z")),
            dt("2026-10-20T03:00:00Z")
        );
        assert_eq!(
            UploadBucketSize::Day.ceil(dt("2026-10-20T00:00:00Z")),
            dt("2026-10-21T00:00:00Z")
        );
    }

    /// `ceil` 与契约 §3.4 的 `ceil_to_bucket`(「不早于 t 的下一边界」)
    /// 语义对比,这里把差异钉死:
    /// - `floor` = date_trunc(桶起点)—— 只在 t **恰好对齐**时等于 §3.4
    ///   的 `ceil_to_bucket`(非对齐时 §3.4 落在桶的结束边界);
    /// - `ceil` = 桶的排他结束边界 —— **非对齐**时与 §3.4 相同,
    ///   **对齐**时比 §3.4(返回 t 自身)晚一个桶。
    ///
    /// 保留 `ceil` 的现行行为:Task 2 的 `cursor = ceil(now)` 靠它防止
    /// 关闭期间的事件被补传。
    #[test]
    fn ceil_returns_next_boundary_even_at_aligned_points() {
        // 对齐点:floor 返回自身,ceil 返回下一个边界。
        assert_eq!(
            UploadBucketSize::Hour.floor(dt("2026-10-20T01:00:00Z")),
            dt("2026-10-20T01:00:00Z")
        );
        assert_eq!(
            UploadBucketSize::Hour.ceil(dt("2026-10-20T01:00:00Z")),
            dt("2026-10-20T02:00:00Z")
        );
        // 跨日边界。
        assert_eq!(
            UploadBucketSize::Hour.ceil(dt("2026-10-20T23:00:00Z")),
            dt("2026-10-21T00:00:00Z")
        );
        assert_eq!(
            UploadBucketSize::Day.floor(dt("2026-10-20T00:00:00Z")),
            dt("2026-10-20T00:00:00Z")
        );
        assert_eq!(
            UploadBucketSize::Day.ceil(dt("2026-10-20T00:00:00Z")),
            dt("2026-10-21T00:00:00Z")
        );
        // 非对齐点:同样落到下一个边界。
        assert_eq!(
            UploadBucketSize::Hour.ceil(dt("2026-10-20T01:00:01Z")),
            dt("2026-10-20T02:00:00Z")
        );
        assert_eq!(
            UploadBucketSize::Day.ceil(dt("2026-10-20T00:00:01Z")),
            dt("2026-10-21T00:00:00Z")
        );
    }

    #[test]
    fn to_is_exclusive() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10}"#,
                r#"{"ts":"2026-10-20T02:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10}"#,
            ],
        );
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-20T02:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.buckets.len(), 1, "to 排他:ts == to 的事件不进桶");
        assert_eq!(out.buckets[0].requests, 1);
    }

    #[test]
    fn events_beyond_server_now_plus_one_hour_are_skipped() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10}"#,
                r#"{"ts":"2026-10-20T02:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10}"#,
                r#"{"ts":"2026-10-20T02:00:01+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10}"#,
            ],
        );
        // server_now = 01:00:00 → 上界 = 02:00:00(含);02:00:01 超界。
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-20T01:00:00Z"),
        );
        assert_eq!(out.skipped_future_events, 1);
        assert_eq!(out.buckets.len(), 2, "恰好等于上界的事件仍进桶");
        assert_eq!(out.buckets[1].requests, 1);
    }

    #[test]
    fn aggregation_order_is_deterministic() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T03:00:00+00:00","source":"gateway","agent":"claude-code","provider_id":"builtin","model_id":"m","prompt_tokens":1}"#,
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"m","prompt_tokens":1}"#,
                r#"{"ts":"2026-10-20T02:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"a","prompt_tokens":1}"#,
            ],
        );
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.buckets.len(), 3);
        assert_eq!(out.buckets[0].bucket_start, "2026-10-20T01:00:00Z");
        assert_eq!(out.buckets[1].bucket_start, "2026-10-20T02:00:00Z");
        assert_eq!(out.buckets[2].bucket_start, "2026-10-20T03:00:00Z");
        assert_eq!(out.buckets[1].model_key, "a");
        assert_eq!(out.buckets[2].source, "gateway");
    }

    // ── 累计值 / 分批 ────────────────────────────────────────────────────

    #[test]
    fn repeated_aggregation_returns_cumulative_not_delta() {
        let t = tempfile::tempdir().unwrap();
        let presets = BTreeMap::new();
        let read = || {
            aggregate_range(
                crate::usage_stats::UsageDeployment::Cn,
                t.path(),
                dt("2026-10-20T01:00:00Z"),
                dt("2026-10-20T02:00:00Z"),
                UploadBucketSize::Hour,
                &presets,
                dt("2026-10-20T02:00:00Z"),
            )
        };
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:10:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":2,"completion_tokens":3}"#,
            ],
        );
        assert_eq!(read().buckets[0].requests, 1);
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(t.path().join("events-2026-10-20.jsonl"))
            .unwrap();
        std::io::Write::write_all(
            &mut f,
            br#"{"ts":"2026-10-20T01:20:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":4,"completion_tokens":5}
"#,
        )
        .unwrap();
        let second = read();
        assert_eq!(second.buckets[0].requests, 2);
        assert_eq!(second.buckets[0].total_tokens, 14);
    }

    fn many_long_model_buckets() -> Vec<UploadBucket> {
        (0..600)
            .map(|i| UploadBucket {
                bucket_start: "2026-10-20T01:00:00Z".into(),
                bucket_size: UploadBucketSize::Hour,
                source: "chat".into(),
                agent_key: "chat".into(),
                provider_key: "custom".into(),
                model_key: format!("{i}-{}", "m".repeat(200)),
                prompt_tokens: 1,
                completion_tokens: 1,
                total_tokens: 2,
                requests: 1,
            })
            .collect()
    }

    #[test]
    fn batches_respect_count_and_serialized_byte_limits() {
        let batches = batches("d_aaaa1111", many_long_model_buckets(), None);
        assert!(batches.len() > 1);
        for b in &batches {
            assert!(!b.buckets.is_empty() && b.buckets.len() <= 500);
            assert!(serde_json::to_vec(b).unwrap().len() <= MAX_BATCH_BODY_BYTES);
            assert!(b.device_id.starts_with("d_"));
            assert!(b.batch_id.len() <= 64);
        }
        // 所有桶都进了某一批(不丢桶)。
        assert_eq!(batches.iter().map(|b| b.buckets.len()).sum::<usize>(), 600);
    }

    #[test]
    fn batch_envelope_carries_schema_version_device_and_batch_id() {
        let b = UploadBatch::new("d_aaaa1111", many_long_model_buckets()[..1].to_vec(), None);
        assert_eq!(b.schema_version, 1);
        assert_eq!(b.device_id, "d_aaaa1111");
        assert!(!b.batch_id.is_empty() && b.batch_id.len() <= 64);
        assert!(
            b.batch_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "batch_id 只允许 [A-Za-z0-9_-]"
        );
        let value = serde_json::to_value(&b).unwrap();
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["device_id"], "d_aaaa1111");
        assert!(value.get("backfill").is_none(), "非回填不带 backfill");
        assert!(value.get("max_days").is_none(), "非回填不带 max_days");
        assert_eq!(value["buckets"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn backfill_batch_carries_backfill_flag_and_max_days() {
        let out = batches(
            "d_aaaa1111",
            many_long_model_buckets()[..3].to_vec(),
            Some(30),
        );
        assert_eq!(out.len(), 1);
        let value = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(value["backfill"], true);
        assert_eq!(value["max_days"], 30);
    }

    #[test]
    fn batches_never_repeat_a_bucket_key() {
        let t = tempfile::tempdir().unwrap();
        write_lines(
            t.path(),
            "2026-10-20",
            &[
                r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":10}"#,
                r#"{"ts":"2026-10-20T01:30:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":20}"#,
            ],
        );
        let out = aggregate_range(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
        );
        assert_eq!(out.buckets.len(), 1, "同键事件合并成一个桶");
        let batches = batches("d_aaaa1111", out.buckets, None);
        let mut keys = std::collections::BTreeSet::new();
        for b in &batches {
            for bucket in &b.buckets {
                let key = format!(
                    "{}|{}|{}|{}|{}|{}",
                    bucket.bucket_start,
                    bucket.bucket_size.as_str(),
                    bucket.source,
                    bucket.agent_key,
                    bucket.provider_key,
                    bucket.model_key
                );
                assert!(keys.insert(key), "同一请求内不得出现重复桶 key");
            }
        }
    }

    #[test]
    fn batches_preserve_input_order_after_merging() {
        let mut buckets = many_long_model_buckets()[..2].to_vec();
        buckets[0].bucket_start = "2026-10-20T02:00:00Z".into();
        buckets[1].bucket_start = "2026-10-20T01:00:00Z".into();
        let out = batches("d_aaaa1111", buckets, Some(30));
        assert_eq!(out[0].buckets[0].bucket_start, "2026-10-20T02:00:00Z");
        assert_eq!(out[0].buckets[1].bucket_start, "2026-10-20T01:00:00Z");
    }

    #[test]
    fn empty_bucket_list_produces_no_batches() {
        assert!(batches("d_aaaa1111", Vec::new(), None).is_empty());
    }

    /// 分批的体积核算必须与 serde_json 的真实输出一致(否则要么提前
    /// 封批浪费额度,要么漏判超限)。n=1/2/3 覆盖桶之间的逗号分隔符。
    #[test]
    fn envelope_size_accounting_matches_actual_serialization() {
        let buckets = many_long_model_buckets()[..3].to_vec();
        for backfill in [None, Some(30u32)] {
            for n in 1..=buckets.len() {
                let batch = UploadBatch::new("d_aaaa1111", buckets[..n].to_vec(), backfill);
                let actual = serde_json::to_vec(&batch).unwrap().len();
                let expected = envelope_prefix_len("d_aaaa1111")
                    + envelope_suffix_len(backfill)
                    + buckets[..n]
                        .iter()
                        .map(|b| serde_json::to_vec(b).unwrap().len())
                        .sum::<usize>()
                    + (n - 1); // 桶之间的逗号
                assert_eq!(actual, expected, "backfill={backfill:?} n={n}");
            }
        }
    }

    /// 同键桶合并:服务端对同请求内重复桶 key 整批 400,客户端先合并。
    #[test]
    fn batches_merge_duplicate_bucket_keys() {
        let a = many_long_model_buckets()[..1].to_vec().remove(0);
        let mut b = a.clone();
        b.prompt_tokens = 3;
        b.completion_tokens = 4;
        b.total_tokens = 7;
        b.requests = 2;
        let out = batches("d_aaaa1111", vec![a, b], None);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].buckets.len(), 1);
        assert_eq!(out[0].buckets[0].prompt_tokens, 4);
        assert_eq!(out[0].buckets[0].completion_tokens, 5);
        assert_eq!(out[0].buckets[0].total_tokens, 9);
        assert_eq!(out[0].buckets[0].requests, 3);
    }

    /// 压力:2000 个最长模型名的桶 —— 每批都必须同时满足「≤500 桶」
    /// 与「实际 body ≤256 KiB」,且一个桶都不能丢。
    #[test]
    fn large_batch_set_is_split_within_both_limits() {
        let buckets: Vec<UploadBucket> = (0..2000)
            .map(|i| UploadBucket {
                bucket_start: "2026-10-20T01:00:00Z".into(),
                bucket_size: UploadBucketSize::Hour,
                source: "gateway".into(),
                agent_key: "claude-code".into(),
                provider_key: "preset:deepseek".into(),
                model_key: format!("{i}-{}", "m".repeat(200)),
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                requests: 1,
            })
            .collect();
        let out = batches("d_aaaa1111", buckets, Some(30));
        assert!(out.len() > 1);
        assert_eq!(out.iter().map(|b| b.buckets.len()).sum::<usize>(), 2000);
        for b in &out {
            assert!(!b.buckets.is_empty());
            assert!(b.buckets.len() <= MAX_BATCH_BUCKETS);
            assert!(serde_json::to_vec(b).unwrap().len() <= MAX_BATCH_BODY_BYTES);
            assert_eq!(b.backfill, Some(true));
            assert_eq!(b.max_days, Some(30));
        }
    }

    /// 最长字段桶(agent 64 + `preset:`+64 + model 200):单桶约 527 字节
    /// —— 500 桶 ≈ 263 KiB,**字节闸(256 KiB)成为约束方**(而不是只有
    /// 条数闸生效)。
    fn maximal_field_buckets(n: usize) -> Vec<UploadBucket> {
        let base = dt("2026-10-01T00:00:00Z");
        (0..n)
            .map(|i| UploadBucket {
                bucket_start: (base + chrono::Duration::hours(i as i64))
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                bucket_size: UploadBucketSize::Hour,
                source: "gateway".into(),
                agent_key: "a".repeat(64),
                provider_key: format!("preset:{}", "p".repeat(64)),
                model_key: "m".repeat(200),
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                requests: 1,
            })
            .collect()
    }

    /// 字节闸必须**真的**成为约束方:最长字段桶在 500 桶之前就撞到
    /// 256 KiB,封批路径(`current_len + sep + bucket_len > MAX`)被触达。
    #[test]
    fn byte_limit_is_the_binding_constraint_for_maximal_buckets() {
        let all = maximal_field_buckets(600);
        // 全部塞进一批会超 256 KiB —— 否则这条测试根本没触达字节闸。
        let one = UploadBatch::new("d_aaaa1111", all.clone(), None);
        assert!(
            serde_json::to_vec(&one).unwrap().len() > MAX_BATCH_BODY_BYTES,
            "600 个最长字段桶必须超 256 KiB"
        );
        let out = batches("d_aaaa1111", all, None);
        assert!(out.len() > 1);
        // 字节闸先于条数闸封批:首批桶数 < 500。
        assert!(
            out[0].buckets.len() < MAX_BATCH_BUCKETS,
            "字节闸必须先封批(首批 {} 桶)",
            out[0].buckets.len()
        );
        // 一个桶都不能丢。
        assert_eq!(out.iter().map(|b| b.buckets.len()).sum::<usize>(), 600);
        for b in &out {
            assert!(!b.buckets.is_empty());
            assert!(b.buckets.len() <= MAX_BATCH_BUCKETS);
            assert!(serde_json::to_vec(b).unwrap().len() <= MAX_BATCH_BODY_BYTES);
        }
    }

    /// 体积闸**复核**路径(防御性 backstop):真超限的批被对半拆开,
    /// 拆完每批都 ≤256 KiB(切批快路径失效时的最后一道闸)。
    #[test]
    fn oversized_batch_is_split_by_the_verification_backstop() {
        let batch = UploadBatch::new("d_aaaa1111", maximal_field_buckets(600), None);
        assert!(
            serde_json::to_vec(&batch).unwrap().len() > MAX_BATCH_BODY_BYTES,
            "这个批必须先超限,否则测不到拆批路径"
        );
        let mut out = Vec::new();
        split_oversized("d_aaaa1111", batch, None, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out.iter().map(|b| b.buckets.len()).sum::<usize>(), 600);
        for b in &out {
            assert!(!b.buckets.is_empty());
            assert!(b.buckets.len() <= MAX_BATCH_BUCKETS);
            assert!(serde_json::to_vec(b).unwrap().len() <= MAX_BATCH_BODY_BYTES);
        }
    }

    #[test]
    fn file_absent_at_enumerate_and_recreated_before_open_is_cleared_from_missing_event_files() {
        let t = tempfile::tempdir().unwrap();
        let file_name = "events-2026-10-20.jsonl".to_string();
        let mut bucket_exclusions = BTreeMap::new();
        bucket_exclusions.insert(
            file_name.clone(),
            vec![crate::usage_stats::EventBucketExclusion {
                bucket_start: dt("2026-10-20T00:00:00Z"),
                bucket_end: dt("2026-10-20T01:00:00Z"),
            }],
        );
        let dir = t.path().to_path_buf();
        let out = aggregate_range_with_file_exclusions_with_hook(
            crate::usage_stats::UsageDeployment::Cn,
            t.path(),
            dt("2026-10-20T00:00:00Z"),
            dt("2026-10-21T00:00:00Z"),
            UploadBucketSize::Hour,
            &BTreeMap::new(),
            dt("2026-10-21T00:00:00Z"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            &bucket_exclusions,
            || {
                write_lines(
                    &dir,
                    "2026-10-20",
                    &[
                        r#"{"ts":"2026-10-20T01:00:00+00:00","source":"chat","agent":"chat","provider_id":"builtin","model_id":"default","prompt_tokens":12}"#,
                    ],
                );
            },
        );
        assert!(
            !out.missing_event_files.contains(&file_name),
            "recreated file must be cleared from missing_event_files: {:?}",
            out.missing_event_files
        );
        assert!(out.observed_event_watermarks.contains_key(&file_name));
        assert_eq!(out.buckets.len(), 1);
        assert_eq!(out.buckets[0].total_tokens, 12);
    }
}
