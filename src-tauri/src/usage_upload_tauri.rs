//! 云端 Token 用量上传(2026-10-26)。
//!
//! 本模块是**客户端上传器**的全部实现,分四层:
//! - **本机状态**:状态文件(`~/.kaya/usage/upload-<部署>.json` —— **按部署分**,
//!   cn / intl 各一份)、游标窗口计算、账号切换 / 撤销隔离、跨进程文件锁
//!   (`upload-<部署>.lock`);
//! - **HTTP 层**:`CloudClient` —— coverage(自发现桶粒度 / 保留期 /
//!   服务器时间)、设备注册、token 批次 / 回填摄入;
//! - **一轮同步编排**:`run_sync` —— 取锁 → 重读状态 → 闸门 → 聚合 →
//!   注册 → 摄入 → 复核代际 → 写回游标;
//! - **引擎与命令**:`UploadEngine`(后台 worker + 手动同步 + 状态事件)
//!   与四条命令(见 [`usage_upload_get_status`] /
//!   [`usage_upload_set_enabled`] / [`usage_upload_sync_now`] /
//!   [`usage_upload_backfill_history`])。
//!
//! 硬边界:
//! - 状态**只在** `~/.kaya/usage/upload-<部署>.json`(目录 0700 / 文件 0600 /
//!   原子写);读错误与 JSON 损坏一律 fail-closed(固定哨兵
//!   `usage_upload_state_invalid`),**不得**默认重建后继续上传 ——
//!   损坏状态下重建会把旧账号 / 旧维度的桶混进新上传。
//! - 状态里**不含** token / base_url / 供应商显示名。
//! - 文件锁只防 kaya 协作进程(同机两个 kaya 进程),不是防恶意写入的
//!   机制。

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use kaya_core::usage_upload::{UploadBatch, UploadBucket, UploadBucketSize};
use reqwest::header::RETRY_AFTER;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// 同意版本:用户显式同意上传时写入状态;不一致 ⇒ 不上传。
///
/// 换版本 = 旧同意作废(要重新点一次同意),避免旧口径的同意被当成
/// 新口径的同意。
pub const USAGE_UPLOAD_CONSENT_VERSION: &str = "kaya-usage-upload-v2";

/// v3.2.2 的 consent 版本，仅供当前schema2内旧consent兼容处理。
/// 真实schema v1文件先由decode_state清旧同意并保守隔离，不能凭此值追认历史身份。
const LEGACY_V1_CONSENT_VERSION: &str = "kaya-usage-upload-v1";

/// 状态文件结构版本(与 consent 版本是两件事:前者是本机文件格式,
/// 后者是「用户同意过哪种口径」)。
const STATE_VERSION: u32 = 2;

/// **旧版**共享状态文件名(在用量目录下)—— 只作一次性迁移源。
///
/// 2026-10-30 起状态文件**按部署分**(`upload-cn.json` /
/// `upload-intl.json`);这个共享文件是两个部署曾经共用的那一份。
const STATE_FILE_NAME: &str = "upload.json";

/// 首次回填天数上限(本地可回填窗口的上限;云端保留期更短时取更短)。
const MAX_BACKFILL_DAYS: u32 = 30;

/// 「跳过」原因:**游标领先**于云端时间。
///
/// 聚合窗口的上界恒取云端 `coverage.server_time`;游标(或事件下界)
/// 落在云端时间之后时窗口为空 —— 那段时间是**等待**,不是「同步
/// 成功」。
///
/// 账号切换 / legacy 迁移后的新-only 授权会等到授权时记录的下一完整桶；
/// 在线授权直接使用授权 coverage 的云端时间；离线授权由首个同步 coverage 重定基。
/// 其余情况也可能是本机时钟领先云端，等待云端追上有效下界。
const CURSOR_AHEAD_SKIP: &str = "cursor_ahead";

/// 「跳过」原因:**被取消**(用户点了「关闭上传」,在途同步被打断)。
///
/// 取消**不是错误、也不是成功同步**:不刷新 `last_sync_at`、不清
/// `last_error`、**不推进游标**(游标只在全部批次成功后推进),待办用量
/// 事件代际也保留(闸门放开后自动补)。
const CANCELLED_SKIP: &str = "cancelled";

// ── 代际复核的固定哨兵 ───────────────────────────────────────────────────
//
// 「本轮开始时的账号 / 设备 / 游标 / 同意」与「此刻」不一致 ⇒ 本轮立
// 即中止(不得把旧账号的结果写回新状态)。这些码是**内部竞态**的固定
// 标识,统一带 `usage_upload_` 前缀(与其余 wire 哨兵同族),便于一眼
// 认出是本模块的码;前端对这些罕见内部竞态用通用兜底文案即可(不必为
// 每个码写专门文案)。
const GEN_ACCOUNT_CHANGED: &str = "usage_upload_account_changed";
const GEN_DEVICE_CHANGED: &str = "usage_upload_device_changed";
const GEN_CURSOR_CHANGED: &str = "usage_upload_cursor_changed";
const GEN_CONSENT_CHANGED: &str = "usage_upload_consent_changed";

/// 上传侧错误(全部是**固定哨兵**,不带任何用户内容 / 路径 / 原因串)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadError {
    /// 另一个 kaya 进程正在跑同步(锁被占)。
    Locked,
    /// 状态文件损坏 / 读错误 / 版本不认识 ⇒ fail-closed。
    StateInvalid,
    /// 状态或锁文件写盘失败。
    StateIo,
    /// 本地用量文件**读不动**(权限 / EISDIR / EIO 等)。
    ///
    /// 与「坏行」是**两件事**:坏行只丢那一行(可跳过);文件读不动则
    /// 整天的数据都不可信 ⇒ 本轮**整体失败**(零摄入、零游标推进)。
    ///
    /// 归**可重试**(本地 I/O 故障常是暂时的):进退避阶梯,网络/IO 恢复
    /// 后自动重试,不会像永久错误那样把自动同步永久停掉。
    UsageIo,
    /// 本机**模型库**读不动(文件损坏 / 读错误 / 结构非法)⇒ 供应商维度
    /// 映射不确定。
    ///
    /// 与「坏行」不同:模型库决定 `provider_key` 归一(维度)—— 读不
    /// 出来时**不得**发桶(否则可能把桶写进错误的供应商维度)⇒ 本轮
    /// **整体失败**(零上传、零游标推进)。
    ///
    /// 归**可重试**:从上传器视角这是**本机瞬时 I/O 故障**(文件被同
    /// 步盘占用 / 半写 / 权限临时变化),不是「永久不可用」—— 归
    /// `Permanent` 会让自动同步**永久停掉**(只等手动),用户看到的
    /// 也只是「操作失败,请重试」而没有可执行的指引。
    ModelLibraryUnreadable,
    /// 401(刷新 token 后重放一次仍是 401)。
    Unauthorized,
    /// 重放前的取消闸已关闭(由 `sync_once` 归一为正常跳过)。
    Cancelled,
    /// 429 限流(带 `Retry-After` 秒数)。
    RetryAfter { seconds: u64 },
    /// 设备已撤销(403 `device_revoked`)。
    DeviceRevoked,
    /// 桶粒度与服务端部署配置不符(400 `bucket_size_mismatch`)。
    BucketSizeMismatch,
    /// 桶早于云端保留期(400 `too_old`)。
    TooOld,
    /// 其它**固定**错误码(契约错误名 / 本地哨兵);绝不含响应体。
    Permanent(&'static str),
    /// 网络 / 传输层失败,或服务端 5xx(可重试)。
    Network,
}

impl UploadError {
    /// wire 哨兵(固定串;前端按码本地化)。
    pub fn code(self) -> &'static str {
        match self {
            Self::Locked => "usage_upload_locked",
            Self::StateInvalid => "usage_upload_state_invalid",
            Self::StateIo => "usage_upload_state_io",
            Self::UsageIo => "usage_upload_usage_io",
            Self::ModelLibraryUnreadable => "usage_upload_model_library_unreadable",
            Self::Unauthorized => "usage_upload_unauthorized",
            Self::Cancelled => CANCELLED_SKIP,
            Self::RetryAfter { .. } => "usage_upload_rate_limited",
            Self::DeviceRevoked => "usage_upload_device_revoked",
            Self::BucketSizeMismatch => "usage_upload_bucket_size_mismatch",
            Self::TooOld => "usage_upload_too_old",
            Self::Permanent(code) => code,
            Self::Network => "usage_upload_network",
        }
    }

    /// 429 的退避秒数(其它错误为 None)。
    pub fn retry_after_seconds(self) -> Option<u64> {
        match self {
            Self::RetryAfter { seconds } => Some(seconds),
            _ => None,
        }
    }
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

/// 落盘的上传状态(唯一持久化的东西)。
///
/// 字段口径:
/// - `device_id`:稳定的设备安装标识(`d_` + 16 位小写 hex)，账号切换与
///   旧状态迁移不改变；只有撤销后的显式重新同意才生成新的。
/// - `enabled`:是否处于「已同意且可上传」状态(关开关 / 换账号 / 撤销
///   都会置 false)。
/// - `account_id`:**观察 / 绑定**的账号 id。
///
///   ⚠ 它**不只**在同意后才存在:worker 会在**上传关闭、甚至从未
///   同意**时也跟踪当前登录账号(见 [`observe_account`])—— 否则首次
///   consent 之前的换账号会被漏掉,旧账号的历史会在新账号首次同意时
///   被 30 天回填拖上云(跨账号用量元数据泄露)。
///
///   换账号后旧账号的历史不得补传。
/// - `consent_version`:用户同意的版本(= [`USAGE_UPLOAD_CONSENT_VERSION`]
///   才允许上传)。
/// - `cursor`:上传游标(桶边界)。**单调不减** —— 回退会让关闭期间
///   的事件在**尚未重新授权**时被补传。
/// - `backfill_done`:是否已经跑过首次回填。回填只在首次同意(或换桶
///   粒度)时跑一次。
/// - `bucket_size`:当前部署的桶粒度(部署级固定值,同设备不得混发
///   hour / day)。
/// - `last_success_bucket_size`:**上一次真正成功同步**的桶粒度 —— 缺失文件
///   历史归正桶的跨度来源。`bucket_size` 会被轮首的边界确认(授权 / 身份
///   隔离下的粒度切换)改写并落盘,那一轮随后失败时它是新值却没有桶上传
///   成功;跨度只认本字段。旧状态文件缺省时,边界确认会先用 `last_sync_at`
///   证据把**改写前**的粒度补成锚(兼容窗口因此关闭);从未成功同步过才回退
///   `bucket_size`。
/// - `revoked`:用户撤销过上传。
/// - `provider_keys`:本地 `p_ id` → 已上传 `provider_key` 的**首次
///   映射缓存**,防供应商删掉 / 改掉 preset 后重试把旧桶写进新维度。
///   只在本地保存,**永不上传**。
/// - `backfill_suppressed`:**回填抑制闩**。**身份隔离**(换账号 / 撤销)
///   置位 ⇒ 不得回填旧身份的历史;**同账号**的关闭循环也置位,但重新
///   授权时**解除**(见 [`enable_after_consent`])⇒ 同账号重开照常回填
///   30 天历史。
/// - `backfill_suppression_reason`:当前schema2的抑制原因。`AccountChange`
///   与`LegacyUnverified`普通重开仅新用量，历史另需明确确认；`Revoked`
///   保留撤销隔离，所有回填仍受不可降低的revocation_floor限制。
///   `ToggleOff`为可信同账号关闭，重新授权可恢复范围内回填资格。
///   真实schema v1文件不能从consent/enabled/缺省原因推断身份：decode_state
///   清旧同意，保留明确换号/撤销限制，其余统一转为LegacyUnverified。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackfillSuppressionReason {
    /// 旧状态无法核验身份；普通重新开启仅授权未来，历史须独立确认。
    LegacyUnverified,
    /// 同账号关上传(重新授权时重新获得回填资格)。
    ToggleOff,
    /// 换账号(**身份隔离**:重新授权也不回填旧账号历史)。
    AccountChange,
    /// 撤销(**身份隔离**:重新授权也不回填撤销前的历史)。
    Revoked,
}

/// 来源证明只由真实迁移写入；不是旧身份的历史授权。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MigrationReceipt {
    schema: u32,
    deployment: String,
    source_digest: String,
    /// 初次提交的payload摘要；正常授权变更保留历史receipt，不要求当前状态仍等于初始payload。
    target_digest: String,
    disposition: String,
    verified: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PersistedUploadState {
    /// 状态文件格式版本。
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migration_receipt: Option<MigrationReceipt>,
    /// 本版实际身份/授权转换的代际；读取旧文件本身不构成历史授权。
    #[serde(default)]
    pub evidence_epoch: String,
    /// 撤销后新授权窗口下界：跨账号/普通开关/历史授权均不可降低。
    #[serde(default)]
    pub revocation_floor: Option<DateTime<Utc>>,
    /// 已知撤销但尚未取得新的明确同意，不能以历史授权旁路。
    #[serde(default)]
    pub revocation_pending: bool,
    /// 身份边界授权后的首个 coverage 按云端时间确认下一完整桶。
    /// 字段名保留以兼容未完成迁移的 receipt 摘要；不表示要轮换设备。
    #[serde(default)]
    pub device_boundary_pending: bool,
    /// 设备 id。
    pub device_id: String,
    /// 是否已同意上传。
    pub enabled: bool,
    /// 绑定账号 id。
    pub account_id: Option<String>,
    /// 用户同意的版本。
    pub consent_version: Option<String>,
    /// 上传游标(桶边界)。
    ///
    /// 常规同步轮内**单调不减**(关闭 / 换账号留下的未来水位不得被拉回)。
    /// 撤销后新设备与可信同账号完整回填可在授权处重定基；账号 / legacy
    /// 显式完整回填成功后也按云端当前桶重定基，保证后续增量续传。
    pub cursor: Option<DateTime<Utc>>,
    /// 是否已跑过首次回填。
    pub backfill_done: bool,
    /// 桶粒度。
    pub bucket_size: Option<UploadBucketSize>,
    /// **上一次真正成功同步**时的部署粒度(缺失文件历史归正桶跨度的唯一来源)。
    ///
    /// 只由 [`mark_sync_succeeded`] 前进。`bucket_size` 会在轮首被
    /// `confirm_upload_boundary`(离线授权边界 / 身份隔离下的粒度切换)改写
    /// 并**立刻落盘** —— 那一轮随后失败时盘上粒度已是新值,可盘上的归正记录
    /// 仍是上一次成功同步(旧粒度)写下的:缺失清理按新粒度取跨度会让历史
    /// Day 桶只保护 1 小时,重建文件的更小累计值可覆盖云端已计数区间。
    ///
    /// 旧状态文件没有该字段时,`confirm_upload_boundary` 与
    /// `start_stable_event_boundary` 会在**改写粒度 / 清掉证据之前**用既有
    /// `last_sync_at` 或非空归正记录把**改写前**的粒度补成锚(见
    /// `seed_legacy_anchor_before_granularity_change`)—— 兼容窗口因此在第一次
    /// 边界轮就关闭,不依赖「下一轮成功」。两条证据都缺(从未成功同步)时回退
    /// `bucket_size`。撤销后重新授权(`reenable_after_revoke`)会清空归正记录,
    /// 旧锚对那边没有功能影响,行为不变。
    ///
    /// ⚠ 只保护**升级后新发生**的轮次:旧版构建若已经把 `bucket_size` 改成新粒度
    /// 且随后失败,盘上没有留下「那次成功用的是旧粒度」的证据,这种已发生的损坏
    /// 无法事后识别或回滚。`None` 不序列化,保持既有 pending 迁移 receipt 的
    /// payload / digest 兼容;永不外传、不进状态 DTO。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_bucket_size: Option<UploadBucketSize>,
    /// 是否被用户撤销。
    pub revoked: bool,
    /// 本地 provider id → 已上传 provider_key 的首次映射缓存。
    pub provider_keys: BTreeMap<String, String>,
    /// 回填抑制闩(旧状态文件缺省 false ⇒ 首次全新安装仍可回填)。
    ///
    /// 置位期间**不回填**;同账号重新授权时**解除**(重新获得回填
    /// 资格);身份隔离(换账号 / 撤销)则**保持**置位。
    #[serde(default)]
    pub backfill_suppressed: bool,
    /// 抑制原因;旧版「抑制闩置位 + 缺省 None」按 consent 与 enabled
    /// 分流(仅 `enabled = false` + v1 的开关形状按同账号处理;`enabled
    /// = true` + v1 按撤销隔离,null / v2 按账号切换隔离)。
    #[serde(default)]
    pub backfill_suppression_reason: Option<BackfillSuppressionReason>,
    /// **事件下界**(`events_not_before`):**身份隔离**场景的授权时刻。
    ///
    /// 仅在**换账号 / 撤销**后重新授权时记下「授权当下」;普通同步窗口的
    /// 下界**不得早于它** ⇒ 旧身份(旧账号 / 撤销前)的事件**永不外传**。
    /// 账号切换 / legacy 的新-only 授权另由游标跳过边界所在未完成桶；
    /// 撤销后新设备仍可从授权当下立即上传当前桶。
    ///
    /// ⚠ **只保持或提前,不得抬高**:同一身份后续再次授权(关开关 →
    /// 重开)若把下界前移,同一小时桶重发时只聚合后半段 ⇒ 累计值变小 ⇒
    /// 服务端按覆盖语义写入后**已上传的用量被抹掉**。
    ///
    /// ⚠ **例外:撤销后重新授权会重设下界**([`reenable_after_revoke`])——
    /// 那条路径**轮换 device_id**(新设备身份),旧下界属于旧设备身份,
    /// 不存在「同设备缩桶」风险,故可直接重设为授权当下。同一身份
    /// (device_id 不变)的重复授权仍**只保持或提前**。
    ///
    /// ⚠ **同账号**重新授权(关闭后重开 / 旧版 `enabled = false` 且保留
    /// v1 consent 的开关形状)**不设**该下界 —— 同账号的历史**会**回填
    /// (30 天),不需要事件下界。
    ///
    /// 本机持久化(`~/.kaya/usage/upload-<部署>.json`);**不上传云端**、不进
    /// 状态 DTO、不改变云端 API / bucket 形状。旧状态文件缺省 `None`
    /// ⇒ 行为与本字段引入前一致。
    #[serde(default)]
    pub events_not_before: Option<DateTime<Utc>>,
    /// 各事件文件中授权前已存在的字节区间；只用于本地聚合过滤。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub event_exclusions: BTreeMap<String, Vec<kaya_core::usage_stats::EventByteRange>>,
    /// 撤销后重新授权时已经存在的物理字节；显式账号历史也不得清除。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub revocation_event_exclusions: BTreeMap<String, Vec<kaya_core::usage_stats::EventByteRange>>,
    /// 永久撤销排除是否已拍摄；false 也用于识别升级前已完成重同意的状态。
    /// false 不序列化，保持旧 pending receipt 的 payload/digest 兼容。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub revocation_event_exclusions_captured: bool,
    /// 是否已在授权时取得文件高水位；false 缺省用于识别旧 pending 状态。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub event_exclusions_captured: bool,
    /// 落后时钟事件的字节区间及首次归正桶；只用于本地稳定归桶。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub event_clock_corrections:
        BTreeMap<String, Vec<kaya_core::usage_stats::EventClockCorrection>>,
    /// 各事件文件在替换时仍开放的云端桶；防止缺少旧文件前缀的累计值覆盖云端。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub event_bucket_exclusions:
        BTreeMap<String, Vec<kaya_core::usage_stats::EventBucketExclusion>>,
    /// 物理边界快照或成功同步时已见到的字节高水位；None 表示旧状态或新授权边界尚无基线。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_scan_watermarks: Option<BTreeMap<String, kaya_core::usage_stats::EventFileWatermark>>,
    /// 身份隔离状态下关闭时的文件长度；重开时与当前长度组成关闭排除区间。
    /// None 在 disabled 状态下表示旧版/快照失败，重开必须保守排除现存事件。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_event_offsets:
        Option<BTreeMap<String, kaya_core::usage_stats::EventFileWatermark>>,
    /// 最近一次真正完成同步的时间;等待 / 跳过 / 失败不刷新。
    #[serde(default)]
    pub last_sync_at: Option<DateTime<Utc>>,
}

impl PersistedUploadState {
    /// 缺文件时的默认态:**关闭**、未回填、桶粒度未知。
    ///
    /// 设备 id 在此刻生成(还没落盘);落盘后即定格。
    pub fn disabled_default() -> Self {
        Self {
            version: STATE_VERSION,
            migration_receipt: None,
            evidence_epoch: uuid::Uuid::new_v4().to_string(),
            revocation_floor: None,
            revocation_pending: false,
            device_boundary_pending: false,
            device_id: new_device_id(),
            enabled: false,
            account_id: None,
            consent_version: None,
            cursor: None,
            backfill_done: false,
            bucket_size: None,
            last_success_bucket_size: None,
            revoked: false,
            provider_keys: BTreeMap::new(),
            backfill_suppressed: false,
            backfill_suppression_reason: None,
            events_not_before: None,
            event_exclusions: BTreeMap::new(),
            revocation_event_exclusions: BTreeMap::new(),
            revocation_event_exclusions_captured: false,
            event_exclusions_captured: false,
            event_clock_corrections: BTreeMap::new(),
            event_bucket_exclusions: BTreeMap::new(),
            event_scan_watermarks: None,
            disabled_event_offsets: None,
            last_sync_at: None,
        }
    }
}

/// 生成设备 id:`d_` + UUID simple 前 16 位小写 hex。
pub fn new_device_id() -> String {
    let raw = uuid::Uuid::new_v4().simple().to_string();
    format!("d_{}", &raw[..16])
}

/// 设备 id 形状校验:`^d_[a-z0-9]{8,32}$`。
pub fn is_valid_device_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("d_") else {
        return false;
    };
    (8..=32).contains(&rest.len())
        && rest
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// 云端覆盖信息(服务端在同步前给的水位:桶粒度 / 保留期 / 服务器时间)。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Coverage {
    /// 部署级桶粒度(同设备不得混发 hour / day)。
    pub bucket_size: UploadBucketSize,
    /// 云端保留天数(超期的事件服务端会拒收,本地游标要钳到保留边界)。
    pub retention_days: u32,
    /// 服务端当前时间(聚合上界一律用它,不用本机时钟)。
    pub server_time: DateTime<Utc>,
}

/// 一次同步的聚合窗口。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SyncWindow {
    /// 窗口下界(闭)。
    pub from: DateTime<Utc>,
    /// 窗口上界(开;恒 = 本次 coverage 的 `server_time`)。
    pub to: DateTime<Utc>,
    /// 回填标记与天数(`Some` = 走 `/backfill`,`max_days` 同值);
    /// 普通同步为 `None`。
    pub backfill: Option<u32>,
}

/// 计算本轮同步窗口。
///
/// 规则(与云端契约一致):
/// - **首次**(未回填过)或**桶粒度变化**:从 `server_now - min(30,
///   retention_days)` 的桶边界开始,走 `/backfill`(`max_days` 同值);
/// - **后续**:从持久游标开始;游标超出云端保留期时钳到保留边界;
/// - 上界恒 = `coverage.server_time`(本机时钟不参与)。
///
/// **保留边界的 ceiling**(fix round 1 / I-3):窗口下界恒
/// `max(起点, 保留边界)`;保留边界的服务端时间可能是分数秒(如 08:30),
/// 取「包含它的那一桶」会让首桶的 `bucket_start` 早于边界 ⇒ 服务端按
/// `too_old` 整批拒收(§8)⇒ 客户端在同一批上永久循环。保留边界因此取
/// **数学 ceiling**(对齐返回自身,非对齐进下一完整桶);成功后的游标仍是
/// `floor(server_now)`(累计语义不变)。
///
/// **回填抑制闩**(`backfill_suppressed`):置位期间回填分支被抑制。
/// - **身份隔离**(换账号 / 撤销)⇒ 重新授权也**保持**抑制,**即使之后
///   桶粒度再变化也不回填** —— 否则「旧身份的历史」会被一次换粒度
///   重新拖进上传。
/// - **同账号关开关** ⇒ 重新授权时**解除**抑制(见
///   [`enable_after_consent`])⇒ 同账号重开照常回填最近 30 天历史。
///
/// 全新安装缺省 false,首次同意照常回填。
///
/// **事件下界**(`events_not_before`,2026-10-28):**身份隔离**场景(换账号
/// / 撤销)下重新授权时记下的「授权当下」。窗口下界恒
/// `max(游标, 保留边界, 事件下界)` ⇒ 旧身份(旧账号 / 撤销前)的事件
/// **永不外传**。账号切换 / legacy 的新-only 授权从授权时记录的下一完整桶
/// 开始，在线授权使用授权时的云端边界，离线授权由首个 coverage 重定基；撤销后的新设备没有旧桶，仍可立即
/// 上传当前桶。该下限跨下一整点后仍然保留，避免旧事件在下一桶回流;同一身份后续重开**不得抬高**它(抬高会让
/// 已上传桶的累计值变小)。
/// **同账号**重新授权**不设**该下界 —— 同账号的历史**会**回填(30 天),
/// 见 [`enable_after_consent`]。
///
/// `now`(本机当前时间)只在「状态里有回填完成标记但没有游标」这个
/// 异常态下作兜底水位 —— 服务端时钟一律以 `coverage.server_time` 为准。
pub fn next_window(
    state: &PersistedUploadState,
    coverage: &Coverage,
    now: DateTime<Utc>,
) -> SyncWindow {
    let size = coverage.bucket_size;
    let event_floor = state
        .events_not_before
        .into_iter()
        .chain(state.revocation_floor)
        .max();
    let server_now = coverage.server_time;
    let backfill_days = MAX_BACKFILL_DAYS.min(coverage.retention_days);
    let bucket_changed = state.bucket_size.map(|b| b != size).unwrap_or(true);
    let wants_backfill = (!state.backfill_done || bucket_changed) && !state.backfill_suppressed;
    // 最早桶不得早于保留边界(数学 ceiling;见 `retention_floor`)。
    let retention_floor = retention_floor(server_now, coverage.retention_days, size);

    if wants_backfill {
        if backfill_days == 0 {
            // 云端保留期为 0:没有可回填的历史,只走当前桶。
            return SyncWindow {
                from: window_lower_bound(size.floor(server_now), retention_floor, event_floor),
                to: server_now,
                backfill: None,
            };
        }
        let start = server_now
            .checked_sub_signed(Duration::days(backfill_days as i64))
            .unwrap_or(server_now);
        return SyncWindow {
            // 回填起点也**不得早于保留边界**:起点落在保留边界那一桶的
            // 内部时,那一桶的 `bucket_start` 早于边界 ⇒ 服务端按
            // `too_old` 整批拒收 ⇒ 客户端永远卡在同一批(§3.2 / §8)。
            // 事件下界同样生效(纵深防御:即便抑制闩被绕过,授权前的
            // 事件也不得外传)。
            from: window_lower_bound(size.floor(start), retention_floor, event_floor),
            to: server_now,
            backfill: Some(backfill_days),
        };
    }

    let cursor = state.cursor.unwrap_or_else(|| size.floor(now));
    SyncWindow {
        // 游标在保留边界之外 → 钳到保留边界(服务端只收保留期内的桶)。
        // 游标在「未来」(关闭 / 换账号留下的水位)时**不**回退 —— 窗口
        // 会自然为空(下界 > 上界),关闭期间的事件在**尚未重新授权**时
        // 不会被补传(同账号重新授权时它们照常回填)。
        // 事件下界(身份隔离的授权当下)同样约束下界 ⇒ 旧身份事件永不
        // 外传；账号 / legacy 边界的半截桶由下一完整桶游标排除。
        from: window_lower_bound(cursor, retention_floor, event_floor),
        to: server_now,
        backfill: None,
    }
}

/// 窗口下界 = `max(起点, 保留边界, 事件下界)`。
///
/// - **起点**:普通同步 = 持久游标;回填 = 回填起点(已对齐到桶边界)。
/// - **保留边界**:云端只收保留期内的桶(数学 ceiling;见
///   [`retention_floor`])。
/// - **事件下界**(`events_not_before`):**身份隔离**(换账号 / 撤销)场景
///   重新授权的时刻。旧身份的事件**永不外传**;该下限跨下一整点后仍然
///   保留(旧事件不得在下一桶回流),且同一身份后续重开**不得抬高**它。
///   **同账号**重新授权不设该下界(历史照常回填)。
fn window_lower_bound(
    origin: DateTime<Utc>,
    retention_floor: DateTime<Utc>,
    events_not_before: Option<DateTime<Utc>>,
) -> DateTime<Utc> {
    let mut from = origin.max(retention_floor);
    if let Some(not_before) = events_not_before {
        from = from.max(not_before);
    }
    from
}

/// 保留边界(桶粒度对齐后的**下界**)。
///
/// 边界 = `server_now - retention_days`。这个瞬间**未必**落在桶边界上
/// (服务端时间是分数秒时,例如 08:30),此时「包含它的那一桶」的
/// `bucket_start` 早于边界 ⇒ 服务端按 `too_old` 整批拒收(§8),客户端
/// 会在同一批上永久循环。
///
/// 因此保留边界取**数学 ceiling**:对齐点返回自身(不白丢一整个桶),
/// 非对齐进入下一个完整桶(保证最早桶不早于边界)。
///
/// ⚠ **不是** [`UploadBucketSize::ceil`]:那个是「排他结束边界」(恒下一
/// 桶,对齐点也前进一桶),用在保留边界上会在对齐点白丢一整个桶。
fn retention_floor(
    server_now: DateTime<Utc>,
    retention_days: u32,
    size: UploadBucketSize,
) -> DateTime<Utc> {
    let boundary = server_now
        .checked_sub_signed(Duration::days(retention_days as i64))
        .unwrap_or(server_now);
    ceil_to_bucket(boundary, size)
}

/// 数学 ceiling(契约 §3.4 `ceil_to_bucket` 同义):已对齐返回自身,
/// 未对齐取下一个桶起点。
fn ceil_to_bucket(ts: DateTime<Utc>, size: UploadBucketSize) -> DateTime<Utc> {
    let floored = size.floor(ts);
    if floored == ts {
        ts
    } else {
        floored
            .checked_add_signed(size.duration())
            .unwrap_or(floored)
    }
}

/// 缺失天文件在元数据清空后是否仍可能被重新扫描(只用于判断「本轮仍开放的
/// 桶」要不要登记;归正记录里的固定桶无条件登记,由 `retention_floor` 退休)。
///
/// 真实聚合窗口下界是 `max(游标 或 回填起点, retention_floor,
/// events_not_before)`(见 [`next_window`] / [`window_lower_bound`]);
/// 聚合按这个下界的**日**起扫天文件(再加上有元数据的候选文件)。缺失清理把
/// 这些元数据全清掉之后,只有**天文件日期不早于该下界日**的文件还会再次进入
/// 扫描;更早的天文件永远不会,给它们登记开放桶只会长期占用状态。
///
/// 这里用「本轮桶起点日」作下界日的**上界**:普通增量同步的游标单调前移,
/// 本轮写回后的游标就是该桶起点 ⇒ 下界日不会晚于它。但下界日也可能**更早**:
/// 同账号关→开重新授权(抑制闩解除)与桶粒度变化会把窗口退回
/// 「最近 30 天」回填起点(`backfill_done` / 抑制闩见 [`next_window`]),
/// `retention_floor` 在保留期较短时同样先于游标。
///
/// ⚠ **残余边界(刻意保留,不在此处加按天 guard)**:下界日会前移的那些形态
/// 里,日期更早、但当轮仍落在回填 / 保留范围内的天文件可以在**之后的回填轮**
/// 被重新扫到;本函数按桶起点日判断会漏掉它的当轮开放桶隔离 ⇒ 该文件自身的
/// 那个日桶不受 guard 保护。真正造成覆盖需要同时满足「本机时钟回拨 +
/// 同名重建 + 那轮正好走回填」;按天单独维护一套 guard 会让状态随天数线性
/// 增长,故保留为已知残余(归正固定桶仍无条件登记,覆盖最常见的覆盖风险)。
fn missing_file_still_scannable(file_name: &str, open_bucket_start: DateTime<Utc>) -> bool {
    let Some(day) = file_name
        .strip_prefix("events-")
        .and_then(|rest| rest.strip_suffix(".jsonl"))
        .and_then(|date| chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
    else {
        // 非天文件形态(损坏 state):不登记,避免垃圾键长期驻留。
        return false;
    };
    day >= open_bucket_start.date_naive()
}

/// 缺失文件清理要登记的桶隔离集合(纯函数,粒度边界有单测)。
///
/// - **历史归正桶**:`bucket_start` 是归正记录里的桶起点,跨度**统一取
///   [`last_success_granularity`]**(上一次真正成功同步的粒度),不逐条追溯
///   每条记录各自的粒度。覆盖粒度可在 Day↔Hour 之间变化:一律按当前粒度取
///   跨度会让历史 **Day** 桶只保护 1 小时 ⇒ 该桶剩余部分仍可能被重建文件的
///   更小累计值覆盖。
/// - **当轮开放桶**:用当前部署粒度 `current_size`(与同名替换重绑同一构造)。
/// - 同一 `bucket_start` 两侧都给出时取**较长跨度**,避免留下未覆盖间隙
///   (Hour→Day 时开放桶的 Day 跨度会覆盖同一午夜起点的历史 Hour 桶)。
///
/// 缺失文件在本轮不会被读取(它是「缺失」)⇒ 它的归正记录必然来自之前的
/// **成功**同步,因此统一按那次成功同步的粒度取跨度(`None` = 从未成功同步
/// 过,退化用当前粒度)。
///
/// 输出按 `bucket_start` 升序,便于落盘稳定与断言。
fn missing_file_bucket_guards(
    corrections: &[kaya_core::usage_stats::EventClockCorrection],
    historical_size: Option<UploadBucketSize>,
    current_size: UploadBucketSize,
    open_bucket_start: Option<DateTime<Utc>>,
) -> Vec<kaya_core::usage_stats::EventBucketExclusion> {
    let historical_size = historical_size.unwrap_or(current_size);
    // bucket_start → 桶终点;同起点保留较长跨度。
    let mut guards: BTreeMap<DateTime<Utc>, DateTime<Utc>> = BTreeMap::new();
    let mut widen = |start: DateTime<Utc>, size: UploadBucketSize| {
        let Some(end) = start.checked_add_signed(size.duration()) else {
            return;
        };
        guards
            .entry(start)
            .and_modify(|existing| *existing = (*existing).max(end))
            .or_insert(end);
    };
    for correction in corrections {
        widen(correction.bucket_start, historical_size);
    }
    if let Some(start) = open_bucket_start {
        widen(start, current_size);
    }
    guards
        .into_iter()
        .map(
            |(bucket_start, bucket_end)| kaya_core::usage_stats::EventBucketExclusion {
                bucket_start,
                bucket_end,
            },
        )
        .collect()
}

/// 一轮同步**全部批次成功后**推进状态。
///
/// - 游标 = `floor(server_time)`:聚合上界是 `server_time`,而桶值是
///   累计值 —— 游标停在当前桶起点,下一轮重新聚合当前桶即可拿到完整
///   累计值(spec §3.1)。
/// - **没有桶也算成功**:空目录不推进游标会让每轮都全扫。
/// - 游标**单调不减**(关闭 / 换账号留下的未来水位不得被拉回,否则
///   关闭期间的事件会被补传);桶粒度变化或完整历史回填成功时例外 ——
///   这两种情况都已发送当前桶完整累计值，可以安全重定基。
///   ⚠ 换粒度例外只在**真的回填过**时成立:**身份隔离**抑制闩置位(换过
///   账号 / 撤销过)时不得重定基 —— 没有完整历史桶,重定基会把旧身份
///   的历史补进来。
/// - `backfill_suppressed` 不因成功同步清除;**身份隔离**原因(换账号 /
///   撤销)在重新授权时也保持隔离(见 [`enable_after_consent`])。
/// - 事件下界(`events_not_before`)**不因成功同步清除** —— 隔离区间
///   的事件在任何一轮都不得回流。
/// - **锚只在这里前进**:`last_success_bucket_size` 记录这一次真正成功的粒度
///   (缺失清理取历史归正桶跨度的依据)。轮首的 `confirm_upload_boundary` /
///   授权只改 `bucket_size`:它们最多先把旧盘的锚补成**改写前**的粒度
///   (`seed_legacy_anchor_before_granularity_change`),**绝不**把锚推进到本轮
///   新粒度 —— 那些写入会在本轮随后失败时留在盘上,却没有任何桶上传成功。
///
/// ⚠ 本函数不改 `events_not_before`；授权处的游标规则见
/// [`enable_after_consent`]。
pub fn mark_sync_succeeded(
    state: &mut PersistedUploadState,
    coverage: &Coverage,
    completed_backfill: bool,
) {
    let next = coverage.bucket_size.floor(coverage.server_time);
    let rebased = completed_backfill
        || (state.bucket_size != Some(coverage.bucket_size) && !state.backfill_suppressed);
    state.cursor = Some(match state.cursor {
        Some(cur) if !rebased && cur > next => cur,
        _ => next,
    });
    state.backfill_done = true;
    state.bucket_size = Some(coverage.bucket_size);
    state.last_success_bucket_size = Some(coverage.bucket_size);
}

/// 缺失文件**历史归正桶**跨度的来源:**上一次真正成功同步**的部署粒度。
///
/// 归正记录是成功同步那一轮按当时的部署粒度写下的(见
/// [`mark_sync_succeeded`]),所以跨度只能取那次的粒度。`bucket_size` 不作数:
/// [`confirm_upload_boundary`] 会在轮首(授权边界 / 身份隔离下的粒度切换)把
/// 新粒度写盘,而那一轮随后可能失败 —— 此时盘上粒度已是新值,却没有任何桶
/// 成功上传。
///
/// 旧状态文件缺 `PersistedUploadState::last_success_bucket_size`(字段引入前
/// 的盘)时回退 `bucket_size`:这一次回退只在**同一轮内**兜底 —— 一旦
/// [`confirm_upload_boundary`] / [`start_stable_event_boundary`] 要改写粒度(或
/// 清掉证据),它们会先用 `last_sync_at` 或非空归正记录把**改写前**的粒度补成锚
/// (见 `seed_legacy_anchor_before_granularity_change`),于是即使那一轮随后失败,
/// 下一轮也不再依赖回退。真正**从未成功同步**过(两条证据都没有)的状态没有可
/// 证明的历史粒度,回退值就是当前粒度,成功一轮之后由 [`mark_sync_succeeded`]
/// 建立新锚。
fn last_success_granularity(state: &PersistedUploadState) -> Option<UploadBucketSize> {
    state.last_success_bucket_size.or(state.bucket_size)
}

/// 「下一桶边界」游标(**单调不减**)。
///
/// **关闭 / 换账号**时把游标推到下一个桶边界,把这段时间的事件挡在
/// 窗口外(关闭态不上传)。
///
/// 但**不得回退**已有的更高水位(例如上一次关闭 / 换账号留下的未来水
/// 位,或本机时钟被调早):回退会让关闭期间的事件被补传 ⇒ 游标取
/// `max(既有游标, ceil(now))`。
///
/// 代价是**保守**(可能多跳过一小段桶)—— 这是有意的:宁可少传,不可
/// 把已隔离区间的事件传上去。
///
/// 账号切换 / legacy 的新-only 授权若未取得云端 coverage，首个 coverage
/// 会同时重设事件下界与游标；在线授权则直接使用授权时的云端时间。
fn next_bucket_cursor(
    state: &PersistedUploadState,
    now: DateTime<Utc>,
    size: UploadBucketSize,
) -> DateTime<Utc> {
    let next = ceil_to_bucket(now, size);
    match state.cursor {
        Some(cur) if cur > next => cur,
        _ => next,
    }
}

/// 旧盘(字段引入前)的锚证据:**在改写 `bucket_size`(或清掉证据)之前**调用。
///
/// 旧盘没有 `last_success_bucket_size`,而锚缺省时 [`last_success_granularity`]
/// 会回退**当前** `bucket_size`。若就此让 [`confirm_upload_boundary`] /
/// [`start_stable_event_boundary`] 改写并落盘新粒度,下一轮的回退值就成了「本轮
/// 并没有成功上传过的」粒度 —— 原 bug 在兼容窗口内仍可达(Day→Hour 时历史 Day
/// 桶只保护 1 小时)。
///
/// 证据有两个,任一成立即证明当前 `bucket_size` 是**上一次成功同步**的粒度:
/// - `last_sync_at`,只由整轮成功的写回设置(见 `run_sync` 的成功分支与
///   [`mark_sync_succeeded`]);
/// - `event_clock_corrections` 非空,归正记录只在成功写回时落盘;它覆盖
///   [`disable_for_account_change`](先清 `last_sync_at` 却保留归正记录)以及同账号
///   关→开后重新授权(经 [`start_stable_event_boundary`] 清掉成功时间)的路径。
///
/// 两者都缺(从未成功同步)时**不补**:那种 `bucket_size` 可能来自授权路径
/// ([`start_stable_event_boundary`] / [`reenable_after_revoke`] 会同时清空
/// `last_sync_at`、写入授权当下的粒度,后者还会清掉归正记录),没有任何桶按它
/// 上传过 —— 补锚会把未上传区间误当已计数,和「少传」相比方向错误。
///
/// ⚠ 只能保护**升级后新发生**的轮次:旧版构建已经把 `bucket_size` 改成新粒度、
/// 之后又失败时,盘上没有留下任何「当时那次成功用的是旧粒度」的证据(本字段与
/// 本补锚都不存在),那种历史损坏无法事后识别。
fn seed_legacy_anchor_before_granularity_change(state: &mut PersistedUploadState) {
    if state.last_success_bucket_size.is_some() {
        return;
    }
    let has_evidence = state.last_sync_at.is_some() || !state.event_clock_corrections.is_empty();
    if !has_evidence {
        return;
    }
    if let Some(previous) = state.bucket_size {
        state.last_success_bucket_size = Some(previous);
    }
}

/// 在摄入前确认离线授权或粒度边界。返回是否有状态需要持久化。
///
/// ⚠ 这里改写的 `bucket_size` 会**立刻落盘**,而本轮可能随后失败(网络 / 本地
/// 读失败 / 取消)⇒ 盘上的粒度不再等于「上一次成功同步」的粒度,也可能领先于
/// 盘上归正记录的实际粒度。因此:
/// - 改写**之前**先用 [`seed_legacy_anchor_before_granularity_change`] 把旧盘的锚
///   补成**改写前**的粒度(兼容窗口关闭:边界轮失败也留下正确锚);
/// - 但**绝不**把锚推进到这轮的新粒度 —— 那只能由 [`mark_sync_succeeded`] 在整轮
///   成功后做(缺失清理据此取历史跨度,见 `last_success_granularity`)。
fn confirm_upload_boundary(state: &mut PersistedUploadState, coverage: &Coverage) -> bool {
    let bucket_change =
        state.backfill_suppressed && state.bucket_size != Some(coverage.bucket_size);
    if !state.device_boundary_pending && !bucket_change {
        return false;
    }
    seed_legacy_anchor_before_granularity_change(state);
    let size = coverage.bucket_size;
    let server_now = coverage.server_time;
    if state.device_boundary_pending {
        state.events_not_before = Some(server_now);
        state.cursor = Some(
            if state.backfill_suppression_reason == Some(BackfillSuppressionReason::Revoked) {
                size.floor(server_now)
            } else {
                ceil_to_bucket(server_now, size)
            },
        );
    } else {
        let authorized_floor = state
            .events_not_before
            .into_iter()
            .chain(state.revocation_floor)
            .max();
        let boundary = if let Some(cursor) = state.cursor {
            let cursor_start = size.floor(cursor);
            if authorized_floor.is_some_and(|floor| floor <= cursor_start) {
                cursor_start
            } else {
                size.ceil(cursor)
            }
        } else {
            let current_start = size.floor(server_now);
            if authorized_floor.is_some_and(|floor| floor <= current_start) {
                current_start
            } else {
                ceil_to_bucket(server_now, size)
            }
        };
        state.cursor = Some(boundary);
    }
    state.bucket_size = Some(size);
    state.backfill_done = true;
    state.device_boundary_pending = false;
    true
}

/// 普通同账号「关上传开关」:停止上传,游标推到**下一个桶边界**。
/// 已有身份隔离边界的同身份关开保留授权游标，避免丢掉已授权未同步的完整桶。
///
/// 与账号切换 / 撤销的区别:**不改**账号 / 设备 id / 同意版本。
/// 停传后重开仍须当前预览scope；已有同意的产品语义保持。
/// 同时置位回填抑制闩 —— 但**同账号重新授权时该闩会被解除**(重新
/// 获得回填资格,关闭期间的历史照常回填);身份隔离原因(换账号 /
/// 撤销)不被覆盖。
#[cfg(test)]
pub fn disable_toggle(
    state: &mut PersistedUploadState,
    now: DateTime<Utc>,
    size: UploadBucketSize,
) {
    disable_toggle_with_offsets(state, now, size, Some(BTreeMap::new()));
}

fn disable_toggle_with_offsets(
    state: &mut PersistedUploadState,
    now: DateTime<Utc>,
    size: UploadBucketSize,
    event_offsets: Option<BTreeMap<String, kaya_core::usage_stats::EventFileWatermark>>,
) {
    state.evidence_epoch = uuid::Uuid::new_v4().to_string();
    // 当前schema2内无原因形状的兼容防御：关闭时保留隔离，不改成普通ToggleOff。
    // 真实v1文件在到达此处前已由decode_state清旧同意并写明隔离原因；
    // 这个兼容分支不提供旧文件历史归属的证明。
    let legacy_reasonless =
        state.backfill_suppressed && state.backfill_suppression_reason.is_none();
    if legacy_reasonless && state.enabled {
        state.backfill_suppression_reason = Some(
            if state.consent_version.as_deref() == Some(LEGACY_V1_CONSENT_VERSION) {
                BackfillSuppressionReason::Revoked
            } else {
                BackfillSuppressionReason::AccountChange
            },
        );
    }
    state.enabled = false;
    let identity_isolated = matches!(
        state.backfill_suppression_reason,
        Some(BackfillSuppressionReason::AccountChange)
            | Some(BackfillSuppressionReason::Revoked)
            | Some(BackfillSuppressionReason::LegacyUnverified)
    );
    state.disabled_event_offsets = if identity_isolated {
        event_offsets
    } else {
        None
    };
    if !identity_isolated {
        // 普通同账号关闭仍推进游标；重新授权后的完整回填会恢复关闭期间用量。
        state.cursor = Some(next_bucket_cursor(state, now, size));
    }
    state.backfill_done = true;
    state.bucket_size = Some(size);
    state.backfill_suppressed = true;
    // 抑制原因:**不覆盖身份隔离原因**(换账号 / 撤销)—— 那两种是跨身份
    // 边界,重新授权时必须继续不回填旧身份的历史;同账号的关闭循环才
    // 记 `ToggleOff`(重新授权时重新获得回填资格)。
    if !legacy_reasonless
        && !matches!(
            state.backfill_suppression_reason,
            Some(BackfillSuppressionReason::AccountChange)
                | Some(BackfillSuppressionReason::Revoked)
                | Some(BackfillSuppressionReason::LegacyUnverified)
        )
    {
        state.backfill_suppression_reason = Some(BackfillSuppressionReason::ToggleOff);
    }
}

fn exclusions_from_offsets(
    offsets: &BTreeMap<String, kaya_core::usage_stats::EventFileWatermark>,
) -> BTreeMap<String, Vec<kaya_core::usage_stats::EventByteRange>> {
    offsets
        .iter()
        .filter(|(_, watermark)| watermark.offset > 0)
        .map(|(file, watermark)| {
            (
                file.clone(),
                vec![kaya_core::usage_stats::EventByteRange {
                    start: 0,
                    end: watermark.offset,
                    file_id: Some(watermark.file_id.clone()),
                }],
            )
        })
        .collect()
}

fn start_stable_event_boundary(
    state: &mut PersistedUploadState,
    now: DateTime<Utc>,
    size: UploadBucketSize,
    cloud: Option<Coverage>,
    offsets: &BTreeMap<String, kaya_core::usage_stats::EventFileWatermark>,
) {
    // **先补锚再清证据**:本函数会清 `last_sync_at` 并写入授权当下的粒度,旧盘
    // 若等到之后的 `confirm_upload_boundary` 才补,`last_sync_at` 已被抹掉
    // (只剩归正记录这一条证据)。补的是**改写前**的粒度,授权本身不是成功同步。
    seed_legacy_anchor_before_granularity_change(state);
    state.event_exclusions = exclusions_from_offsets(offsets);
    state.event_exclusions_captured = true;
    state.event_scan_watermarks = None;
    state.last_sync_at = None;
    if let Some(cov) = cloud {
        state.events_not_before = Some(cov.server_time);
        state.cursor = Some(ceil_to_bucket(cov.server_time, cov.bucket_size));
        state.bucket_size = Some(cov.bucket_size);
        state.device_boundary_pending = false;
    } else {
        state.events_not_before = Some(now);
        state.device_boundary_pending = true;
        state.cursor = Some(next_bucket_cursor(state, now, size));
    }
}

fn finish_disabled_event_boundary(
    state: &mut PersistedUploadState,
    now: DateTime<Utc>,
    size: UploadBucketSize,
    cloud: Option<Coverage>,
    offsets: &BTreeMap<String, kaya_core::usage_stats::EventFileWatermark>,
) {
    let Some(starts) = state.disabled_event_offsets.take() else {
        start_stable_event_boundary(state, now, size, cloud, offsets);
        return;
    };
    for (file, watermark) in offsets {
        let start = starts
            .get(file)
            .filter(|start| start.file_id == watermark.file_id)
            .map_or(0, |start| start.offset);
        let end = watermark.offset;
        if end != start {
            let start = if end > start { start } else { 0 };
            state
                .event_exclusions
                .entry(file.clone())
                .or_default()
                .push(kaya_core::usage_stats::EventByteRange {
                    start,
                    end,
                    file_id: Some(watermark.file_id.clone()),
                });
        }
    }
}

/// 通过预览scope持锁复验后的明确同意。v1解码已强制变为隔离态，
/// 此处不得用旧字段形状追认v1历史。可信同账号ToggleOff恢复回填；
/// AccountChange/LegacyUnverified保留历史隔离，另需明确history动作。
/// 这些边界保留稳定 device，优先使用授权 coverage 的云端时间，离线则待首个同步 coverage；
/// 撤销新窗口轮换device。同设备后续授权不抬高events_not_before；
/// 所有窗口仍受只升不降的revocation_floor限制。
#[cfg(test)]
pub fn enable_after_consent(
    state: &mut PersistedUploadState,
    account_id: &str,
    now: DateTime<Utc>,
    size: UploadBucketSize,
) {
    enable_after_consent_with_coverage(state, account_id, now, size, None, &BTreeMap::new());
}

fn enable_after_consent_with_coverage(
    state: &mut PersistedUploadState,
    account_id: &str,
    now: DateTime<Utc>,
    size: UploadBucketSize,
    cloud: Option<Coverage>,
    event_offsets: &BTreeMap<String, kaya_core::usage_stats::EventFileWatermark>,
) {
    state.evidence_epoch = uuid::Uuid::new_v4().to_string();
    if state.revoked || state.revocation_pending {
        // 撤销后重新同意 = 新设备 + 隔离重定基(不复用旧设备的连续性)。
        reenable_after_revoke_with_coverage(state, now, size, cloud, event_offsets);
        state.account_id = Some(account_id.to_string());
        return;
    }
    if state.backfill_suppressed || (!state.enabled && state.backfill_done) {
        let legacy_v1_toggle =
            state.consent_version.as_deref() == Some(LEGACY_V1_CONSENT_VERSION) && !state.enabled;
        if state.backfill_suppressed
            && state.backfill_suppression_reason.is_none()
            && !legacy_v1_toggle
        {
            state.backfill_suppression_reason = Some(
                if state.consent_version.as_deref() == Some(LEGACY_V1_CONSENT_VERSION) {
                    BackfillSuppressionReason::Revoked
                } else {
                    BackfillSuppressionReason::AccountChange
                },
            );
        }
        match state.backfill_suppression_reason {
            // **身份隔离**(换账号 / 撤销)⇒ 保持隔离:不回填旧身份历史;
            // 事件下界 = 授权当下。真实账号 / legacy 边界跳过未完成桶，
            // 边界完成后的同身份重开则继续当前桶完整累计值。
            //
            // ⚠ 事件下界**只保持或提前,不得抬高**:同一身份后续再次
            // 授权(关开关 → 重开)若把下界从 T1 抬到 T2,窗口下界就前移
            // ⇒ 同一小时桶重发时只聚合 [T2, …) 的事件 ⇒ **累计值变小** ⇒
            // 服务端按覆盖语义写入后,**已上传的 [T1,T2) 用量被抹掉**。
            Some(BackfillSuppressionReason::AccountChange)
            | Some(BackfillSuppressionReason::Revoked)
            | Some(BackfillSuppressionReason::LegacyUnverified) => {
                state.backfill_suppressed = true;
                let starts_boundary = state.events_not_before.is_none();
                if starts_boundary {
                    start_stable_event_boundary(state, now, size, cloud, event_offsets);
                } else if state.device_boundary_pending && cloud.is_some() {
                    if state.backfill_suppression_reason == Some(BackfillSuppressionReason::Revoked)
                    {
                        let cov = cloud.unwrap();
                        state.event_exclusions = exclusions_from_offsets(event_offsets);
                        state.revocation_event_exclusions = state.event_exclusions.clone();
                        state.revocation_event_exclusions_captured = true;
                        state.event_exclusions_captured = true;
                        state.event_clock_corrections.clear();
                        state.events_not_before = Some(cov.server_time);
                        state.cursor = Some(cov.bucket_size.floor(cov.server_time));
                        state.bucket_size = Some(cov.bucket_size);
                        state.device_boundary_pending = false;
                        state.disabled_event_offsets = None;
                        state.last_sync_at = None;
                    } else {
                        start_stable_event_boundary(state, now, size, cloud, event_offsets);
                    }
                } else if state.enabled {
                    // 已 enabled 的同意版本更新不是一次关闭重开；保留尚未同步的
                    // 授权游标和排除区间，不得把现存事件重新归为授权前内容。
                } else {
                    finish_disabled_event_boundary(state, now, size, cloud, event_offsets);
                }
            }
            // 当前可信schema2同账号关闭/无隔离原因状态恢复范围内回填资格。
            // 真实v1已转换为带原因的隔离态，不会凭旧consent落入此分支。
            // 重置回填标记后按新到旧回填，仍受持久revocation_floor限制。
            Some(BackfillSuppressionReason::ToggleOff) | None => {
                state.backfill_done = false;
                state.backfill_suppressed = false;
                state.backfill_suppression_reason = None;
                state.events_not_before = None;
                state.device_boundary_pending = false;
                state.disabled_event_offsets = None;
                // 游标重定到**当前桶起点**(不再等下一整点)—— 回填窗口
                // 不看游标,但回填成功后游标要落到当前桶起点(累计语义)。
                state.cursor = Some(size.floor(now));
            }
        }
    }
    state.enabled = true;
    state.account_id = Some(account_id.to_string());
    state.consent_version = Some(USAGE_UPLOAD_CONSENT_VERSION.to_string());
}

/// 同意闸:当前状态**是否允许上传**。
///
/// 已开启、当前同意、无撤销/待重新授权、账号已绑定且迁移不在pending。
/// 矛盾态(`revoked && enabled`)在这里天然判否。
pub fn consent_is_current(state: &PersistedUploadState) -> bool {
    state.enabled
        && !state.revoked
        && !state.revocation_pending
        && state.migration_receipt.as_ref().is_none_or(|r| r.verified)
        && state.consent_version.as_deref() == Some(USAGE_UPLOAD_CONSENT_VERSION)
        && state.account_id.is_some()
}

/// 账号切换:停止上传,游标推到下一个桶边界,保留稳定设备身份。
///
/// - 云端桶键已有 user_id，账号隔离不需要更换 device_id；清空旧事件下界，
///   防止 A→B→A 沿用旧授权范围。
/// - 重新同意时优先用授权 coverage 记录云端事件下界与桶边界，离线则由首个同步 coverage 重定基，
///   避免新-only 半截桶覆盖旧累计值；显式完整历史回填仍在原设备上覆盖。
/// - 旧账号的同意同时作废(必须重新同意)。回填抑制闩置位:换过账号
///   之后不得再自动回填旧账号的历史(哪怕之后桶粒度变化)。
pub fn disable_for_account_change(
    state: &mut PersistedUploadState,
    account_id: &str,
    now: DateTime<Utc>,
    size: UploadBucketSize,
) {
    state.evidence_epoch = uuid::Uuid::new_v4().to_string();
    state.enabled = false;
    state.account_id = Some(account_id.to_string());
    state.consent_version = None;
    state.last_sync_at = None;
    // `ceil` = 当前桶的**排他结束边界**:关闭期间的事件落在
    // [now, ceil(now)) 里,会被这次推进跳过(已有更高水位时不回退)。
    state.cursor = Some(next_bucket_cursor(state, now, size));
    state.backfill_done = true;
    state.bucket_size = Some(size);
    state.backfill_suppressed = true;
    state.backfill_suppression_reason = Some(if state.revocation_pending {
        BackfillSuppressionReason::Revoked
    } else {
        BackfillSuppressionReason::AccountChange
    });
    state.device_boundary_pending = true;
    // 设备 id 是稳定的安装标识；账号归属由云端 user_id 与本机授权窗口承担。
    state.events_not_before = None;
    state.disabled_event_offsets = None;
}

/// **观察账号**(与「是否已同意上传」无关)。
///
/// - **首次观察**只建立账号基线。是否存在历史不再决定回填资格;
///   由用户看到的 v2 数据范围预览与 `set_enabled` 的授权转换决定。
/// - **账号变化**(A → B)仍走 [`disable_for_account_change`]:停上传 +
///   作废旧同意 + 游标推到下一桶边界 + 置带回填抑制原因的闩，设备 id
///   保持稳定。
///
/// 返回 `true` = 状态确实变了(需要写盘 / 发状态事件)。
fn observe_account(
    state: &mut PersistedUploadState,
    account_id: &str,
    now: DateTime<Utc>,
    size: UploadBucketSize,
) -> bool {
    match state.account_id.as_deref() {
        None => {
            state.account_id = Some(account_id.to_string());
            true
        }
        Some(current) if current != account_id => {
            disable_for_account_change(state, account_id, now, size);
            true
        }
        Some(_) => false,
    }
}

/// 撤销:停止上传并标记已撤销。
///
/// **不换设备 id** —— 只有用户显式重新同意才生成新的(否则一次撤销
/// 会连带丢掉「同一台设备」的统计连续性)。同意同时作废;回填抑制闩
/// 置位(撤销后不得回填旧历史)。
pub fn disable_for_revoke(state: &mut PersistedUploadState) {
    state.evidence_epoch = uuid::Uuid::new_v4().to_string();
    state.revocation_pending = true;
    state.enabled = false;
    state.revoked = true;
    state.consent_version = None;
    state.backfill_suppressed = true;
    state.backfill_suppression_reason = Some(BackfillSuppressionReason::Revoked);
    state.disabled_event_offsets = None;
}

/// 撤销后**显式重新同意**:生成新设备 id,重定基到当前桶起点。
///
/// 新设备 id ⇒ 服务端看到的是一台「新设备」,历史不会自动接续;游标
/// 重定到**当前桶起点**(`floor(now)`)⇒ 重新同意后的当前桶新事件
/// **立即**可上传(不等下一整点)。回填抑制闩保持置位(撤销前的历史
/// 永不回填),`events_not_before` 记下授权当下 ⇒ 撤销前的历史**永不
/// 外传**。
///
/// ⚠ **必须显式写回 `revoked` 抑制原因**:旧版状态文件可能只有
/// `revoked=true` + `backfill_suppressed=true` 而**没有原因**
/// (`backfill_suppression_reason` 缺省 `None`)。若这里不写,原因会
/// 一直是「无原因」⇒ 随后的**关开关**(`disable_toggle`)会把原因覆写成
/// `toggle_off` ⇒ 再**重开**时被误判成「同账号重开」⇒ 解除抑制 +
/// 重置回填标记 ⇒ 30 天回填把**撤销前**的历史重新拖上云 —— 撤销隔离
/// 被复活。写回后 `disable_toggle` 的「不覆盖身份隔离原因」闸与
/// `enable_after_consent` 的身份隔离分支都能正确识别它。
///
/// ⚠ **事件下界可重设(与「同身份只保持或提前」不冲突)**:撤销后重新
/// 同意会**轮换 device_id** ⇒ 新设备身份 ⇒ 事件下界属于新身份,可
/// 直接重设为授权当下(旧下界属于旧设备身份)。同设备身份缩桶的风险
/// 只存在于「不换身份的重复授权」路径(见 [`enable_after_consent`])。
#[cfg(test)]
pub fn reenable_after_revoke(
    state: &mut PersistedUploadState,
    now: DateTime<Utc>,
    size: UploadBucketSize,
) {
    reenable_after_revoke_with_coverage(state, now, size, None, &BTreeMap::new());
}

fn reenable_after_revoke_with_coverage(
    state: &mut PersistedUploadState,
    now: DateTime<Utc>,
    size: UploadBucketSize,
    cloud: Option<Coverage>,
    event_offsets: &BTreeMap<String, kaya_core::usage_stats::EventFileWatermark>,
) {
    let (authorized_at, size, pending) = match cloud {
        Some(cov) => (cov.server_time, cov.bucket_size, false),
        None => (now, size, true),
    };
    state.evidence_epoch = uuid::Uuid::new_v4().to_string();
    state.revocation_floor = Some(
        state
            .revocation_floor
            .map_or(authorized_at, |floor| floor.max(authorized_at)),
    );
    state.revocation_pending = false;
    state.device_id = new_device_id();
    state.device_boundary_pending = pending;
    state.enabled = true;
    state.revoked = false;
    state.consent_version = Some(USAGE_UPLOAD_CONSENT_VERSION.to_string());
    state.last_sync_at = None;
    // 新设备可上传授权后的当前桶；离线授权等首个 coverage 再确定该下界。
    state.events_not_before = Some(authorized_at);
    state.cursor = Some(size.floor(authorized_at));
    state.event_exclusions = exclusions_from_offsets(event_offsets);
    state.revocation_event_exclusions = state.event_exclusions.clone();
    state.revocation_event_exclusions_captured = true;
    state.event_exclusions_captured = true;
    // 旧设备的归正与开放桶标记属于撤销前身份；新设备重新建立累计序列。
    state.event_clock_corrections.clear();
    state.event_bucket_exclusions.clear();
    state.disabled_event_offsets = None;
    state.backfill_done = true;
    state.bucket_size = Some(size);
    state.backfill_suppressed = true;
    // 抑制原因:**显式写回 `revoked`**(旧版无原因状态必须在这里补齐,
    // 否则后续「关开关 → 重开」会把它变成同账号重开 ⇒ 撤销隔离失效)。
    state.backfill_suppression_reason = Some(BackfillSuppressionReason::Revoked);
}

/// 状态文件路径(`~/.kaya/usage/upload-<部署>.json`;HOME 缺失时 None)。
///
/// **按部署分文件**(2026-10-30 修复「更新后上传被静默关闭 / 设备 id
/// 虚增 / 30 天历史不传」):上传身份 = **云端部署 × 账号 × 机器**。
/// 同一台机器上可能同时装着 CN 与 Intl 两个 kaya —— 两者是**独立的用户
/// 服务与云端账号**(`auth_region::users_base`:cn = www.yunhouai.com,
/// intl = api.yhai.dev),却共用过同一份状态文件 ⇒ 账号 id 来回翻转 ⇒
/// 每次翻转都被判成「换账号」⇒
/// ① 上传被**静默关闭**(同意作废,用户无感知,需重新点同意);
/// ② 每次翻转都**换一个新 `device_id`**(云端控制台的设备数虚增:两台
///    机器四台设备);
/// ③ 30 天回填被**永久抑制**(历史永远不传,而界面照常显示「已同步」)。
///
/// 按部署分文件后,两个部署各自持有独立的同意 / 游标 / 设备身份,
/// 互不干扰;真正的换号(同部署内换账号)仍按既有语义隔离。
pub fn state_path(region: crate::auth_region::Region) -> Option<PathBuf> {
    kaya_core::usage_stats::usage_dir().map(|dir| dir.join(state_file_name(region)))
}

/// 锁文件路径(`~/.kaya/usage/upload-<部署>.lock`;HOME 缺失时 None)。
///
/// **按部署分**(与状态文件同口径):锁只防**同部署**的并发同步 ——
/// 跨部署各跑各的,不必互相排队(不同云端、不同游标)。
pub fn lock_path(region: crate::auth_region::Region) -> Option<PathBuf> {
    kaya_core::usage_stats::usage_dir().map(|dir| dir.join(lock_file_name(region)))
}

/// 部署维度的文件名词缀(`cn` / `intl`)。
fn deployment_slug(region: crate::auth_region::Region) -> &'static str {
    match region {
        crate::auth_region::Region::Cn => "cn",
        crate::auth_region::Region::Intl => "intl",
    }
}

/// 状态文件名(`upload-cn.json` / `upload-intl.json`)。
pub fn state_file_name(region: crate::auth_region::Region) -> String {
    format!("upload-{}.json", deployment_slug(region))
}

/// 锁文件名(`upload-cn.lock` / `upload-intl.lock`)。
pub fn lock_file_name(region: crate::auth_region::Region) -> String {
    format!("upload-{}.lock", deployment_slug(region))
}

/// **旧版**共享状态文件(未按部署分)—— 只作为**一次性迁移源**。
///
/// 它是两个部署共用的那一份文件 ⇒ 其中的账号绑定 / 抑制闩都可能是
/// **跨部署翻转**的产物；账号相同仅用于保守映射，不能据此证明历史归属。
/// 双部署同源读回证明齐全后替换为无身份tombstone。
pub fn legacy_state_path() -> Option<PathBuf> {
    kaya_core::usage_stats::usage_dir().map(|dir| dir.join(STATE_FILE_NAME))
}

/// 读状态。
///
/// - **缺文件** ⇒ 默认态(关闭、待首次同意)—— 不是错误;
/// - **读错误 / JSON 损坏 / 版本不认识 / 设备 id 形状非法 / 矛盾态**
///   ⇒ fail-closed(未来版本为固定升级错误，其余为`StateInvalid`)。
///
/// 绝不 `unwrap_or_default()`:损坏状态下重建默认态并继续上传,会把
/// 旧账号 / 旧维度的桶混进新上传(账号隔离与撤销隔离都靠这个状态)。
///
/// 矛盾态 `revoked && enabled`(撤销了却仍在上传)一律 fail-closed:
/// 这种状态没法解释「用户到底同意没」,继续上传就是把撤销当没发生。
pub fn load_state(path: &Path) -> Result<PersistedUploadState, UploadError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PersistedUploadState::disabled_default())
        }
        Err(_) => return Err(UploadError::StateInvalid),
    };
    decode_state(&bytes)
}

/// v1 同形字段不能恢复身份来源；迁移仅设隔离，历史授权仍需独立动作。
fn decode_state(bytes: &[u8]) -> Result<PersistedUploadState, UploadError> {
    let shape: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| UploadError::StateInvalid)?;
    if shape
        .get("version")
        .and_then(|v| v.as_u64())
        .is_some_and(|v| v != 1 && v != u64::from(STATE_VERSION))
    {
        return Err(UploadError::Permanent("usage_upload_state_unsupported"));
    }
    let mut state: PersistedUploadState =
        serde_json::from_slice(bytes).map_err(|_| UploadError::StateInvalid)?;
    if state.version == 1 {
        if !is_valid_device_id(&state.device_id) || (state.revoked && state.enabled) {
            return Err(UploadError::StateInvalid);
        }
        state.version = STATE_VERSION;
        state.migration_receipt = None;
        use sha2::{Digest, Sha256};
        state.evidence_epoch = uuid::Uuid::from_slice(&Sha256::digest(bytes)[..16])
            .map_err(|_| UploadError::StateInvalid)?
            .to_string();
        state.enabled = false;
        state.consent_version = None;
        state.backfill_done = true;
        state.backfill_suppressed = true;
        state.events_not_before = None;
        state.revocation_floor = None;
        state.device_boundary_pending = true;
        state.revocation_pending = state.revoked
            || state.backfill_suppression_reason == Some(BackfillSuppressionReason::Revoked);
        state.backfill_suppression_reason = Some(if state.revocation_pending {
            BackfillSuppressionReason::Revoked
        } else if state.backfill_suppression_reason
            == Some(BackfillSuppressionReason::AccountChange)
        {
            BackfillSuppressionReason::AccountChange
        } else {
            BackfillSuppressionReason::LegacyUnverified
        });
    }
    validate_state(&state)?;
    Ok(state)
}

/// 状态文件的**形状校验**(版本 / 设备 id / 矛盾态)。
///
/// 单独抽出来是为了让**迁移源**(旧版共享状态文件)走同一道闸 ——
/// 迁移不能把一份非法状态搬进新文件。
fn validate_state(state: &PersistedUploadState) -> Result<(), UploadError> {
    if state.version != STATE_VERSION || uuid::Uuid::parse_str(&state.evidence_epoch).is_err() {
        return Err(UploadError::StateInvalid);
    }
    if !is_valid_device_id(&state.device_id) {
        return Err(UploadError::StateInvalid);
    }
    if state.revoked && state.enabled {
        return Err(UploadError::StateInvalid);
    }
    if let Some(receipt) = &state.migration_receipt {
        let hash = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if receipt.schema != 1
            || !matches!(receipt.deployment.as_str(), "cn" | "intl")
            || !hash(&receipt.source_digest)
            || !hash(&receipt.target_digest)
            || !matches!(receipt.disposition.as_str(), "copied" | "mismatch_isolated")
        {
            return Err(UploadError::StateInvalid);
        }
    }
    Ok(())
}

/// 写状态(目录 0700 + 文件 0600 + 原子写)。
pub fn save_state(path: &Path, state: &PersistedUploadState) -> Result<(), UploadError> {
    save_state_with(&NativeMigrationIo, path, state)
}

/// 窄文件接缝，故障测试只注入本次迁移/退休，不改变全局文件系统或HOME。
trait MigrationIo {
    fn read(&self, path: &Path) -> std::io::Result<Vec<u8>>;
    fn write_atomic(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()>;
}
struct NativeMigrationIo;
impl MigrationIo for NativeMigrationIo {
    fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        std::fs::read(path)
    }
    fn write_atomic(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            kaya_core::data_root::create_dir_all_0700(dir).map_err(std::io::Error::other)?;
        }
        kaya_core::memory::store::write_atomic_0600(path, bytes)
    }
}
fn write_verified(io: &dyn MigrationIo, path: &Path, bytes: &[u8]) -> Result<(), UploadError> {
    io.write_atomic(path, bytes)
        .map_err(|_| UploadError::StateIo)?;
    if io.read(path).map_err(|_| UploadError::StateIo)? != bytes {
        return Err(UploadError::StateIo);
    }
    Ok(())
}
fn save_state_with(
    io: &dyn MigrationIo,
    path: &Path,
    state: &PersistedUploadState,
) -> Result<(), UploadError> {
    validate_state(state)?;
    let bytes = serde_json::to_vec(state).map_err(|_| UploadError::StateInvalid)?;
    write_verified(io, path, &bytes)
}
fn digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}
fn migration_payload_digest(state: &PersistedUploadState) -> Result<String, UploadError> {
    let mut payload = state.clone();
    payload.migration_receipt = None;
    Ok(digest(
        &serde_json::to_vec(&payload).map_err(|_| UploadError::StateInvalid)?,
    ))
}
fn target_deployment(path: &Path) -> Option<&'static str> {
    match path.file_name()?.to_str()? {
        "upload-cn.json" => Some("cn"),
        "upload-intl.json" => Some("intl"),
        _ => None,
    }
}
const RETIRED_SOURCE: &[u8] = br#"{"version":3,"retired_usage_state":true}"#;
fn is_retired_source(bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(bytes).ok()
        == Some(serde_json::json!({"version":3,"retired_usage_state":true}))
}
fn load_legacy_state(path: &Path) -> Result<Option<PersistedUploadState>, UploadError> {
    match std::fs::read(path) {
        Ok(bytes) if is_retired_source(&bytes) => Ok(None),
        Ok(bytes) => decode_state(&bytes).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(UploadError::StateInvalid),
    }
}

/// 从原源构造保守目标；pending重试时的授权证据代际必须沿用原事务。
/// 账号不匹配只重置授权，设备 id 与供应商首见映射都保持安装级连续。
fn migration_target(legacy: &PersistedUploadState, account: &str) -> PersistedUploadState {
    if legacy.account_id.as_deref() != Some(account) {
        let mut state = PersistedUploadState::disabled_default();
        state.device_id = legacy.device_id.clone();
        state.provider_keys = legacy.provider_keys.clone();
        state.device_boundary_pending = true;
        state.account_id = Some(account.to_string());
        state.backfill_done = true;
        state.backfill_suppressed = true;
        state.revocation_floor = legacy.revocation_floor;
        state.revocation_event_exclusions = legacy.revocation_event_exclusions.clone();
        state.event_bucket_exclusions = legacy.event_bucket_exclusions.clone();
        state.revocation_event_exclusions_captured = legacy.revocation_event_exclusions_captured;
        state.revocation_pending = legacy.revocation_pending || legacy.revoked;
        state.backfill_suppression_reason = Some(if state.revocation_pending {
            BackfillSuppressionReason::Revoked
        } else {
            BackfillSuppressionReason::AccountChange
        });
        state
    } else {
        let mut state = legacy.clone();
        state.migration_receipt = None;
        if state.consent_version.is_none() {
            state.enabled = false;
        }
        state
    }
}

/// 必须持legacy→target锁。无receipt的既有target绝不补造来源证明。
fn migrate_legacy_state(
    legacy_path: &Path,
    target_path: &Path,
    account: &str,
) -> Result<bool, UploadError> {
    migrate_legacy_state_with(&NativeMigrationIo, legacy_path, target_path, account)
}
fn migrate_legacy_state_with(
    io: &dyn MigrationIo,
    legacy_path: &Path,
    target_path: &Path,
    account: &str,
) -> Result<bool, UploadError> {
    let existing = match io.read(target_path) {
        Ok(bytes) => Some(decode_state(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err(UploadError::StateInvalid),
    };
    if existing
        .as_ref()
        .is_some_and(|s| s.migration_receipt.as_ref().is_none_or(|r| r.verified))
    {
        return Ok(false);
    }
    let bytes = match io.read(legacy_path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && existing.is_none() => {
            return Ok(false)
        }
        Err(_) => return Err(UploadError::StateInvalid),
    };
    if is_retired_source(&bytes) {
        return if existing.is_none() {
            Ok(false)
        } else {
            Err(UploadError::StateInvalid)
        };
    }
    let legacy = decode_state(&bytes)?;
    let source_digest = digest(&bytes);
    let mut state = if let Some(mut pending) = existing {
        let receipt = pending
            .migration_receipt
            .take()
            .ok_or(UploadError::StateInvalid)?;
        let pending_account = pending
            .account_id
            .as_deref()
            .ok_or(UploadError::StateInvalid)?;
        let copied = legacy.account_id.as_deref() == Some(pending_account);
        let mut expected = migration_target(&legacy, pending_account);
        if !copied {
            expected.device_id = pending.device_id.clone();
            expected.evidence_epoch = pending.evidence_epoch.clone();
            // 旧版 mismatch pending 的 boundary 默认为 false、供应商映射为空；
            // 必须按原事务读回，不能让新默认值改变 receipt 对应的 payload。
            expected.device_boundary_pending = pending.device_boundary_pending;
            expected.provider_keys = pending.provider_keys.clone();
        }
        if receipt.schema != 1
            || Some(receipt.deployment.as_str()) != target_deployment(target_path)
            || receipt.source_digest != source_digest
            || receipt.target_digest != migration_payload_digest(&pending)?
            || receipt.disposition
                != if copied {
                    "copied"
                } else {
                    "mismatch_isolated"
                }
            || pending != expected
        {
            return Err(UploadError::StateInvalid);
        }
        pending.migration_receipt = Some(receipt);
        pending
    } else {
        let mut target = migration_target(&legacy, account);
        if let Some(deployment) = target_deployment(target_path) {
            target.migration_receipt = Some(MigrationReceipt {
                schema: 1,
                deployment: deployment.to_string(),
                source_digest,
                target_digest: migration_payload_digest(&target)?,
                disposition: if legacy.account_id.as_deref() == Some(account) {
                    "copied"
                } else {
                    "mismatch_isolated"
                }
                .to_string(),
                verified: false,
            });
        }
        // 先持久提交完整待迁移目标，再真实读回；未完成前consent闸拒绝网络。
        save_state_with(io, target_path, &target)?;
        target
    };
    // 初次及重试均再次读回完整payload，不能仅凭pending/文件存在宣布完成。
    let observed = decode_state(&io.read(target_path).map_err(|_| UploadError::StateIo)?)?;
    if observed != state {
        return Err(UploadError::StateIo);
    }
    if state
        .migration_receipt
        .as_ref()
        .is_some_and(|receipt| receipt.disposition == "mismatch_isolated")
    {
        // 回执继续证明旧 pending 的原始字节，但验证完成后不得让旧事务
        // 临时轮换的设备/空映射成为安装身份，否则显式历史回填仍会双计。
        state.device_id = legacy.device_id.clone();
        state.provider_keys = legacy.provider_keys.clone();
        state.device_boundary_pending = true;
    }
    if let Some(receipt) = &mut state.migration_receipt {
        receipt.verified = true;
        save_state_with(io, target_path, &state)?;
    }
    Ok(true)
}

/// 退休只在所有目标锁释放后调用；固定旧共享→CN→Intl顺序，全部非阻塞。
fn try_retire_legacy_source(path: &Path) -> Result<bool, UploadError> {
    try_retire_legacy_source_with(&NativeMigrationIo, path)
}
fn try_retire_legacy_source_with(io: &dyn MigrationIo, path: &Path) -> Result<bool, UploadError> {
    let dir = path.parent().ok_or(UploadError::StateInvalid)?;
    let mut legacy_lock = UploadFileLock::open(&path.with_extension("lock"))?;
    let _legacy = legacy_lock.try_write()?;
    let mut cn_lock = UploadFileLock::open(&dir.join("upload-cn.lock"))?;
    let _cn = cn_lock.try_write()?;
    let mut intl_lock = UploadFileLock::open(&dir.join("upload-intl.lock"))?;
    let _intl = intl_lock.try_write()?;
    let bytes = match io.read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(UploadError::StateInvalid),
    };
    if is_retired_source(&bytes) {
        return Ok(false);
    }
    decode_state(&bytes)?;
    let source_digest = digest(&bytes);
    for deployment in ["cn", "intl"] {
        let target = dir.join(format!("upload-{deployment}.json"));
        let state = match io.read(&target) {
            Ok(bytes) => decode_state(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err(UploadError::StateInvalid),
        };
        let Some(receipt) = state.migration_receipt else {
            return Ok(false);
        };
        if !receipt.verified
            || receipt.schema != 1
            || receipt.deployment != deployment
            || receipt.source_digest != source_digest
            || receipt.target_digest.len() != 64
            || !matches!(receipt.disposition.as_str(), "copied" | "mismatch_isolated")
        {
            return Ok(false);
        }
    }
    // 留无身份文件阻止旧版把“文件缺失”当首次安装；不生成备份，不承诺磁盘取证擦除。
    write_verified(io, path, RETIRED_SOURCE)?;
    Ok(true)
}

fn with_migration_locks<T>(
    legacy: &Path,
    target_lock: &Path,
    f: impl FnOnce() -> Result<T, UploadError>,
) -> Result<T, UploadError> {
    let legacy_lock = legacy.with_extension("lock");
    with_upload_lock(&legacy_lock, || {
        if legacy_lock == target_lock {
            f()
        } else {
            with_upload_lock(target_lock, f)
        }
    })
}

/// 当前schema2中主动关闭不误报版本暂停；v1文件已经由decode_state
/// 转为LegacyUnverified并清consent，不能靠旧开关形状走此显示分支。
fn user_turned_off_deliberately(state: &PersistedUploadState) -> bool {
    if state.backfill_suppression_reason == Some(BackfillSuppressionReason::ToggleOff) {
        return true;
    }
    !state.enabled && state.consent_version.as_deref() == Some(LEGACY_V1_CONSENT_VERSION)
}

/// 上传同步的文件锁(flock / LockFileEx 语义)。
/// 锁只防**kaya 协作进程**:同机两个 kaya 进程不会并发跑同一轮同步。
/// 它不是防恶意写入的机制(别把它当安全边界)。
pub struct UploadFileLock {
    inner: fd_lock::RwLock<File>,
}

impl UploadFileLock {
    /// 打开(或创建)锁文件;父目录按 0700 建。
    pub fn open(path: &Path) -> Result<Self, UploadError> {
        if let Some(dir) = path.parent() {
            kaya_core::data_root::create_dir_all_0700(dir).map_err(|_| UploadError::StateIo)?;
        }
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(path).map_err(|_| UploadError::StateIo)?;
        Ok(Self {
            inner: fd_lock::RwLock::new(file),
        })
    }

    /// 尝试取写锁(非阻塞):被占 ⇒ `UploadError::Locked`。
    ///
    /// 拿到的 guard 借用本结构,必须与它同作用域存活(跨 `.await`
    /// 持有没问题:guard 是 `Send`)。
    pub fn try_write(&mut self) -> Result<fd_lock::RwLockWriteGuard<'_, File>, UploadError> {
        match self.inner.try_write() {
            Ok(guard) => Ok(guard),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Err(UploadError::Locked),
            Err(_) => Err(UploadError::StateIo),
        }
    }
}

/// 在锁内跑一段同步流程。
///
/// 锁范围必须覆盖「锁内重读状态 → 聚合 → 全部 HTTP → 写回游标」——
/// 任何一段跑到锁外都会让两个进程用同一个旧游标各发一轮(服务端按
/// 覆盖语义处理,重复发同一批桶不算错,但会白耗额度并让游标推进错乱)。
///
/// 同步闭包版本;需要跨 `.await` 持锁时,直接用 [`UploadFileLock`]:
/// `let mut lock = UploadFileLock::open(p)?; let _guard = lock.try_write()?;`
/// 两个局部变量同在 async fn 作用域即可。
pub fn with_upload_lock<T>(
    lock_path: &Path,
    f: impl FnOnce() -> Result<T, UploadError>,
) -> Result<T, UploadError> {
    let mut lock = UploadFileLock::open(lock_path)?;
    let _guard = lock.try_write()?;
    f()
}

// ---------------------------------------------------------------------------
// HTTP 层(云端上传)与一轮同步编排
// ---------------------------------------------------------------------------

/// 单次 HTTP 请求超时(10s;与项目其它出站一致)。
const HTTP_TIMEOUT_SECS: u64 = 10;

/// 响应体读取上限(64 KiB)—— 超过即判非法响应(不无限读)。
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// 429 缺 `Retry-After` 头时的保守退避秒数。
const DEFAULT_RETRY_AFTER_SECS: u64 = 60;

/// 429 `Retry-After` 的钳制上限(秒)。
///
/// 服务端给的等待时间不得无上限:天文数字会让
/// `Utc::now() + Duration::seconds(u64 as i64)` 溢出 panic —— 持锁
/// 期间 panic 会毒化 runtime 互斥锁,`SyncingReset` 的 Drop 兜底再
/// panic 一次就是进程 abort;退一步说,无上限的等待也会让退避 / 单批
/// 等待挂到不可用的时长。超过 1 小时一律按 1 小时等。
const MAX_RETRY_AFTER_SECS: u64 = 3600;

/// 单批 429 的**等待次数上限**。
///
/// 「只重发当前批」若不限次,一个持续 429 的部署(或异常服务端)会让
/// 一轮同步永远卡在 `Retry-After` 等待里:跨进程锁与「同步中」状态
/// 一直被占,单轮资源无界。60 次 × 单次 ≤1h 足够盖过契约的
/// 10 请求/分钟回填限流;超限 ⇒ 上抛**可重试**的 429(走引擎退避
/// 阶梯,下一轮重发整轮累计桶 —— 幂等安全),而不是无限等待。
const MAX_429_WAITS_PER_BATCH: u32 = 60;

/// 本地聚合窗口的保留期硬顶(天)= 本地事件文件保留期
/// ([`kaya_core::usage_stats::USAGE_KEEP_DAYS`])。
///
/// 本地只留 180 天事件,云端报更长的保留期也不会有更多数据可传;不
/// 钳制的话,「保留期一百万天」会把聚合的逐日扫描拉成百万次迭代
/// (期间持跨进程锁),`u64 → u32` 截断还会把超大值绕回小值。
const MAX_RETENTION_DAYS: u32 = kaya_core::usage_stats::USAGE_KEEP_DAYS;

/// 解析并钳制 `Retry-After` 秒数到 `1..=MAX_RETRY_AFTER_SECS`。
///
/// 两个消费点都要求值有界:退避计算(`Utc::now() + seconds`,溢出即
/// panic)与可取消等待(`Instant::now() + seconds`,同理)。`0` 兜底
/// 成 1s,避免紧密空转。
fn clamp_retry_after(seconds: u64) -> u64 {
    seconds.clamp(MIN_RETRY_AFTER_WAIT_SECS, MAX_RETRY_AFTER_SECS)
}

/// 服务端时间的合理性闸:不早于 2020-01-01,不晚于本机时钟 +1 天。
///
/// 被篡改 / 异常部署的 `server_time` 会把聚合窗口拉成天文区间(逐日
/// 扫描期间持跨进程锁、不观察取消闸);合理区间之外一律按
/// `invalid_response` 拒收(**纯函数**,便于测试)。
fn server_time_is_sane(server_time: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    // 2020-01-01T00:00:00Z(该常量时间戳必然合法)。
    let Some(earliest) = DateTime::from_timestamp(1_577_836_800, 0) else {
        return false;
    };
    let Some(latest) = now.checked_add_signed(Duration::days(1)) else {
        return false;
    };
    server_time >= earliest && server_time <= latest
}

/// 429 重试的**最小**等待秒数(服务端给 `0` 时兜底)—— 避免紧密空转。
const MIN_RETRY_AFTER_WAIT_SECS: u64 = 1;

/// coverage 缺 `retention_days` 时的兜底保留期(契约 §4.9 默认 180 天)。
const DEFAULT_RETENTION_DAYS: u32 = 180;

/// 上传状态事件名(前端订阅:`usage-upload:status`)。
pub const USAGE_UPLOAD_STATUS_EVENT: &str = "usage-upload:status";

/// access token 来源(生产 = 登录态;测试 = 固定替身)。
///
/// `force = true` 表示**绕过缓存强制刷新** —— 401 重放路径专用。
#[async_trait]
pub trait TokenProvider: Send + Sync {
    /// 取当前 access token。
    async fn token(&self, force: bool) -> Result<String, UploadError>;
}

/// 会话来源(当前登录账号 / 平台 / 应用版本)。
#[async_trait]
pub trait SessionSource: Send + Sync {
    /// 当前登录账号 id;`None` = 未登录(⇒ 零上传)。
    async fn account_id(&self) -> Option<String>;
    /// 平台标识(`macos` / `windows` / `linux`;契约 §4.8 只收这三种)。
    fn platform(&self) -> &'static str;
    /// 应用版本(契约 §4.8 `app_version`)。
    fn app_version(&self) -> String;
    /// 登录代际(每次登录 / 登出 +1)。
    ///
    /// 401(刷新后重放仍是 401)之后,worker 必须**等登录态变化**再自动
    /// 重试 —— 否则会对着一个已死的会话 tight loop 刷 401。代际变了
    /// 才有新的会话可试。
    ///
    /// 缺省实现恒 0(测试替身用):代际永不变 ⇒ 401 之后永不自愈。
    fn login_epoch(&self) -> u64 {
        0
    }
}

/// 状态事件发射器(生产接 Tauri 事件;测试 = 记录器)。
///
/// 载荷 = [`UsageUploadStatus`]:与 `usage_upload_get_status` **同形**
/// (前端一个类型通吃「查询」与「推送」)。轮次级的计数(桶数 / 接受数)
/// 只进 app_log,不进事件载荷。
pub trait StatusEmitter: Send + Sync {
    /// 发射一次上传状态。
    fn emit_status(&self, status: &UsageUploadStatus);
}

/// 云端 HTTP 客户端(只打 `/user/usage/tokens/*` 与 `/user/devices`)。
///
/// 硬边界:
/// - 应用级代理感知构造器(未启用代理时显式 Direct,不读环境变量)+
///   禁 redirect + 10s 超时;生产客户端按**代理代次**惰性重建 ——
///   启动期代理不可用不阻止 worker 启动,本轮按可重试错误跳过,
///   代次变化后下一轮自动换到新代理;
/// - 401 只**强制刷新一次**并重放**同一 body**(共用同一 helper);
/// - 刷新后的 token 在**本轮内**被后续请求复用(否则每个请求都
///   401 + 强制刷新一次);复用键 = 被替换掉的旧 token,不同 token
///   绝不串用;
/// - 错误里只有固定码,响应体 / token / base_url 一律不出。
#[async_trait]
trait ReplayGuard: Send + Sync {
    async fn check(&self) -> Result<(), UploadError>;
}

/// 按代理代次缓存的 reqwest client。
struct CachedHttp {
    generation: u64,
    client: reqwest::Client,
}

struct RoundReplayGuard {
    deps: SyncDeps,
    state: PersistedUploadState,
    account: String,
}

#[async_trait]
impl ReplayGuard for RoundReplayGuard {
    async fn check(&self) -> Result<(), UploadError> {
        if self.deps.cancelled() {
            return Err(UploadError::Cancelled);
        }
        ensure_generation(&self.deps, &self.state, &self.account).await?;
        if self.deps.cancelled() {
            return Err(UploadError::Cancelled);
        }
        Ok(())
    }
}

struct AuthorizationReplayGuard {
    deps: SyncDeps,
    account: String,
    login_epoch: u64,
}

#[async_trait]
impl ReplayGuard for AuthorizationReplayGuard {
    async fn check(&self) -> Result<(), UploadError> {
        if self.deps.cancelled()
            || self.deps.session.login_epoch() != self.login_epoch
            || self.deps.session.account_id().await.as_deref() != Some(self.account.as_str())
        {
            return Err(UploadError::Permanent("usage_upload_history_scope_changed"));
        }
        Ok(())
    }
}

pub struct CloudClient {
    /// 代理代次 → reqwest client。生产客户端在每次请求前比较
    /// `net::proxy::generation()`,变了就重建;eager 构造(测试)固定。
    http: Mutex<Option<CachedHttp>>,
    /// 构造参数(惰性重建时复用;与代理代次无关)。
    http_timeout: Option<std::time::Duration>,
    /// `true` = 生产惰性客户端(随代理代次重建);`false` = eager 测试客户端。
    refresh_http: bool,
    base_url: String,
    tokens: Arc<dyn TokenProvider>,
    /// 本轮 401 强制刷新得到的新 token:`(被替换的旧 token, 新 token)`。
    ///
    /// 键(旧 token)保证:只有「同一个 token 被 401 拒收」之后拿到的
    /// 新 token 才会被复用 —— 换账号 / 重新登录后的新 token 绝不串用
    /// 上一轮的陈旧 token。
    refreshed: Arc<Mutex<Option<(String, String)>>>,
    /// 每次 401 重放前复核本轮身份与取消状态;缺守卫时 fail-closed。
    replay_guard: Arc<Mutex<Option<Arc<dyn ReplayGuard>>>>,
}

impl CloudClient {
    /// 构造客户端(测试可传 wiremock URL;生产走 [`CloudClient::production`]）。
    #[cfg(test)]
    pub fn new(base_url: &str, tokens: Arc<dyn TokenProvider>) -> Result<Self, UploadError> {
        Self::with_timeout(
            base_url,
            tokens,
            Some(std::time::Duration::from_secs(HTTP_TIMEOUT_SECS)),
        )
    }

    /// 构造客户端(可指定**请求超时**;`None` = 不设超时)。
    ///
    /// eager 构造:立即按**当前**代理运行态建 client,建不出来就返回
    /// `client_build_failed`。测试用它固定 Direct / wiremock;生产不能用
    /// 它 —— 启动期代理可能还没就绪(见 [`CloudClient::production`])。
    ///
    /// ⚠ `None` 只给**测试**用:虚拟时钟(`tokio::time::pause`)下,
    /// reqwest 的请求超时定时器会随虚拟时钟**瞬时到期** ⇒ 在途请求
    /// 必失败(实测:reqwest + wiremock 在虚拟时钟下返回 `Network`)。
    /// 要跑「等 60s `Retry-After` 再重发」这类用例必须用无超时
    /// 客户端 —— 否则虚拟时钟一推进就把在途请求掐了。生产路径恒用
    /// 10s 超时。
    #[cfg(test)]
    pub fn with_timeout(
        base_url: &str,
        tokens: Arc<dyn TokenProvider>,
        timeout: Option<std::time::Duration>,
    ) -> Result<Self, UploadError> {
        let http =
            Self::build_http(timeout).map_err(|_| UploadError::Permanent("client_build_failed"))?;
        Ok(Self {
            http: Mutex::new(Some(CachedHttp {
                generation: kaya_core::net::proxy::generation(),
                client: http,
            })),
            http_timeout: timeout,
            refresh_http: false,
            base_url: base_url.trim_end_matches('/').to_string(),
            tokens,
            refreshed: Arc::new(Mutex::new(None)),
            replay_guard: Arc::new(Mutex::new(None)),
        })
    }

    /// 生产惰性客户端:构造期不读代理运行态,首个请求才建 client;
    /// 每个请求前比较代理代次,变了就重建(照 `LLMState::tavily_http`
    /// 的 generation cache 模式)。
    ///
    /// 代理不可用 ⇒ 本轮返回可重试的 [`UploadError::Network`](退避后
    /// 下一轮自动重试),**不会**把 worker 永久杀死。
    pub(crate) fn lazy_with_timeout(
        base_url: &str,
        tokens: Arc<dyn TokenProvider>,
        timeout: Option<std::time::Duration>,
    ) -> Self {
        Self {
            http: Mutex::new(None),
            http_timeout: timeout,
            refresh_http: true,
            base_url: base_url.trim_end_matches('/').to_string(),
            tokens,
            refreshed: Arc::new(Mutex::new(None)),
            replay_guard: Arc::new(Mutex::new(None)),
        }
    }

    fn build_http(timeout: Option<std::time::Duration>) -> Result<reqwest::Client, String> {
        let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        builder = match timeout {
            Some(t) => builder.timeout(t),
            // 无超时 ⇒ 连接池也不能留空闲超时定时器(虚拟时钟下同样会
            // 提前到期,把在途请求的连接掐掉)。
            None => builder.pool_idle_timeout(None),
        };
        kaya_core::net::proxy_reqwest::build_reqwest12_for(
            kaya_core::net::proxy::ProxyScope::Usage,
            builder,
        )
    }

    /// 当前代次的 client(生产客户端按需重建)。
    fn http(&self) -> Result<reqwest::Client, UploadError> {
        if !self.refresh_http {
            return self
                .http
                .lock()
                .unwrap()
                .as_ref()
                .map(|cached| cached.client.clone())
                .ok_or(UploadError::Permanent("client_build_failed"));
        }

        // 必须先取得缓存锁再读代次;等待同步锁期间代理也可能变化。
        let mut cache = self.http.lock().unwrap();
        let generation = kaya_core::net::proxy::generation();
        if let Some(cached) = cache.as_ref() {
            if cached.generation == generation {
                return Ok(cached.client.clone());
            }
        }
        // 代理不可用 ⇒ 可重试(Network走退避),构建/回填/返回不再二次等锁。
        let client = Self::build_http(self.http_timeout).map_err(|_| UploadError::Network)?;
        *cache = Some(CachedHttp {
            generation,
            client: client.clone(),
        });
        Ok(client)
    }

    /// **开始一轮**:清掉上一轮遗留的「刷新后 token」与重放守卫。
    ///
    /// 一轮同步开始时调用(锁内),保证本轮只复用**本轮**刷新出来的
    /// token,不会继承上一轮的。
    pub fn begin_round(&self) {
        *self.refreshed.lock().unwrap() = None;
        *self.replay_guard.lock().unwrap() = None;
    }

    fn set_replay_guard(&self, guard: Arc<dyn ReplayGuard>) {
        *self.replay_guard.lock().unwrap() = Some(guard);
    }

    /// 本轮实际使用的 token。
    ///
    /// 若本轮已因 401 强制刷新过(且调用方给的还是那个被拒的 token),
    /// 复用刷新后的 token —— 否则 register / 每一批 ingest 都会再吃一次
    /// 401 + 强制刷新。
    fn effective_token(&self, provided: &str) -> String {
        let guard = self.refreshed.lock().unwrap();
        match guard.as_ref() {
            Some((replaced, current)) if replaced == provided => current.clone(),
            _ => provided.to_string(),
        }
    }

    /// 生产客户端(基址 = users 服务 origin;region × staging 决定)。
    ///
    /// **惰性**:不在此处读取代理运行态 —— 启动期代理未就绪 / 配置损坏
    /// 不能让上传 worker 起不来。
    pub fn production(
        region: crate::auth_region::Region,
        staging: bool,
        tokens: Arc<dyn TokenProvider>,
    ) -> Self {
        Self::lazy_with_timeout(
            crate::auth_region::users_base(region, staging),
            tokens,
            Some(std::time::Duration::from_secs(HTTP_TIMEOUT_SECS)),
        )
    }

    /// 取当前 access token(`force = true` 绕过缓存强制刷新)。
    pub async fn access_token(&self, force: bool) -> Result<String, UploadError> {
        self.tokens.token(force).await
    }

    fn build(
        http: &reqwest::Client,
        method: reqwest::Method,
        url: &str,
        token: &str,
        body: Option<&Value>,
    ) -> Result<reqwest::RequestBuilder, UploadError> {
        let mut req = http.request(method, url).bearer_auth(token);
        if let Some(body) = body {
            req = req.json(body);
        }
        Ok(req)
    }

    /// 发一次请求并解析 envelope。
    ///
    /// **401 语义**(coverage / register / ingest 共用这一条):第一次拿到
    /// 401 ⇒ 强制刷新 token(`force = true`)⇒ 用**同一 body** 重放
    /// **恰好一次**;第二次仍是 401 ⇒ `Unauthorized`(不再重试)。
    ///
    /// 刷新出的新 token 记进本轮缓存([`CloudClient::effective_token`]),
    /// 本轮后续请求(coverage → register → 每一批 ingest)直接复用它 ——
    /// 否则每个请求都会再吃一次 401 + 强制刷新。
    async fn request_json(
        &self,
        token: &str,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, UploadError> {
        let url = format!("{}{}", self.base_url, path);
        // 每个请求前取当前代次的 client:同一轮里代理代次变化也会在
        // 下一次请求切过去,而不是沿用整轮的旧代理。
        let http = self.http()?;
        // 复用键 = 调用方给的 token(本轮固定同一个),刷新链因此稳定:
        // provided → fresh1 → fresh2 …… 每轮内的后续请求都拿到最新那个。
        let provided = token.to_string();
        let effective = self.effective_token(&provided);
        let first = Self::build(&http, method.clone(), &url, &effective, body)?;
        let resp = self.send(first).await?;
        if resp.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Self::classify(resp).await;
        }
        let fresh = self.tokens.token(true).await?;
        // 刷新期间账号 / 设备 / 游标 / 同意与取消状态都可能变化。
        // 必须在缓存新 token 和发起重放之前复核,否则旧桶会配新账号 JWT。
        let guard = self
            .replay_guard
            .lock()
            .unwrap()
            .clone()
            .ok_or(UploadError::Permanent("usage_upload_replay_guard_missing"))?;
        guard.check().await?;
        // 记下「本轮 token → 新 token」,本轮后续请求复用新 token。
        *self.refreshed.lock().unwrap() = Some((provided, fresh.clone()));
        let http = self.http()?;
        let second = Self::build(&http, method, &url, &fresh, body)?;
        let resp = self.send(second).await?;
        Self::classify(resp).await
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response, UploadError> {
        req.send().await.map_err(|_| UploadError::Network)
    }

    /// 状态码 → 固定错误码(**不保留响应体**)。
    ///
    /// **先按状态类别分派、再读响应体**(2026-10-26 第三轮 review):响应体
    /// 超过 64 KiB 会判 `Permanent("invalid_response")`,若先读体,一个超大
    /// 错误体的 429 / 5xx 会被误判成**永久错误** ⇒ `auto_paused`,把上游瞬时
    /// 故障变成永久停止上传。429 只需要 `Retry-After` 头,401 / 5xx 只看状态码。
    async fn classify(resp: reqwest::Response) -> Result<Value, UploadError> {
        let status = resp.status();
        let retry_after = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(UploadError::Unauthorized);
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(UploadError::RetryAfter {
                // 钳制到 1s..=1h:服务端可能给 0 或天文数字(溢出 panic /
                // 无限等待;见 `clamp_retry_after`)。
                seconds: clamp_retry_after(retry_after.unwrap_or(DEFAULT_RETRY_AFTER_SECS)),
            });
        }
        if status.is_server_error() {
            // 5xx = 服务端异常 / 过载 ⇒ 可重试(归 Network)。
            return Err(UploadError::Network);
        }
        if status.is_success() {
            let bytes = read_capped(resp).await?;
            let parsed: Option<Value> = serde_json::from_slice(&bytes).ok();
            let value = parsed.ok_or(UploadError::Permanent("invalid_response"))?;
            let code = value
                .get("code")
                .and_then(|c| c.as_i64())
                .ok_or(UploadError::Permanent("invalid_response"))?;
            if code != 0 {
                // 成功 HTTP + 非零业务码 = 失败(不得当成功)。
                return Err(classify_symbol(value.get("error").and_then(|e| e.as_str())));
            }
            return Ok(value);
        }
        // 其余 4xx:响应体只用于错误符号。传输层失败(连接中断 / 读超时)
        // 仍是网络故障 ⇒ 可重试(不能因为「状态码是 4xx」就把网络故障判成
        // 永久错误);体超限 ⇒ 错误符号未知 ⇒ 永久(4xx 本就不可重试)。
        let parsed: Option<Value> = match read_capped(resp).await {
            Ok(bytes) => serde_json::from_slice(&bytes).ok(),
            Err(UploadError::Network) => return Err(UploadError::Network),
            Err(_) => None,
        };
        Err(classify_symbol(
            parsed
                .as_ref()
                .and_then(|v| v.get("error"))
                .and_then(|e| e.as_str()),
        ))
    }
}

/// 契约错误名 → 固定错误码(未知名归 `unexpected_error`)。
fn classify_symbol(symbol: Option<&str>) -> UploadError {
    match symbol {
        Some("unauthorized") => UploadError::Unauthorized,
        Some("device_revoked") => UploadError::DeviceRevoked,
        Some("bucket_size_mismatch") => UploadError::BucketSizeMismatch,
        Some("too_old") => UploadError::TooOld,
        Some("future_bucket") => UploadError::Permanent("future_bucket"),
        Some("invalid_bucket") => UploadError::Permanent("invalid_bucket"),
        Some("invalid_request") => UploadError::Permanent("invalid_request"),
        Some("unsupported_schema_version") => UploadError::Permanent("unsupported_schema_version"),
        Some("too_many_buckets") => UploadError::Permanent("too_many_buckets"),
        Some("payload_too_large") => UploadError::Permanent("payload_too_large"),
        Some("duplicate_bucket_key") => UploadError::Permanent("duplicate_bucket_key"),
        Some("invalid_query_param") => UploadError::Permanent("invalid_query_param"),
        Some("not_found") => UploadError::Permanent("not_found"),
        Some("rate_limited") => UploadError::RetryAfter {
            seconds: DEFAULT_RETRY_AFTER_SECS,
        },
        Some("internal_error") | Some("temporarily_unavailable") => UploadError::Network,
        _ => UploadError::Permanent("unexpected_error"),
    }
}

/// 有上限地读响应体(超过 64 KiB 判非法响应;读失败归 Network)。
async fn read_capped(resp: reqwest::Response) -> Result<Vec<u8>, UploadError> {
    let mut resp = resp;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len() + chunk.len() > MAX_RESPONSE_BYTES {
                    return Err(UploadError::Permanent("invalid_response"));
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => return Err(UploadError::Network),
        }
    }
    Ok(buf)
}

/// 摄入结果(§3.2 响应 `data`)。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IngestResult {
    /// 通过校验且未被丢弃的桶数。
    pub accepted: u64,
    /// 实际写入 / 覆盖的桶数。
    pub updated: u64,
    /// 被丢弃(命中删除水位 / 墓碑)的桶数 —— **不算失败**。
    pub discarded: usize,
}

/// 拉取 coverage(§4.5):部署桶粒度 / 保留期 / 服务端时间。
///
/// `export_max_rows` / `devices` 等字段**忽略**(客户端不需要,也不该
/// 拿设备的用户可见名字)。
pub async fn coverage(client: &CloudClient, token: &str) -> Result<Coverage, UploadError> {
    let value = client
        .request_json(
            token,
            reqwest::Method::GET,
            "/user/usage/tokens/coverage",
            None,
        )
        .await?;
    let data = value
        .get("data")
        .ok_or(UploadError::Permanent("invalid_response"))?;
    let bucket_size = match data.get("bucket_size").and_then(|b| b.as_str()) {
        Some("hour") => UploadBucketSize::Hour,
        Some("day") => UploadBucketSize::Day,
        _ => return Err(UploadError::Permanent("invalid_response")),
    };
    // 保留期缺省按契约默认值(180 天)兜底;另钳到本地保留期硬顶 ——
    // 本地事件只留 180 天,云端报更长的保留期也不会有更多数据可传;
    // 不钳制则「保留期一百万天」会把聚合的逐日扫描拉成百万次迭代
    // (期间持跨进程锁),`u64 → u32` 截断还会把超大值绕回小值。
    let retention_days = data
        .get("retention_days")
        .and_then(|r| r.as_u64())
        .map(|r| r.min(MAX_RETENTION_DAYS as u64) as u32)
        .unwrap_or(DEFAULT_RETENTION_DAYS);
    let server_time = data
        .get("server_time")
        .and_then(|s| s.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc))
        .ok_or(UploadError::Permanent("invalid_response"))?;
    // 合理性闸:被篡改 / 异常部署的 server_time 会把聚合窗口拉成天文
    // 区间(逐日扫描期间持跨进程锁、不观察取消闸)。
    if !server_time_is_sane(server_time, Utc::now()) {
        return Err(UploadError::Permanent("invalid_response"));
    }
    Ok(Coverage {
        bucket_size,
        retention_days,
        server_time,
    })
}

/// 注册 / 更新设备(§4.8)。
///
/// 请求体**只有 4 个字段**(`device_id` / `platform` / `app_version` /
/// `consent_version`):不传 `label`(用户手动命名)、不传 `hostname`
/// (隐私硬边界:绝不自动采集主机名)。
pub async fn register_device(
    client: &CloudClient,
    token: &str,
    state: &PersistedUploadState,
    platform: &str,
    app_version: &str,
) -> Result<(), UploadError> {
    let consent_version = state
        .consent_version
        .as_deref()
        .unwrap_or(USAGE_UPLOAD_CONSENT_VERSION);
    let body = json!({
        "device_id": state.device_id,
        "platform": platform,
        "app_version": app_version,
        "consent_version": consent_version,
    });
    client
        .request_json(token, reqwest::Method::POST, "/user/devices", Some(&body))
        .await?;
    Ok(())
}

/// 发送一批桶(§3.2 / §3.6)。
///
/// 回填批次走 `/user/usage/tokens/backfill`,普通批次走
/// `/user/usage/tokens/batch`;**只发聚合桶**。
pub async fn ingest(
    client: &CloudClient,
    token: &str,
    batch: &UploadBatch,
) -> Result<IngestResult, UploadError> {
    let path = if batch.backfill == Some(true) {
        "/user/usage/tokens/backfill"
    } else {
        "/user/usage/tokens/batch"
    };
    let body =
        serde_json::to_value(batch).map_err(|_| UploadError::Permanent("invalid_request"))?;
    let value = client
        .request_json(token, reqwest::Method::POST, path, Some(&body))
        .await?;
    let data = value
        .get("data")
        .ok_or(UploadError::Permanent("invalid_response"))?;
    let accepted = data
        .get("accepted")
        .and_then(|n| n.as_u64())
        .ok_or(UploadError::Permanent("invalid_response"))?;
    let updated = data
        .get("updated")
        .and_then(|n| n.as_u64())
        .unwrap_or(accepted);
    let discarded = data
        .get("discarded")
        .and_then(|d| d.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    Ok(IngestResult {
        accepted,
        updated,
        discarded,
    })
}

/// 一轮同步的依赖(生产路径 = 真实 auth / 模型库 / 数据目录)。
#[derive(Clone)]
pub struct SyncDeps {
    pub deployment: kaya_core::usage_stats::UsageDeployment,
    /// 云端客户端。
    pub client: Arc<CloudClient>,
    /// 会话源(账号 / 平台 / 版本)。
    pub session: Arc<dyn SessionSource>,
    /// 状态文件路径(**按部署**:`upload-cn.json` / `upload-intl.json`)。
    pub state_path: PathBuf,
    /// 锁文件路径(**按部署**:与状态文件同口径)。
    pub lock_path: PathBuf,
    /// **旧版**共享状态文件路径(只作一次性迁移源;见
    /// [`migrate_legacy_state`])。
    pub legacy_state_path: PathBuf,
    /// 本地用量事件目录(`events-YYYY-MM-DD.jsonl` 所在目录)。
    pub usage_dir: PathBuf,
    /// 模型库文件路径(读失败 ⇒ 零上传)。
    pub model_library_path: PathBuf,
    /// app_log 目录(可空 ⇒ 不落诊断日志)。
    pub log_dir: Option<PathBuf>,
    /// 进程内**取消闸**(共享 `Arc<AtomicBool>`)。
    ///
    /// 「关闭上传」(`set_enabled(false)`)在**等在途同步之前**置位 ⇒
    /// 在途同步(尤其是 429 的 `Retry-After` 等待)能被立刻打断,用户
    /// 不必等满服务端给的等待时长(回填限流 10 请求/分钟/用户 ⇒ 撞上
    /// 时 `Retry-After` 可能给到几十秒)。
    ///
    /// 生命周期:**只由「关闭上传」置位与复位** ——
    /// - 置位:关闭命令在等 `inflight` **之前**;
    /// - 复位:关闭态**落盘之后**(无论落盘成功与否 —— 一次失败的关闭
    ///   不得永久抑制后续同步);关闭态落盘的**带界重试窗口内保持置位**
    ///   (本进程不在重试窗口里起另一轮上传)。
    /// - `run_round` 起点**不复位**:那会让另一轮 worker 同步在「取
    ///   消」与「落盘关闭态」之间插进来(又一轮网络请求)。
    ///
    /// **纯进程内**:不进状态 DTO、不落盘(重启后自然复位)。
    pub cancel: Arc<AtomicBool>,
    /// 测试钩子:统计 `mutate_state` 的尝试次数(验证「非 Locked 不重试 /
    /// Locked 有界重试」的次数断言,替代墙钟阈值)。生产构建不存在此字段。
    #[cfg(test)]
    pub mutate_attempts: Arc<std::sync::atomic::AtomicU64>,
}

impl SyncDeps {
    /// 生产依赖:真实登录态 / 模型库 / 数据目录 / 状态文件。
    ///
    /// - 基址 = `auth_region::users_base(region, staging)`;
    /// - token = `auth_tauri::chat_access_token`(401 才强制刷新);
    /// - 账号 = 登录快照的 `user_id`;
    /// - 状态 / 锁 = `~/.kaya/usage/upload-<部署>.{json,lock}`
    ///   (**按部署分** —— CN 与 Intl 是两套独立的云端与账号,共用一份
    ///   状态会让账号来回翻转,见 [`state_path`]);
    /// - 旧版共享状态文件 = `~/.kaya/usage/upload.json`(只作迁移源);
    /// - 用量事件目录 = `~/.kaya/usage`;
    /// - 模型库 = `model_library::store_path()`。
    pub fn production<R: tauri::Runtime>(
        app: tauri::AppHandle<R>,
        region: crate::auth_region::Region,
        staging: bool,
    ) -> Result<Self, UploadError> {
        let tokens: Arc<dyn TokenProvider> = Arc::new(AuthTokenProvider::new(app.clone(), staging));
        // 代理运行态在 boot 时可能还没就绪(或配置损坏):这里只构造
        // 惰性 client,首个上传请求才读代理并建 HTTP client。代理不可用
        // 不是启动期致命错误 —— worker 必须起来,退避后自行恢复。
        let client = Arc::new(CloudClient::production(region, staging, tokens));
        let session: Arc<dyn SessionSource> = Arc::new(AuthSessionSource::new(app.clone()));
        let state_path = state_path(region).ok_or(UploadError::Permanent("home_unavailable"))?;
        let lock_path = lock_path(region).ok_or(UploadError::Permanent("home_unavailable"))?;
        let legacy_state_path =
            legacy_state_path().ok_or(UploadError::Permanent("home_unavailable"))?;
        let usage_dir = kaya_core::usage_upload::default_usage_dir()
            .ok_or(UploadError::Permanent("home_unavailable"))?;
        let model_library_path = crate::model_library::store_path()
            .map_err(|_| UploadError::Permanent("model_library_path_unavailable"))?;
        Ok(Self {
            deployment: region.usage_deployment(),
            client,
            session,
            state_path,
            lock_path,
            legacy_state_path,
            usage_dir,
            model_library_path,
            log_dir: Some(kaya_core::app_log::io::app_log_dir()),
            cancel: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            mutate_attempts: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        })
    }

    /// 取消闸是否已置位(「关闭上传」要求在途同步停下)。
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
}

/// 「关闭上传」的**取消闸复位守卫**(RAII)。
///
/// `set_enabled(false)` 在**等在途同步之前**置位取消闸,正常路径在关闭态
/// 落盘后复位。但那条命令 future 可能被 abort / drop(调用方取消、窗口
/// 关闭、future 被丢弃)⇒ 关闭态**永远不会落盘**、落盘后的那句复位也
/// **永远不会执行** ⇒ 取消闸**永久**置位 ⇒ 之后每一轮同步都被
/// `skipped("cancelled")` 跳过(用户再也传不了用量,界面上也看不出原因)。
///
/// 守卫的 `Drop` 在**任何**退出路径(正常返回 / 早退报错 / future 被
/// drop)复位取消闸 ⇒ 取消闸不会永久置位。
///
/// ⚠ 只在 `enabled == false` 路径创建:`enabled == true` 路径根本不碰
/// 取消闸,给它装守卫会误复位别人的取消。
struct CancelReset(Arc<AtomicBool>);

impl CancelReset {
    /// 接管一个取消闸(不改变其当前值 —— 置位由调用方在**创建之前**做)。
    fn new(flag: Arc<AtomicBool>) -> Self {
        Self(flag)
    }
}

impl Drop for CancelReset {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// `syncing` 旗标的 RAII 复位守卫。
///
/// `run_round_inner` 在 `set_syncing(true)` 之后若 future 被 drop(调用方
/// 取消 / 任务被 abort),正常路径末尾的 `set_syncing(false)` **不会执行**
/// ⇒ 状态会永久显示「同步中」。守卫的 `Drop` 覆盖**所有**退出路径(正常
/// 返回 / 早退报错 / future 被 drop)。正常路径的显式 `set_syncing(false)`
/// 保留:复位必须发生在收尾的 `emit_status()` **之前**(否则事件载荷里的
/// `syncing` 仍是 true),守卫只做兜底。
struct SyncingReset<'a> {
    runtime: &'a Mutex<RuntimeState>,
}

impl Drop for SyncingReset<'_> {
    fn drop(&mut self) {
        // 互斥锁可能已被毒化(持锁期间 panic 过):复位 syncing 是兜底
        // 语义,宁可取回毒化数据把旗标复位,也不能在 Drop 里二次 panic
        // (unwind 中再 panic = 进程 abort)。
        self.runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .syncing = false;
    }
}

/// 一轮同步的结果。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SyncOutcome {
    /// 本轮被**跳过**的原因(未上传):闸门(未同意 / 未登录 / 账号不符 /
    /// 已撤销)或 `cursor_ahead`(有效窗口下界领先云端时间 ⇒ 等待);正常轮为 None。
    pub skipped: Option<&'static str>,
    /// `cursor_ahead` 时等待云端追上的有效窗口下界;其余情况为 None。
    pub waiting_until: Option<DateTime<Utc>>,
    /// 已发送批数。
    pub batches_sent: usize,
    /// 已发送桶数。
    pub buckets_sent: usize,
    /// 服务端接受的桶数。
    pub accepted: u64,
    /// 服务端写入的桶数。
    pub updated: u64,
    /// 服务端丢弃的桶数。
    pub discarded: usize,
    /// 同步后的游标。
    pub cursor: Option<DateTime<Utc>>,
    /// 本轮是否走回填。
    pub backfilled: bool,
    /// 本轮新增的 provider 映射数(首见映射在首个 ingest **之前**已
    /// 落盘,与游标推进解耦;此处只是汇报口径)。
    pub provider_keys_added: usize,
    /// 本轮**跳过**的坏行数(可跳过项;按契约照常上传其余桶)。
    pub skipped_bad_lines: u64,
    /// 本轮**跳过**的未来事件数(可跳过项)。
    pub skipped_future_events: u64,
    /// 命中 provider 归一化**兜底**(未知 / 空串 / 非 `p_` 形状 ⇒
    /// `custom`)的事件数(契约 §2.4 要求本地记 warn;只计数,零原文)。
    pub normalized_providers: u64,
    /// 命中 model 归一化**兜底**(空 / 超长 / 控制字符 ⇒ `default`)
    /// 的事件数(契约 §2.4 要求本地记 warn;只计数,零原文)。
    pub normalized_models: u64,
}

impl SyncOutcome {
    fn skipped(reason: &'static str) -> Self {
        Self {
            skipped: Some(reason),
            ..Default::default()
        }
    }
}

/// 一轮同步的失败(固定错误码 + 固定计数;**零内容**)。
///
/// 计数随失败一起带出来,是为了让 app_log 在**失败**路径上也记下
/// 「本轮跳过了多少坏行 / 未来事件 / 命中多少次归一化兜底」(只有计数,
/// 没有行内容、路径或模型清单)。归一化兜底计数也带失败路径(2026-10-26
/// 第三轮 review):一轮先聚合后失败(5xx / 429 耗尽 / UsageIo)时,
/// 「命中兜底 ⇒ 本地 warn」的信号不该只留在成功路径上。
#[derive(Clone, Debug, PartialEq)]
pub struct SyncFailure {
    /// 失败类别(固定码)。
    pub error: UploadError,
    /// 本轮跳过的坏行数。
    pub skipped_bad_lines: u64,
    /// 本轮跳过的未来事件数。
    pub skipped_future_events: u64,
    /// 本轮命中 provider 归一化兜底的事件数(契约 §2.4 本地 warn 用)。
    pub normalized_providers: u64,
    /// 本轮命中 model 归一化兜底的事件数。
    pub normalized_models: u64,
}

impl SyncFailure {
    /// 纯错误(无跳过计数)。
    fn plain(error: UploadError) -> Self {
        Self {
            error,
            skipped_bad_lines: 0,
            skipped_future_events: 0,
            normalized_providers: 0,
            normalized_models: 0,
        }
    }
}

impl From<UploadError> for SyncFailure {
    fn from(error: UploadError) -> Self {
        Self::plain(error)
    }
}

/// 跑一轮同步。
///
/// 顺序固定(与云端契约一致):
/// 1. 取跨进程锁 → **锁内**重读状态;未开启 / 已撤销 / 未登录 /
///    账号不匹配 ⇒ **零网络**返回;
/// 2. 拉 coverage(配置自发现)→ 算本轮窗口;
///    **游标领先云端时间** ⇒ 窗口为空 ⇒ 本轮**跳过**(零聚合 / 零注册 /
///    零 ingest / 零游标写入)—— 等待不是「同步成功」;
/// 3. `spawn_blocking` 里读模型库 + 聚合本地事件(读库失败 ⇒ 零上传);
/// 4. 有桶才注册设备(注册先于首次 ingest;注册失败不发桶);
/// 5. 顺序发全部批 —— 每批前复核 account / device / cursor 代际,账号
///    已变立即中止(后续批零发送);某批撞 429 ⇒ 按 `Retry-After` 等待后
///    **重发同一批**(前面成功的批不重发;见 [`ingest_batch`]);
/// 6. 全部成功(或仅 discarded)后**再次复核**,才原子推进游标 /
///    回填标记,并发状态事件。
///
/// 任一批失败 ⇒ 游标**保持不变**(下一轮重发完整累计桶;服务端按覆盖
/// 语义幂等)。首见 provider 映射例外:它在首个 ingest **之前**落盘
/// (与游标解耦),保证「改 preset / 删库后重试」不换供应商维度。
///
/// ⚠ 状态**事件**由 [`UploadEngine`] 发(载荷 = 状态 DTO);
/// 这里只落 app_log(固定码 + 计数,零内容)。
pub async fn sync_once(deps: &SyncDeps) -> Result<SyncOutcome, UploadError> {
    match run_sync(deps).await {
        Ok(outcome) => {
            log_sync_success(deps, &outcome).await;
            Ok(outcome)
        }
        Err(failure) if failure.error == UploadError::Cancelled => {
            let outcome = SyncOutcome::skipped(CANCELLED_SKIP);
            log_sync_success(deps, &outcome).await;
            Ok(outcome)
        }
        Err(failure) => {
            log_sync_failure(deps, &failure).await;
            Err(failure.error)
        }
    }
}

async fn run_sync(deps: &SyncDeps) -> Result<SyncOutcome, SyncFailure> {
    // 锁范围覆盖「锁内重读状态 → 聚合 → 全部网络 → 写游标」。
    let mut lock = UploadFileLock::open(&deps.lock_path)?;
    let _guard = lock.try_write()?;

    // 轮次边界:本轮只复用本轮刷新出来的 token。
    deps.client.begin_round();

    let mut state = load_or_migrate_state(
        &deps.state_path,
        &deps.legacy_state_path,
        None,
        deps.log_dir.as_deref(),
    )?;
    if !consent_is_current(&state) {
        return Ok(SyncOutcome::skipped("not_consented"));
    }
    // 缺失文件**历史归正桶**的跨度来源:**上一次真正成功同步**的粒度。不能用
    // 本轮读到的 `bucket_size`:它会被本轮轮首的 `confirm_upload_boundary`
    // (授权边界 / 身份隔离下的粒度切换)改成新粒度并立刻落盘 —— 本轮随后
    // 失败时盘上已是新值,而盘上的归正记录仍是上一次成功同步写下的。
    let pre_sync_bucket_size = last_success_granularity(&state);
    let Some(account) = deps.session.account_id().await else {
        return Ok(SyncOutcome::skipped("not_logged_in"));
    };
    if state.account_id.as_deref() != Some(account.as_str()) {
        return Ok(SyncOutcome::skipped("account_mismatch"));
    }

    // 取消闸(「关闭上传」要求本轮停下):**在取 token / 打云端之前**。
    if deps.cancelled() {
        return Ok(SyncOutcome::skipped(CANCELLED_SKIP));
    }

    let token = deps.client.access_token(false).await?;
    // 取 token 之后再复核一次代际:拿 token 的过程中账号可能已经换人
    // (账号快照是换账号**前**读的,JWT 可能属于新账号)—— 复核把
    // 「快照 ↔ JWT 错配」的窗口缩到最小。
    ensure_generation(deps, &state, &account).await?;
    deps.client.set_replay_guard(Arc::new(RoundReplayGuard {
        deps: deps.clone(),
        state: state.clone(),
        account: account.clone(),
    }));
    let cov = coverage(&deps.client, &token).await?;

    // 取消闸:coverage 之后(云端往返期间用户可能点了关闭)。
    if deps.cancelled() {
        return Ok(SyncOutcome::skipped(CANCELLED_SKIP));
    }

    // 授权时沿用旧游标或历史抑制期间换粒度，都必须先按云端时间建立完整
    // 边界；本地授权确实推进过游标时，保留延迟联网期间的中间完整桶。
    // 升级前已经完成撤销重同意的状态没有永久排除快照：必须先在本锁内
    // 保守排除全部现存物理字节，落盘后才允许聚合，不能靠时间戳猜测归属。
    let needs_revocation_snapshot =
        state.revocation_floor.is_some() && !state.revocation_event_exclusions_captured;
    let needs_event_snapshot = state.device_boundary_pending && !state.event_exclusions_captured;
    let mut boundary_state_changed = false;
    let mut upgrade_boundary = None;
    if needs_revocation_snapshot {
        let offsets = snapshot_event_offsets(&deps.usage_dir).await?;
        state.revocation_event_exclusions = exclusions_from_offsets(&offsets);
        state.revocation_event_exclusions_captured = true;
        state.event_clock_corrections.clear();
        // 快照后的新增字节仍可凭身份与高水位归正；快照内无法区分归属的
        // 撤销后未传事件由永久排除保守隔离。
        state.event_scan_watermarks = Some(offsets.clone());
        // 快照可能排除了已上传到当前开放桶的合法前缀；永久抬高事件
        // 下界、游标与不可降低的撤销 floor 到数学 ceiling；ABA、迁移和
        // 显式历史都不能重新进入可能缺少云上前缀的开放桶。
        upgrade_boundary = Some(next_bucket_cursor(&state, cov.server_time, cov.bucket_size));
        if needs_event_snapshot {
            state.event_exclusions = exclusions_from_offsets(&offsets);
            state.event_exclusions_captured = true;
        }
        boundary_state_changed = true;
    } else if needs_event_snapshot {
        let offsets = snapshot_event_offsets(&deps.usage_dir).await?;
        state.event_exclusions = exclusions_from_offsets(&offsets);
        state.event_exclusions_captured = true;
    }
    let boundary_confirmed = confirm_upload_boundary(&mut state, &cov);
    if let Some(boundary) = upgrade_boundary {
        // 必须在 confirm 之后复验，避免 pending 边界把升级安全下界拉回。
        // 持久 floor 承载正确性；events_not_before 可被显式历史清除。
        state.revocation_floor = Some(
            state
                .revocation_floor
                .map_or(boundary, |floor| floor.max(boundary)),
        );
        let event_floor = state
            .events_not_before
            .into_iter()
            .chain(state.revocation_floor)
            .max()
            .map_or(boundary, |floor| floor.max(boundary));
        state.events_not_before = Some(event_floor);
        state.cursor = Some(state.cursor.map_or(boundary, |cursor| cursor.max(boundary)));
    }
    if boundary_confirmed || boundary_state_changed {
        save_state(&deps.state_path, &state)?;
        deps.client.set_replay_guard(Arc::new(RoundReplayGuard {
            deps: deps.clone(),
            state: state.clone(),
            account: account.clone(),
        }));
    }

    let window = next_window(&state, &cov, Utc::now());

    // 有效窗口下界(游标 / 保留边界 / 事件下界)**领先**云端时间(本机
    // 时钟口径的水位在云端之后)⇒ 窗口为空 ⇒ 本轮**跳过**。
    //
    // 账号切换 / legacy 的新-only 授权在云端尚未到授权边界时等待；
    // 其它情况也可能是本机时钟或事件下界领先云端。等待不是同步成功。
    // 边界复核本身会先持久化游标；已确定的等待轮不再改游标。
    //
    // 这段时间是**等待**(等云端时钟追上本机口径的水位),不是「同步
    // 成功」:零聚合、零注册、零 ingest、零游标写入(游标在同步轮内
    // **单调不减**,不得被拉回云端时间 —— 拉回会把关闭期间的事件补传)。
    //
    // ⚠ 只在下界**严格领先**时跳过:窗口为空但下界 == 云端时间(= 上一轮
    // 刚推进到当前桶起点)是**正常的一轮空同步**(确实没有新数据),仍按
    // 成功处理 —— 否则网络恢复后的重试会一直被记成「跳过」,`last_error`
    // 永远清不掉。
    // 零保留期没有合法桶；这是空结果，不是本机时钟领先。
    if cov.retention_days == 0 {
        return Ok(SyncOutcome::default());
    }
    if window.from > window.to {
        return Ok(SyncOutcome {
            skipped: Some(CURSOR_AHEAD_SKIP),
            waiting_until: Some(window.from),
            ..Default::default()
        });
    }

    let mut local = aggregate_local(deps, &state, &window, &cov).await?;
    if window.backfill.is_some() {
        // 回填按新到旧发送:首批先让最近 / 当前桶可见,老历史随后补齐;
        // 普通增量同步仍保持原顺序。
        local.buckets.reverse();
    }
    if local.read_failures > 0 {
        // **文件级**读失败(权限 / EISDIR / EIO 等)⇒ 整轮失败:零摄入、
        // 零游标推进(否则这天的数据会被永久漏掉)。走**可重试**路径
        // (退避阶梯),本地 IO 恢复后自动重试。
        return Err(SyncFailure {
            error: UploadError::UsageIo,
            skipped_bad_lines: local.skipped_bad_lines,
            skipped_future_events: local.skipped_future_events,
            normalized_providers: local.normalized_providers,
            normalized_models: local.normalized_models,
        });
    }
    // 失败路径也带本轮固定计数(坏行 / 未来事件 / 归一化兜底):先拷出
    // u64(下面 `local.buckets` 会被移进批次),本轮后续的失败统一经
    // `counted` 映射 —— 否则「命中兜底 ⇒ 本地 warn」的信号只在成功路径上。
    let skipped_bad_lines = local.skipped_bad_lines;
    let skipped_future_events = local.skipped_future_events;
    let normalized_providers = local.normalized_providers;
    let normalized_models = local.normalized_models;
    let counted = move |error: UploadError| SyncFailure {
        error,
        skipped_bad_lines,
        skipped_future_events,
        normalized_providers,
        normalized_models,
    };
    let batches =
        kaya_core::usage_upload::batches(&state.device_id, local.buckets, window.backfill);

    // 取消闸:本地聚合之后(聚合可能耗时,期间用户可能点了关闭)。
    if deps.cancelled() {
        return Ok(SyncOutcome::skipped(CANCELLED_SKIP));
    }

    let mut outcome = SyncOutcome {
        skipped: None,
        waiting_until: None,
        batches_sent: 0,
        buckets_sent: 0,
        accepted: 0,
        updated: 0,
        discarded: 0,
        cursor: state.cursor,
        backfilled: window.backfill.is_some(),
        provider_keys_added: 0,
        skipped_bad_lines: local.skipped_bad_lines,
        skipped_future_events: local.skipped_future_events,
        normalized_providers: local.normalized_providers,
        normalized_models: local.normalized_models,
    };

    if !batches.is_empty() {
        // 注册**先于**首次 ingest,但必须在代际复核**之后**:账号已变 ⇒
        // 连设备注册都不发(注册也是一次云端写操作,会把旧设备状态注册
        // 到新账号)。
        ensure_generation(deps, &state, &account)
            .await
            .map_err(&counted)?;
        // 取消闸:**注册之前** —— 代际复核(await)期间用户可能点了关闭;
        // 注册是一次云端写操作,取消后不得再发。
        if deps.cancelled() {
            return Ok(SyncOutcome::skipped(CANCELLED_SKIP));
        }
        // 首见 provider 映射**先于首个 ingest 落盘**(与游标推进解耦):
        // 部分批次已被服务端接受后失败 / 取消时,映射已在盘上 —— 之后
        // 用户改 preset / 删库再重试,重发同一旧桶也不会换供应商维度
        // (换维度 = 服务端重复计数)。游标仍只在整轮成功后推进。
        persist_pending_provider_keys(deps, &local.pending_keys).map_err(&counted)?;
        register_device(
            &deps.client,
            &token,
            &state,
            deps.session.platform(),
            &deps.session.app_version(),
        )
        .await
        .map_err(&counted)?;
        for batch in &batches {
            // 每批前复核代际:账号已变 / 状态已变 ⇒ 立即中止。
            ensure_generation(deps, &state, &account)
                .await
                .map_err(&counted)?;
            let Some(result) = ingest_batch(deps, &token, batch, &state, &account)
                .await
                .map_err(&counted)?
            else {
                // 被取消 ⇒ 本轮就此收尾(不是错误、不是成功同步)。
                return Ok(SyncOutcome::skipped(CANCELLED_SKIP));
            };
            outcome.batches_sent += 1;
            outcome.buckets_sent += batch.buckets.len();
            outcome.accepted += result.accepted;
            outcome.updated += result.updated;
            outcome.discarded += result.discarded;
        }
    }

    // 取消闸:**最终写回之前**(取消不是成功同步 ⇒ 不得推进游标)。
    if deps.cancelled() {
        return Ok(SyncOutcome::skipped(CANCELLED_SKIP));
    }

    // 最终写回前复核(此刻状态可能被撤销 / 换账号改过)。
    ensure_generation(deps, &state, &account)
        .await
        .map_err(&counted)?;

    // 取消闸:**写回游标之前** —— 复核(await)期间用户可能点了关闭;
    // 取消不是成功同步 ⇒ 不得推进游标、不得写 provider 映射。
    if deps.cancelled() {
        return Ok(SyncOutcome::skipped(CANCELLED_SKIP));
    }

    let mut new_state = state.clone();
    mark_sync_succeeded(&mut new_state, &cov, window.backfill.is_some());
    new_state.last_sync_at = Some(Utc::now());
    for (provider_id, provider_key) in &local.pending_keys {
        new_state
            .provider_keys
            .entry(provider_id.clone())
            .or_insert_with(|| provider_key.clone());
    }
    for (file, corrections) in &local.new_clock_corrections {
        let entry = new_state
            .event_clock_corrections
            .entry(file.clone())
            .or_default();
        entry.extend(corrections.iter().cloned());
        // 无损合并:同 `bucket_start` 的**相邻**字节归正合并成一条 span ⇒
        // 落盘状态的记录数随「不连续段数」而不是「事件条数」增长(持续时钟
        // 偏移的大文件不再把状态撑爆)。**不用条数截断** —— 那会少计。
        let merged = kaya_core::usage_upload::merge_clock_corrections(entry.as_slice());
        *entry = merged;
    }
    let mut watermarks = new_state.event_scan_watermarks.take().unwrap_or_default();
    for (file, watermark) in &local.observed_event_watermarks {
        watermarks.insert(file.clone(), watermark.clone());
    }
    new_state.event_scan_watermarks = Some(watermarks);
    let replacement_bucket_start = cov.bucket_size.floor(cov.server_time);
    let replacement_bucket_end = replacement_bucket_start
        .checked_add_signed(cov.bucket_size.duration())
        .unwrap_or(replacement_bucket_start);
    for file in &local.replaced_event_files {
        let Some(watermark) = local.observed_event_watermarks.get(file) else {
            continue;
        };
        let prefix = vec![kaya_core::usage_stats::EventByteRange {
            start: 0,
            end: watermark.offset,
            file_id: Some(watermark.file_id.clone()),
        }];
        // 重绑保留首轮隔离；替换时仍开放的桶另按时间隔离，避免缩小既有累计值。
        new_state
            .event_exclusions
            .insert(file.clone(), prefix.clone());
        if new_state.revocation_event_exclusions_captured
            || new_state.revocation_event_exclusions.contains_key(file)
        {
            new_state
                .revocation_event_exclusions
                .insert(file.clone(), prefix);
        }
        new_state.event_clock_corrections.remove(file);
        let marker = kaya_core::usage_stats::EventBucketExclusion {
            bucket_start: replacement_bucket_start,
            bucket_end: replacement_bucket_end,
        };
        let markers = new_state
            .event_bucket_exclusions
            .entry(file.clone())
            .or_default();
        if !markers.contains(&marker) {
            markers.push(marker);
        }
    }
    for file in &local.missing_event_files {
        if local.replaced_event_files.contains(file)
            || local.observed_event_watermarks.contains_key(file)
        {
            continue;
        }
        // 缺失 ≠ 从未存在:云端已有包含该文件贡献的累计值。删掉归正 /
        // 高水位 / 排除元数据之后重建同名天文件,文件看起来全新 ⇒ 这些桶只
        // 会聚合出**更小**的累计值 ⇒ 服务端按覆盖语义写小(同设备累计值不
        // 得缩小)。因此**先收集桶、再删记录**:
        // - 归正记录的 `bucket_start` 就是当年这些字节被归入的**固定桶**
        //   (落后时钟事件按 `floor(from)` 归正),这些桶的云端累计值里已经
        //   含该文件的贡献;
        // - 本轮仍开放的桶同样登记(与同名替换重绑同口径),只对元数据清空
        //   后仍可能被重扫的天文件登记(见 [`missing_file_still_scannable`])。
        //
        // 只在**真的在退休元数据**的这一轮登记(该文件此刻还有归正 / 高水位 /
        // 排除区间):元数据清空之后它仍会被列为缺失(桶标记本身就是候选键),
        // 若每轮都按当时的开放桶再登记一条,标记数会随同步轮次线性增长 ⇒
        // 有界性被突破。一次删除事件只登记一组标记。
        //
        // **跨度统一取上一次成功同步的粒度**:历史归正桶一律用
        // `pre_sync_bucket_size`(由 [`last_success_granularity`] 得出 ——
        // 失败轮轮首落盘的 `bucket_size` 不算成功),当轮开放桶用当前
        // `cov.bucket_size`(详见 [`missing_file_bucket_guards`])—— 不逐条追溯
        // 记录各自粒度;粒度可在 Day↔Hour 之间变化,一律按当前粒度取跨度会让
        // 历史 Day 桶只保护 1 小时,留下可被更小累计值覆盖的缺口。
        //
        // 登记只压制**该文件**在这些桶里的事件:宁少传,绝不用更小的累计值
        // 覆盖云端。标记受既有 `retention_floor` 退休约束,不突破有界性。
        let retires_metadata = new_state
            .event_scan_watermarks
            .as_ref()
            .is_some_and(|watermarks| watermarks.contains_key(file))
            || new_state.event_exclusions.contains_key(file)
            || new_state.revocation_event_exclusions.contains_key(file)
            || new_state.event_clock_corrections.contains_key(file);
        if retires_metadata {
            let open_bucket_start = missing_file_still_scannable(file, replacement_bucket_start)
                .then_some(replacement_bucket_start);
            let guards = missing_file_bucket_guards(
                new_state
                    .event_clock_corrections
                    .get(file)
                    .map_or(&[], |list| list.as_slice()),
                pre_sync_bucket_size,
                cov.bucket_size,
                open_bucket_start,
            );
            for marker in guards {
                let markers = new_state
                    .event_bucket_exclusions
                    .entry(file.clone())
                    .or_default();
                if !markers.contains(&marker) {
                    markers.push(marker);
                }
            }
        }
        new_state.event_exclusions.remove(file);
        new_state.revocation_event_exclusions.remove(file);
        new_state.event_clock_corrections.remove(file);
        if let Some(watermarks) = &mut new_state.event_scan_watermarks {
            watermarks.remove(file);
        }
    }
    // 开放桶标记独立于文件 inode 生命周期；桶超出云端保留期后才可退休。
    let marker_retention_floor =
        retention_floor(cov.server_time, cov.retention_days, cov.bucket_size);
    new_state.event_bucket_exclusions.retain(|_, markers| {
        markers.retain(|marker| marker.bucket_start >= marker_retention_floor);
        !markers.is_empty()
    });
    save_state(&deps.state_path, &new_state).map_err(&counted)?;
    outcome.cursor = new_state.cursor;
    outcome.provider_keys_added = local.pending_keys.len();
    Ok(outcome)
}

/// 首见 provider 映射落盘(**与游标推进解耦**;同步轮内调用,调用方
/// 已持跨进程锁)。
///
/// 直接读-改-写,**不走** `mutate_state`(它会再抢一次同一把锁 ⇒ 自锁
/// 失败)。只增补(首见定格,`or_insert` 语义),不动游标 / 账号 / 设备 /
/// 同意 —— 代际复核字段一个字不动,后续 `ensure_generation` 不受影响;
/// 整轮成功后的最终写回仍会带上同一批映射(幂等)。
fn persist_pending_provider_keys(
    deps: &SyncDeps,
    pending: &BTreeMap<String, String>,
) -> Result<(), UploadError> {
    if pending.is_empty() {
        return Ok(());
    }
    let mut current = load_state(&deps.state_path)?;
    let mut changed = false;
    for (id, key) in pending {
        if !current.provider_keys.contains_key(id) {
            current.provider_keys.insert(id.clone(), key.clone());
            changed = true;
        }
    }
    if changed {
        save_state(&deps.state_path, &current)?;
    }
    Ok(())
}

/// 发一批桶;撞 429 ⇒ 按 `Retry-After` 等待后**重发同一批**。
///
/// 契约 §3.6 / §8:回填**单独限流**(建议 10 请求/分钟/用户)⇒ 回填
/// 批数一多(>10 批)必然撞上。若 429 后整轮重来,下一轮会**从第 1 批
/// 重发** ⇒ 又在第 11 批撞限流 ⇒ 永远传不完(活锁)。
///
/// 因此:**只重试当前批** —— 前面成功的批不再发(服务端按覆盖语义幂等,
/// 但重发只会让请求数翻倍 ⇒ 更容易再撞限流);游标在**全部**批次成功
/// 之后才推进(游标不推进 ⇒ 下一轮仍会重发整轮累计桶 ⇒ 幂等安全)。
///
/// 等待期间账号 / 设备 / 游标可能变了 ⇒ 每次重试前复核代际(变了就
/// 中止,不得把旧账号的结果写回新状态)。
///
/// **单批 429 等待次数有上限**([`MAX_429_WAITS_PER_BATCH`]):持续 429
/// 超过上限 ⇒ 上抛可重试的 429 错误(走引擎退避阶梯,游标未推进 ⇒
/// 下一轮重发整轮累计桶,幂等安全)—— 不无限等待(否则一轮同步会
/// 永远占着跨进程锁与「同步中」状态)。
///
/// **可取消**:`Ok(None)` = 等待期间被「关闭上传」取消 ⇒ 调用方直接
/// 收尾本轮(不发下一次请求、不推进游标)。
async fn ingest_batch(
    deps: &SyncDeps,
    token: &str,
    batch: &UploadBatch,
    state: &PersistedUploadState,
    account: &str,
) -> Result<Option<IngestResult>, UploadError> {
    let mut waits_429: u32 = 0;
    loop {
        // 取消闸:每批之前(不发「下一次」请求)。
        if deps.cancelled() {
            return Ok(None);
        }
        match ingest(&deps.client, token, batch).await {
            Ok(result) => return Ok(Some(result)),
            Err(UploadError::RetryAfter { seconds }) => {
                waits_429 += 1;
                if waits_429 > MAX_429_WAITS_PER_BATCH {
                    // 持续 429 超过上限 ⇒ 不无限等:上抛可重试 429,走引擎
                    // 退避阶梯;游标没推进,下一轮重发整轮累计桶(幂等)。
                    return Err(UploadError::RetryAfter {
                        seconds: DEFAULT_RETRY_AFTER_SECS,
                    });
                }
                // 等服务端说的时间,但**可取消**(按 1s 小片)—— 用户点
                // 「关闭上传」时不必等满服务端给的任意时长。
                if wait_retry_after(deps, seconds).await {
                    return Ok(None);
                }
                // 等待期间账号 / 设备 / 游标可能变了 ⇒ 复核后再重发。
                ensure_generation(deps, state, account).await?;
            }
            Err(err) => return Err(err),
        }
    }
}

/// 可取消的 `Retry-After` 等待(按 1s 小片)。
///
/// 返回 `true` = 期间被取消(调用方应停止本轮)。
///
/// 为什么切片而不是一次睡满:服务端给的 `Retry-After` 可能是几十秒,
/// 用户点「关闭上传」不能让他干等(按钮像没反应);1s 粒度 ⇒ 取消最多
/// 晚 1s 生效,且**不发任何请求**(取消只在等待与批次边界观察)。
async fn wait_retry_after(deps: &SyncDeps, seconds: u64) -> bool {
    // 钳制到 1s..=1h:0 会紧密空转,天文数字会让 `Instant + Duration`
    // 溢出 panic(并让单批等待无限期挂起)。
    let total = std::time::Duration::from_secs(clamp_retry_after(seconds));
    let Some(deadline) = tokio::time::Instant::now().checked_add(total) else {
        // 理论不可达(已钳到 ≤1h);兜底按「等待结束」处理。
        return false;
    };
    loop {
        if deps.cancelled() {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let slice = std::cmp::min(deadline - now, std::time::Duration::from_secs(1));
        tokio::time::sleep(slice).await;
    }
}

/// 复核本轮开始时的「账号 / 设备 / 游标」代际。
/// 任一变化 ⇒ 中止本轮(不得把旧账号的结果写回新状态,不得再发后续批)。
async fn ensure_generation(
    deps: &SyncDeps,
    captured: &PersistedUploadState,
    account: &str,
) -> Result<(), UploadError> {
    if deps.session.account_id().await.as_deref() != Some(account) {
        return Err(UploadError::Permanent(GEN_ACCOUNT_CHANGED));
    }
    let now = load_state(&deps.state_path)?;
    if now.account_id.as_deref() != captured.account_id.as_deref() {
        return Err(UploadError::Permanent(GEN_ACCOUNT_CHANGED));
    }
    if now.device_id != captured.device_id {
        return Err(UploadError::Permanent(GEN_DEVICE_CHANGED));
    }
    if now.cursor != captured.cursor {
        return Err(UploadError::Permanent(GEN_CURSOR_CHANGED));
    }
    if !consent_is_current(&now) {
        return Err(UploadError::Permanent(GEN_CONSENT_CHANGED));
    }
    Ok(())
}

/// 本地聚合的结果(桶 + 本轮新增映射 + 固定计数)。
struct LocalAggregate {
    /// 聚合出的桶。
    buckets: Vec<UploadBucket>,
    /// 本轮新增的 provider 映射(**首个 ingest 之前**落盘,与游标推进
    /// 解耦 —— 见 [`persist_pending_provider_keys`])。
    pending_keys: BTreeMap<String, String>,
    /// 跳过的坏行数(可跳过项)。
    skipped_bad_lines: u64,
    /// 跳过的未来事件数(可跳过项)。
    skipped_future_events: u64,
    /// 文件级读取失败数(**不可跳过**:>0 ⇒ 整轮失败)。
    read_failures: u64,
    /// 命中 provider 归一化兜底的事件数(契约 §2.4 本地 warn 用)。
    normalized_providers: u64,
    /// 命中 model 归一化兜底的事件数。
    normalized_models: u64,
    /// 本轮首次归正的落后时钟事件，随成功同步持久化固定桶。
    new_clock_corrections: BTreeMap<String, Vec<kaya_core::usage_stats::EventClockCorrection>>,
    /// 本轮实际读完的物理字节高水位，随成功同步持久化。
    observed_event_watermarks: BTreeMap<String, kaya_core::usage_stats::EventFileWatermark>,
    /// 本轮完整读取的替换或截短文件，随成功同步重绑现存前缀。
    replaced_event_files: Vec<String>,
    /// 已确认删除、可在本轮成功后退休的排除区间文件名。
    missing_event_files: Vec<String>,
}

fn snapshot_event_offsets_blocking(
    dir: &Path,
) -> Result<BTreeMap<String, kaya_core::usage_stats::EventFileWatermark>, UploadError> {
    #[cfg(not(test))]
    {
        snapshot_event_offsets_blocking_impl(dir)
    }
    #[cfg(test)]
    {
        snapshot_event_offsets_blocking_impl(dir, None)
    }
}

fn snapshot_event_offsets_blocking_impl(
    dir: &Path,
    #[cfg(test)] mut after_metadata: Option<&mut dyn FnMut(&Path)>,
) -> Result<BTreeMap<String, kaya_core::usage_stats::EventFileWatermark>, UploadError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(_) => return Err(UploadError::UsageIo),
    };
    let mut offsets = BTreeMap::new();
    for entry in entries {
        let entry = entry.map_err(|_| UploadError::UsageIo)?;
        let name = entry.file_name();
        // 先按 **OsStr 字节形态**筛 `events-*.jsonl`,再只对命中的项做
        // UTF-8 转换:Unix 下目录里**无关**的非 UTF-8 文件名不得让整个快照
        // 失败(快照是「授权 / 重新开启上传」的入口 ⇒ 失败等于用户再也开不了
        // 上传)。口径与核心层聚合一致:无关名与「命中但非 UTF-8」的名都跳过。
        let Some(name) = event_file_name(&name) else {
            continue;
        };
        let file = std::fs::File::open(entry.path()).map_err(|_| UploadError::UsageIo)?;
        let metadata = file.metadata().map_err(|_| UploadError::UsageIo)?;
        #[cfg(test)]
        if let Some(hook) = after_metadata.as_deref_mut() {
            hook(&entry.path());
        }
        if !metadata.is_file() {
            return Err(UploadError::UsageIo);
        }
        offsets.insert(
            name,
            kaya_core::usage_stats::EventFileWatermark {
                file_id: kaya_core::usage_stats::event_file_id(&file)
                    .map_err(|_| UploadError::UsageIo)?,
                offset: metadata.len(),
            },
        );
    }
    Ok(offsets)
}

/// 目录项名是否是 `events-*.jsonl` 的**字节形态**(不做 UTF-8 转换)。
///
/// `OsStr::as_encoded_bytes` 在 Unix 上是原始字节、在 Windows 上是 WTF-8
/// 编码字节;两者的 ASCII 前缀 / 后缀判定一致 ⇒ 跨平台同口径。
fn is_event_file_name(name: &std::ffi::OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    bytes.starts_with(b"events-") && bytes.ends_with(b".jsonl")
}

/// 目录项名 → 事件文件名;不是事件文件 ⇒ `None`(调用方跳过)。
///
/// 两步判定(顺序固定):
/// 1. **字节形态**筛 `events-*.jsonl`(不碰 UTF-8);
/// 2. 只对命中的项做 UTF-8 转换 —— 转换失败(非 UTF-8)也跳过。
///
/// ⚠ 顺序不能反:先转换会让目录里**无关**的非 UTF-8 文件名把整个快照
/// 拖失败(Unix 语义:文件名不必是 UTF-8)。
fn event_file_name(name: &std::ffi::OsStr) -> Option<String> {
    if !is_event_file_name(name) {
        return None;
    }
    name.to_str().map(str::to_string)
}

async fn snapshot_event_offsets(
    dir: &Path,
) -> Result<BTreeMap<String, kaya_core::usage_stats::EventFileWatermark>, UploadError> {
    let dir = dir.to_path_buf();
    tauri::async_runtime::spawn_blocking(move || snapshot_event_offsets_blocking(&dir))
        .await
        .map_err(|_| UploadError::Permanent("join_failed"))?
}

/// 读模型库 + 聚合本地事件(阻塞 IO 放 `spawn_blocking`)。
///
/// - **模型库读失败 ⇒ 零上传**(fail-closed:映射不确定时不得发桶);
/// - provider 映射:**缓存值优先**(本地 `p_ id` → 首次上传过的
///   `provider_key`),本轮新出现的合法映射只**暂存**,由
///   [`persist_pending_provider_keys`] 在首个 ingest **之前**落盘。
async fn aggregate_local(
    deps: &SyncDeps,
    state: &PersistedUploadState,
    window: &SyncWindow,
    cov: &Coverage,
) -> Result<LocalAggregate, UploadError> {
    let model_path = deps.model_library_path.clone();
    let usage_dir = deps.usage_dir.clone();
    let cached = state.provider_keys.clone();
    let mut exclusions = state.event_exclusions.clone();
    for (file, ranges) in &state.revocation_event_exclusions {
        exclusions
            .entry(file.clone())
            .or_default()
            .extend(ranges.iter().cloned());
    }
    let clock_corrections = state.event_clock_corrections.clone();
    let bucket_exclusions = state.event_bucket_exclusions.clone();
    let scan_watermarks = state.event_scan_watermarks.clone();
    let authorization_floor = if state.event_exclusions_captured || state.revocation_floor.is_some()
    {
        state
            .events_not_before
            .into_iter()
            .chain(state.revocation_floor)
            .max()
    } else {
        None
    };
    let from = window.from;
    let to = window.to;
    let size = cov.bucket_size;
    let server_now = cov.server_time;
    let deployment = deps.deployment;
    tauri::async_runtime::spawn_blocking(move || {
        let store = crate::model_library::load_library(&model_path)
            .map_err(|_| UploadError::ModelLibraryUnreadable)?;
        // **严格**读法:任一 provider 条目损坏都整轮 fail-closed ——
        // 有损投影会把被跳过条目的历史事件归到 `custom` 维度上云。
        let providers = crate::model_library::providers_of_strict(&store)
            .map_err(|_| UploadError::ModelLibraryUnreadable)?;
        let presets = build_presets(&providers, &cached);
        let agg = kaya_core::usage_upload::aggregate_range_with_file_exclusions(
            deployment,
            &usage_dir,
            from,
            to,
            size,
            &presets,
            server_now,
            &exclusions,
            &clock_corrections,
            scan_watermarks.as_ref(),
            authorization_floor,
            &bucket_exclusions,
        );
        // 首见映射的**唯一来源** = 本轮实际出桶的本地供应商(含**已不在
        // 模型库里**的 id —— 首传前被删库:本轮按 `custom` 上传,若不缓存,
        // 日后同 id 恢复且带 preset 时,重发同一旧桶会换维度)。从未产生
        // 用量的库条目**不**定格(见 `build_presets` 注释)。
        let mut pending: BTreeMap<String, String> = BTreeMap::new();
        for id in &agg.seen_provider_ids {
            if is_local_provider_id(id) && !cached.contains_key(id) {
                let key = kaya_core::usage_upload::provider_key(id, &presets);
                pending.insert(id.clone(), key);
            }
        }
        Ok::<_, UploadError>(LocalAggregate {
            buckets: agg.buckets,
            pending_keys: pending,
            skipped_bad_lines: agg.skipped_bad_lines,
            skipped_future_events: agg.skipped_future_events,
            read_failures: agg.read_failures,
            normalized_providers: agg.normalized_providers,
            normalized_models: agg.normalized_models,
            new_clock_corrections: agg.new_clock_corrections,
            observed_event_watermarks: agg.observed_event_watermarks,
            replaced_event_files: agg.replaced_event_files,
            missing_event_files: agg.missing_event_files,
        })
    })
    .await
    .map_err(|_| UploadError::Permanent("join_failed"))?
}

/// 构造聚合用的 preset 映射。
///
/// - 参与映射的 id = **模型库里的 provider** ∪ **已缓存的 provider**
///   (供应商被删掉后,缓存值仍要生效 —— 否则旧桶会被写进新维度);
/// - **缓存值优先**:已缓存的 id 用缓存里的形状(`preset:<id>` / `custom`);
/// - 新出现的 id 用模型库当前 `preset_id` 推导。
///
/// **不在这里定格首见映射**(2026-10-26 第三轮 review):把模型库里**从未
/// 产生用量**的 provider 也冻在当下 `preset_id` 上是超范围的 —— 用户之后
/// 把该条目改指向别的 preset,它的新用量会永远记到旧维度。首见映射只由
/// **本轮实际出桶**的 id 产生(见 `aggregate_local` 的 `seen_provider_ids`
/// 循环),那才是契约要保护的「已上传的旧桶换维度」场景。
fn build_presets(
    providers: &[crate::model_library::ModelProvider],
    cached: &BTreeMap<String, String>,
) -> BTreeMap<String, Option<String>> {
    let library: BTreeMap<&str, Option<String>> = providers
        .iter()
        .map(|p| (p.id.as_str(), p.preset_id.clone()))
        .collect();
    let mut ids: BTreeSet<String> = providers.iter().map(|p| p.id.clone()).collect();
    ids.extend(cached.keys().cloned());
    let mut presets: BTreeMap<String, Option<String>> = BTreeMap::new();
    for id in ids {
        if !is_local_provider_id(&id) {
            continue;
        }
        let effective: Option<String> = match cached.get(&id) {
            Some(prev) => decode_cached_provider_key(prev),
            None => library.get(id.as_str()).cloned().flatten(),
        };
        presets.insert(id, effective);
    }
    presets
}

/// 本地供应商 id 形状:`p_` + 8 位小写 hex(整串判定)。
fn is_local_provider_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("p_") else {
        return false;
    };
    rest.len() == 8
        && rest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// 缓存的 `provider_key` → 聚合用的 preset 值。
///
/// 只会写入 `preset:<preset_id>` / `custom` 两种形状(§2.4 白名单);
/// 解不出来的形状一律 fail-closed 归 `custom`。
fn decode_cached_provider_key(key: &str) -> Option<String> {
    let rest = key.strip_prefix("preset:")?;
    let mut chars = rest.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => {}
        _ => return None,
    }
    if !rest
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
    {
        return None;
    }
    Some(rest.to_string())
}

/// 同步失败的诊断日志(**零内容**:只有固定码与计数)。
///
/// 计数 = 本轮跳过的坏行数 / 未来事件数;**不含**行内容、路径、时间戳、
/// 账号、供应商名。
async fn log_sync_failure(deps: &SyncDeps, failure: &SyncFailure) {
    let Some(dir) = &deps.log_dir else {
        return;
    };
    let payload = json!({
        "error": failure.error.code(),
        "skipped_bad_lines": failure.skipped_bad_lines,
        "skipped_future_events": failure.skipped_future_events,
        "normalized_providers": failure.normalized_providers,
        "normalized_models": failure.normalized_models,
    });
    // 失败日志维持 warn 级(与既往一致);归一化兜底计数同样带出来,
    // 「命中兜底 ⇒ 本地 warn」的信号不因本轮失败而丢失。
    let _ = kaya_core::app_log::io::append_line_in(dir, "usage-upload", "warn", payload).await;
}

/// 同步成功的诊断日志(**零内容**:只有固定码与计数)。
///
/// 计数 = 桶数 / 批数 / 接受数 / 写入数 / 丢弃数 / 跳过数(坏行、未来
/// 事件)/ 归一化兜底数(provider / model);**不含**桶内容、时间戳、
/// 账号、供应商名。
///
/// 命中归一化兜底(契约 §2.4:未知 provider / 异常 model id ⇒
/// `custom` / `default`)时升为 **warn** —— 兜底意味着本地数据里有
/// 自由文本形态的标识被截住(防误填的 base_url 等上云),值得看见。
async fn log_sync_success(deps: &SyncDeps, outcome: &SyncOutcome) {
    let Some(dir) = &deps.log_dir else {
        return;
    };
    let payload = json!({
        "state": if outcome.skipped.is_some() { "skipped" } else { "ok" },
        "skipped_reason": outcome.skipped,
        "batches_sent": outcome.batches_sent,
        "buckets_sent": outcome.buckets_sent,
        "accepted": outcome.accepted,
        "updated": outcome.updated,
        "discarded": outcome.discarded,
        "backfilled": outcome.backfilled,
        "skipped_bad_lines": outcome.skipped_bad_lines,
        "skipped_future_events": outcome.skipped_future_events,
        "normalized_providers": outcome.normalized_providers,
        "normalized_models": outcome.normalized_models,
    });
    let level = if outcome.normalized_providers > 0 || outcome.normalized_models > 0 {
        "warn"
    } else {
        "info"
    };
    let _ = kaya_core::app_log::io::append_line_in(dir, "usage-upload", level, payload).await;
}

/// token 失败类别 → 上传器错误类别(**纯函数**,可单测)。
///
/// 上游 / keychain 的原始错误串**绝不外泄**:只把类别搬过来。
fn classify_token_failure(kind: crate::auth_tauri::ChatTokenErrorKind) -> UploadError {
    match kind {
        // 会话失效 / 未登录 / 订阅过期 ⇒ 等下一次登录态变化(不 tight loop)。
        crate::auth_tauri::ChatTokenErrorKind::Unauthorized => UploadError::Unauthorized,
        // 网络 / 传输层失败 / 超时 ⇒ 退避阶梯,恢复后自动重试。
        crate::auth_tauri::ChatTokenErrorKind::Network => UploadError::Network,
        // 其它本地永久错误 ⇒ 停自动重试。
        crate::auth_tauri::ChatTokenErrorKind::Permanent => {
            UploadError::Permanent("usage_upload_token_unavailable")
        }
    }
}

/// 生产 token provider:走真实登录态(`auth_tauri::chat_access_token`)。
///
/// **保留错误类别**(I2):上游 / keychain 的原始错误串可能带路径、用户
/// 内容,绝不能外泄 —— 这里只把错误映射成固定类别:
///
/// - 会话失效 / 未登录 / 订阅过期 ⇒ `Unauthorized`(等下一次登录态变化);
/// - 网络 / 传输层失败 / 超时 / keychain 临时故障 ⇒ `Network`(进退避
///   阶梯,网络恢复后自动重试);
/// - 其它本地永久错误 ⇒ `Permanent`(停自动重试)。
///
/// ⚠ 早先的实现把**所有**失败一律归 `Permanent("usage_upload_token_unavailable")`
/// ⇒ 离线时首次同意就永久停在 `usage_upload_token_unavailable`(60s 检查也不会
/// 重试)。现在网络类失败会自己恢复。
pub struct AuthTokenProvider<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
    staging: bool,
}

impl<R: tauri::Runtime> AuthTokenProvider<R> {
    /// 构造(生产装配时传入 AppHandle 与 staging 旗标)。
    pub fn new(app: tauri::AppHandle<R>, staging: bool) -> Self {
        Self { app, staging }
    }
}

#[async_trait]
impl<R: tauri::Runtime> TokenProvider for AuthTokenProvider<R> {
    async fn token(&self, force: bool) -> Result<String, UploadError> {
        use tauri::Manager;
        let state = self.app.state::<crate::auth_tauri::AuthState>();
        crate::auth_tauri::chat_access_token_typed_for_scope(
            &self.app,
            &state,
            self.staging,
            force,
            kaya_core::net::proxy::ProxyScope::Usage,
        )
        .await
        .map_err(|failure| classify_token_failure(failure.kind))
    }
}

/// 生产会话源:账号取自登录快照,平台 / 版本取自运行时。
pub struct AuthSessionSource<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
}

impl<R: tauri::Runtime> AuthSessionSource<R> {
    /// 构造(生产装配时传入 AppHandle)。
    pub fn new(app: tauri::AppHandle<R>) -> Self {
        Self { app }
    }
}

#[async_trait]
impl<R: tauri::Runtime> SessionSource for AuthSessionSource<R> {
    async fn account_id(&self) -> Option<String> {
        use tauri::Manager;
        let state = self.app.state::<crate::auth_tauri::AuthState>();
        let snapshot = state.snapshot.read().await;
        snapshot.as_ref().map(|s| s.user_id.clone())
    }

    fn platform(&self) -> &'static str {
        match std::env::consts::OS {
            "macos" => "macos",
            "windows" => "windows",
            _ => "linux",
        }
    }

    fn app_version(&self) -> String {
        self.app.package_info().version.to_string()
    }

    fn login_epoch(&self) -> u64 {
        use tauri::Manager;
        let state = self.app.state::<crate::auth_tauri::AuthState>();
        state
            .login_generation
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// 生产状态事件发射器(Tauri 事件 `usage-upload:status`)。
///
/// 载荷 = [`UsageUploadStatus`]:与 `usage_upload_get_status` 同形。
pub struct TauriStatusEmitter<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
}

impl<R: tauri::Runtime> TauriStatusEmitter<R> {
    /// 构造(生产装配时传入 AppHandle)。
    pub fn new(app: tauri::AppHandle<R>) -> Self {
        Self { app }
    }
}

impl<R: tauri::Runtime> StatusEmitter for TauriStatusEmitter<R> {
    fn emit_status(&self, status: &UsageUploadStatus) {
        use tauri::Emitter;
        let _ = self.app.emit(USAGE_UPLOAD_STATUS_EVENT, status);
    }
}

// ---------------------------------------------------------------------------
// 状态 DTO、命令层与后台调度
// ---------------------------------------------------------------------------

/// worker 的**检查**间隔(60s):查开关 / 账号 / 退避到期 / 网络恢复。
const WORKER_CHECK_INTERVAL_SECS: u64 = 60;

/// 两轮同步(兜底路径)之间的最小间隔(5min)。
///
/// 60s 只是「检查」频率;真正上传 5min 一轮 —— 检查频率高是为了让
/// 「网络恢复」「退避到期」能被及时发现,而不是为了多传。
///
/// 「跳过」的一轮(游标领先 ⇒ 等待云端时钟)也计入这个间隔 —— 否则等
/// 云端时钟追上来的那段时间里,60s 检查会变成每 60s 一次 coverage 轮询。
const UPLOAD_INTERVAL_SECS: i64 = 300;

/// 用量事件触发的 **trailing debounce**(5s)。
///
/// 一串连续事件**合并**成一轮上传(不是每事件一轮 HTTP):每来一条事件
/// 就把窗口**续期**一次 ⇒ 通常在**最后一条之后**再等一个窗口;持续不
/// 断的事件由**兜底上限**(见 `usage_max_wait`,默认一档兜底间隔)收口,
/// 保证上传既不被拖死、轮次之间也仍有间隔。
///
/// 事件路径**不受** [`UPLOAD_INTERVAL_SECS`] 的 5min 最小间隔限制
/// (近实时),但退避 / 自动暂停 / 等登录代际 / consent 闸门一条都不绕。
const USAGE_EVENT_DEBOUNCE_SECS: u64 = 5;

/// 「在途占用 ⇒ 跳过本轮」之后的短重试延迟(秒)。
///
/// 撞上在途同步(手动同步 / 另一个 kaya 进程)时本轮跳过,但**不得**等满
/// 60s tick 才补轮 —— 1s 后就重试(重试本身只是再抢一次单飞闸,零成本)。
const INFLIGHT_RETRY_SECS: u64 = 1;

/// 网络类退避阶梯(秒):1m → 2m → 4m → 8m → 16m(封顶)。
///
/// 5xx 与传输层失败都归 Network ⇒ 同一张阶梯。429 用服务端给的
/// `Retry-After` 覆盖它(见 `handle_error`)。
const BACKOFF_LADDER_SECS: [u64; 5] = [60, 120, 240, 480, 960];

/// 前端可见的上传状态(**零敏感信息**)。
///
/// 字段口径:
/// - `enabled`:**有效开启**(未开启 / 换账号 / 撤销 / 同意版本过期 ⇒
///   false);
/// - `consent_required`:需要用户(重新)点同意 —— 同意版本缺失 / 过期 /
///   已撤销时为 true;单纯「关开关」不改同意,仍是 false;
/// - `consent_version`:状态里记录的同意版本(空串 = 从未同意);
/// - `device_id`:设备标识(**已落盘**才有值);
/// - `bucket_size`:当前桶粒度(`hour` / `day`);
/// - `backfill_pending`:首次回填还没跑完(**只在有效开启时**为 true ——
/// - `last_sync_at`:上次成功同步的时刻(RFC3339,本机状态持久化);
/// - `last_error`:上次失败的**固定码**(进程内);
/// - `last_result`:最近一轮结果的固定短码,`last_result_buckets` 为
///   成功更新桶数,`waiting_until` 为等待游标(均零用量内容);
/// - `last_result_reason`:`skipped` 的**跳过原因**固定短码
///   (`cancelled` / `not_consented` / `not_logged_in` / `account_mismatch`
///   / `device_revoked` / `locked`),前端据此区分「取消前可能已发出
///   部分批次」与「零发送」的文案;非 skipped 结果恒为 null;
/// - `revoked`:设备已被撤销(之后零网络);
/// - `syncing`:此刻是否有一轮同步在途。
///
/// **不含**账号 id、JWT、桶内容、原始事件 —— 与审计的零内容口径一致。
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct UsageUploadStatus {
    /// 是否已开启上传。
    pub enabled: bool,
    /// 是否需要(重新)取得用户同意。
    pub consent_required: bool,
    /// 已记录的同意版本(空串 = 从未同意)。
    pub consent_version: String,
    /// 设备标识(未落盘时为 None)。
    pub device_id: Option<String>,
    /// 当前桶粒度。
    pub bucket_size: Option<String>,
    /// 首次回填是否还没跑完。
    pub backfill_pending: bool,
    /// 上次成功同步时刻(RFC3339)。
    pub last_sync_at: Option<String>,
    /// 上次失败的固定码。
    pub last_error: Option<String>,
    /// 最近一轮结果的固定短码。
    pub last_result: Option<String>,
    /// 最近成功轮次服务端更新的桶数(仅 synced)。
    pub last_result_buckets: Option<u64>,
    /// `skipped` 的跳过原因固定短码(其它结果恒为 None)。
    pub last_result_reason: Option<String>,
    /// 等待时的有效同步窗口下界(RFC3339)。
    pub waiting_until: Option<String>,
    /// 设备是否已被撤销。
    pub revoked: bool,
    /// 是否有一轮同步在途。
    pub syncing: bool,
    /// **上传被暂停的原因**(固定短码;`null` = 未被暂停)。
    ///
    /// - `account_changed`:检测到**账号切换** ⇒ 上传已停、同意作废,
    ///   用户需重新确认开启(2026-10-30:此前这条路径**完全静默** ——
    ///   开关自己变灰、历史不再上传,界面却只显示「已关闭」)。
    /// - `consent_version_changed`:用户同意过,但同意的是**旧版数据
    ///   说明**(同意版本升级 ⇒ 旧同意作废)⇒ 同样让开关在**升级后**自
    ///   己变灰,必须明说原因。
    /// - `revoked`:诊断码；界面使用独立撤销横幅展示。
    ///
    /// 与 `consent_required` 的区别:后者只说「需要重新同意」,前者说
    /// **为什么** —— 没有它,用户无法区分「我关的」与「被换号顶掉的」。
    pub paused_reason: Option<String>,
    /// **历史回填(最近 30 天)被抑制的原因**(固定短码;`null` = 未抑制)。
    ///
    /// - `toggle_off`:同账号关闭上传期间(重开后恢复回填)。
    /// - `account_change`:换账号(身份隔离 —— 旧账号历史永不上传)。
    /// - `revoked`:撤销(身份隔离)。
    ///
    /// ⚠ 这是「**系统已声称上传、历史其实没传**」的诚实化字段:抑制期间
    /// 每轮同步只传当前桶,界面若只显示「已同步 N 个桶」就会被读成
    /// 「历史也传了」。前端据此明说「最近 30 天未上传(原因)」。
    pub backfill_suppression_reason: Option<String>,
    /// 是否可以**显式要求**回填最近 30 天本机历史(界面据此显示按钮)。
    ///
    /// 条件 = 已同意且在上传 + 回填正被抑制 + 抑制原因是**换账号**
    /// (`account_change`)。**撤销态不提供**(撤销是明确动作,不再复活);
    /// `toggle_off` 不提供(重开开关本身就恢复回填资格)。
    pub backfill_history_available: bool,
    /// 供历史确认提交复验的opaque范围；不是授权令牌，不可跨身份消费。
    pub history_scope: Option<String>,
    /// 普通开启的预览范围；关闭操作不需要也不校验此值。
    pub consent_scope: Option<String>,
    /// 已知撤销不可放宽下界，UI如实说明实际历史范围。
    pub history_not_before: Option<String>,
}

/// 运行期状态(**纯内存**,不落盘)。
///
/// 落盘的只有 [`PersistedUploadState`];这里放的是「这一轮
/// 进程里」的调度态:退避档位、自动重试暂停、登录态等待、上次同步
/// 时刻。重启后自然回到初始值(重新自发现即可)。
#[derive(Default, Debug)]
struct RuntimeState {
    /// 上次成功同步的时刻。
    last_sync_at: Option<DateTime<Utc>>,
    /// 上次失败的固定码。
    last_error: Option<String>,
    /// 最近一轮结果的固定短码。
    last_result: Option<String>,
    /// 最近成功轮次服务端更新的桶数。
    last_result_buckets: Option<u64>,
    /// `skipped` 的跳过原因固定短码。
    last_result_reason: Option<String>,
    /// 等待时的有效同步窗口下界。
    waiting_until: Option<DateTime<Utc>>,
    /// 最近结果是否来自手动同步;自动空轮次不得覆盖它,实际新上传仍可更新。
    last_result_is_manual: bool,
    /// 是否有一轮同步在途。
    syncing: bool,
    /// 自动重试已暂停(永久类错误 / 重算仍失败)—— 等手动同步。
    auto_paused: bool,
    /// 401 之后等待的登录代际(变了才自动重试)。
    await_login_epoch: Option<u64>,
    /// 退避阶梯档位(0 = 第一档)。
    backoff_step: usize,
    /// 退避到期时刻。
    backoff_until: Option<DateTime<Utc>>,
    /// 上次**跑过一轮**的时刻(5min 间隔判定)。
    ///
    /// 「跳过」的一轮(游标领先)也计入 —— 否则等云端时钟追上来的那段
    /// 时间里,60s 兜底检查会变成每 60s 一次的 coverage 轮询。
    last_upload_at: Option<DateTime<Utc>>,
    /// 运行时事实:**正在等云端时钟追上游标**(上一轮是 `cursor_ahead`
    /// 跳过)。
    ///
    /// 等待期间**事件驱动路径也必须受「两轮 ≥5min」限制** —— 事件
    /// 路径本来是为「近实时」放开的,但那只在**正常**轮次成立:游标
    /// 领先时每一轮都必然是「跳过」(窗口为空),放任事件路径只会把
    /// 等待期变成「每事件一次 coverage」的高频轮询(60s 兜底路径已经
    /// 被 `last_upload_at` 节流,事件路径原先没被节流 ⇒ 两条路径的
    /// 请求量都压在一个 5min 间隔的**兜底**上,却按「每事件」计)。
    ///
    /// - 置位:一轮的结果是 `cursor_ahead` 跳过;
    /// - 清零:一轮**真的跑完**(非跳过)或 [`UploadEngine::reset_runtime`]
    ///   (同意 / 换账号后是一次新的上传身份);
    /// - 失败**保留**(失败有自己的退避阶梯,不该顺手放行事件路径)。
    ///
    /// **纯运行时事实**:不进状态 DTO、不落盘(重启后自然重算)。
    cursor_ahead_waiting: bool,
    /// 设备已被撤销(云端返回 `device_revoked`)—— **运行时**事实。
    ///
    /// 与落盘状态里的 `revoked` 分开记:撤销态**落盘失败**时(锁被占 /
    /// 写盘失败)状态文件里可能还写着「已开启且已同意」—— 若只看状态
    /// 文件,下一轮(以及手动同步)会继续打云端。这个标记保证**撤销后
    /// 零网络**,直到撤销态真正落盘或用户重新同意。
    revoked_pending: bool,
}

/// 锁内改状态(**锁内重读 → 改 → 写回**)。
///
/// 先持旧共享锁，再持与同步相同的目标锁(`upload-<部署>.lock`):
/// - 命令改状态与 worker 同步不会交错;
/// - 不会出现「读-改-写」裸写覆盖同步刚推进的游标;
/// - 锁被占(另一个 kaya 进程正在同步)⇒ `UploadError::Locked`。
///
/// **没变化就不写盘**:worker 每 60s 跑一次收敛,若每次都重写状态文件
/// 就是无谓的 IO(还会在「状态文件不存在」时凭空把它建出来)。
///
/// 文件 IO 放 `spawn_blocking`(不占 async runtime 线程)。
///
/// `account` = 当前登录账号(可空):非空时**在锁内**先做一次旧版共享
/// 状态的迁移(见 [`load_or_migrate_state`])—— 统一先旧共享锁再目标锁
/// 完成,否则「迁移抢不到锁 ⇒ 另一条路径先把默认态文件建出来 ⇒ 迁移
/// 永久失效」的竞态会吃掉用户的同意 / 设备身份。
///
/// `account` 传**拥有的 `String`**(不是 `&str`):闭包要 `'static`
/// (跨 `spawn_blocking` 边界)。
async fn mutate_state<T: Send + 'static>(
    deps: &SyncDeps,
    account: Option<String>,
    f: impl FnOnce(&mut PersistedUploadState) -> Result<T, UploadError> + Send + 'static,
) -> Result<T, UploadError> {
    #[cfg(test)]
    deps.mutate_attempts
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let state_path = deps.state_path.clone();
    let lock_path = deps.lock_path.clone();
    let legacy_state_path = deps.legacy_state_path.clone();
    let log_dir = deps.log_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let result = with_migration_locks(&legacy_state_path, &lock_path, || {
            let mut state = load_or_migrate_state(
                &state_path,
                legacy_state_path.as_path(),
                account.as_deref(),
                log_dir.as_deref(),
            )?;
            let before = state.clone();
            let out = f(&mut state)?;
            if state != before {
                save_state(&state_path, &state)?;
            }
            Ok(out)
        });
        if result.is_ok() {
            let _ = try_retire_legacy_source(&legacy_state_path);
        }
        result
    })
    .await
    .map_err(|_| UploadError::Permanent("join_failed"))?
}

/// 锁内「读状态,必要时先迁移」(**必须在跨进程锁内调用**)。
///
/// **为什么迁移必须在锁内**:迁移是**一次性**的 —— 目标文件一旦被别的
/// 路径先建出来(默认态),`target_path.exists()` 就永远为真 ⇒ 旧版共享
/// 文件里的同意 / 设备身份 / 供应商维度映射**永久失联**(症状恰好是本
/// 次要修的「开关要重开 + 控制台多一台设备」)。若迁移与状态变更分两次
/// 抢锁,「迁移抢不到锁 ⇒ 另一条路径先建默认态文件」就会把迁移永久废掉。
///
/// 已存在但损坏或不可读的旧状态必须 fail-closed;迁移写失败也不可回退
/// 默认态,否则会永久丢掉撤销与账号隔离证据。
fn load_or_migrate_state(
    state_path: &Path,
    legacy_state_path: &Path,
    account: Option<&str>,
    _log_dir: Option<&Path>,
) -> Result<PersistedUploadState, UploadError> {
    // 本部署已有状态 ⇒ 直接读(迁移只做一次)。
    if state_path.exists() {
        let mut state = load_state(state_path)?;
        if state
            .migration_receipt
            .as_ref()
            .is_some_and(|r| !r.verified)
        {
            let account = account.ok_or(UploadError::StateIo)?;
            migrate_legacy_state(legacy_state_path, state_path, account)?;
            state = load_state(state_path)?;
        }
        // 锁内将保守转换落盘并读回，之后才允许授权操作。
        let original: serde_json::Value = serde_json::from_slice(
            &std::fs::read(state_path).map_err(|_| UploadError::StateInvalid)?,
        )
        .map_err(|_| UploadError::StateInvalid)?;
        if original.get("version").and_then(|v| v.as_u64()) == Some(1) {
            save_state(state_path, &state)?;
        }
        return Ok(state);
    }
    if let Some(account) = account {
        match migrate_legacy_state(legacy_state_path, state_path, account) {
            Ok(true) => return load_state(state_path),
            Ok(false) => {}
            Err(err) => return Err(err),
        }
    }
    load_state(state_path)
}

/// worker 的唤醒来源(决定本轮闸门与是否收敛账号)。
///
/// - `Tick`:60s 周期检查(兜底同步 / 退避到期 / 网络恢复);
/// - `Immediate`:立即 kick(同意 / 账号变化 / 手动同步)—— 不等 debounce;
/// - `Usage`:用量事件已落盘 —— 走 ~5s trailing debounce 合并后上传。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerWake {
    Tick,
    Immediate,
    Usage,
}

/// 可选时长 sleep:`None` ⇒ 永不完成(用于 `select!` 的可选分支)。
///
/// 用 `pending()` 而不是「零时长 sleep」——后者会立刻完成 ⇒ select 立刻
/// 返回 ⇒ 空转忙循环。
async fn sleep_opt(d: Option<std::time::Duration>) {
    match d {
        Some(d) => tokio::time::sleep(d).await,
        None => std::future::pending::<()>().await,
    }
}

/// 确认范围绑定部署、授权代际、身份与登录代际；只返回摘要，不暴露账号。
fn history_scope(
    state: &PersistedUploadState,
    deployment: kaya_core::usage_stats::UsageDeployment,
    login_epoch: u64,
) -> String {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(&(
        deployment.as_str(),
        &state.evidence_epoch,
        &state.device_id,
        &state.account_id,
        login_epoch,
        state.revocation_floor,
        state.events_not_before,
    ))
    .expect("serializable scope");
    format!("{:x}", Sha256::digest(bytes))
}

fn consent_scope(
    state: &PersistedUploadState,
    deployment: kaya_core::usage_stats::UsageDeployment,
    login_epoch: u64,
    exists: bool,
) -> String {
    use sha2::{Digest, Sha256};
    let fresh = !state.enabled
        && state.consent_version.is_none()
        && !state.backfill_done
        && !state.backfill_suppressed
        && !state.revoked
        && !state.revocation_pending
        && state.revocation_floor.is_none();
    let identity =
        (exists && !fresh).then(|| (&state.evidence_epoch, &state.account_id, &state.device_id));
    let bytes = serde_json::to_vec(&(deployment.as_str(), login_epoch, identity))
        .expect("serializable scope");
    format!("{:x}", Sha256::digest(bytes))
}

/// 上传引擎:命令入口 + 后台 worker 共用的状态机。
///
/// 一个进程一个实例(Tauri 托管态 `UsageUploadState` 持有它)。
pub struct UploadEngine {
    deps: SyncDeps,
    /// 状态事件发射器(可空 ⇒ 不发事件)。
    emitter: Option<Arc<dyn StatusEmitter>>,
    /// 进程内**单飞**闸:同一时刻只跑一轮同步(手动 / worker 共用)。
    inflight: tokio::sync::Mutex<()>,
    /// 运行期调度状态。
    runtime: std::sync::Mutex<RuntimeState>,
    /// 立即 kick(同意 / 账号变化 / 手动同步)。
    kick: tokio::sync::Notify,
    /// 用量事件唤醒(与「立即 kick」**分开**:事件路径走 trailing
    /// debounce 合并连续事件)。
    usage_notify: tokio::sync::Notify,
    /// 用量事件代际(每次**成功落盘** +1)。
    usage_gen: std::sync::atomic::AtomicU64,
    /// 已被成功同步覆盖的用量事件代际。
    usage_gen_covered: std::sync::atomic::AtomicU64,
    /// 用量事件 debounce 时长(毫秒;默认 5s,测试可注入更短时长)。
    usage_debounce_ms: std::sync::atomic::AtomicU64,
    /// 用量事件 debounce 的**兜底上限**(毫秒;默认 = 兜底同步那一档
    /// 5min)。trailing debounce 在连续事件下会一直续期,这个上限保证
    /// 上传不会被饿死(5 分钟兜底同步的保证不丢)。
    usage_max_wait_ms: std::sync::atomic::AtomicU64,
    /// 「在途占用 ⇒ 跳过本轮」之后的短重试延迟(毫秒;默认 1s)。
    ///
    /// 撞上在途同步时本轮跳过,但**不得**等满 60s tick 才补轮(在途那轮
    /// 结束时会 kick、事件 debounce 也会到期;这里再兜一个短重试)。
    usage_retry_ms: std::sync::atomic::AtomicU64,
    /// 迁移失败日志**每进程只记一次**(查状态是高频路径,锁被占是常态
    /// 竞争 ⇒ 每轮都记会把 app_log 刷爆)。
    migration_logged: std::sync::atomic::AtomicBool,
}

impl UploadEngine {
    /// 构造(带状态事件发射器)。
    pub fn with_emitter(deps: SyncDeps, emitter: Option<Arc<dyn StatusEmitter>>) -> Self {
        Self {
            deps,
            emitter,
            inflight: tokio::sync::Mutex::new(()),
            runtime: std::sync::Mutex::new(RuntimeState::default()),
            kick: tokio::sync::Notify::new(),
            usage_notify: tokio::sync::Notify::new(),
            usage_gen: std::sync::atomic::AtomicU64::new(0),
            usage_gen_covered: std::sync::atomic::AtomicU64::new(0),
            usage_debounce_ms: std::sync::atomic::AtomicU64::new(USAGE_EVENT_DEBOUNCE_SECS * 1000),
            usage_max_wait_ms: std::sync::atomic::AtomicU64::new(
                UPLOAD_INTERVAL_SECS as u64 * 1000,
            ),
            usage_retry_ms: std::sync::atomic::AtomicU64::new(INFLIGHT_RETRY_SECS * 1000),
            migration_logged: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// 生产构造:真实登录态 / 模型库 / 数据目录 + Tauri 事件发射器。
    pub fn production<R: tauri::Runtime>(
        app: tauri::AppHandle<R>,
        region: crate::auth_region::Region,
        staging: bool,
    ) -> Result<Self, UploadError> {
        let deps = SyncDeps::production(app.clone(), region, staging)?;
        let emitter: Arc<dyn StatusEmitter> = Arc::new(TauriStatusEmitter::new(app));
        Ok(Self::with_emitter(deps, Some(emitter)))
    }

    /// 当前状态 DTO(**不阻塞**在途同步;只读文件 + 内存)。
    pub fn status(&self) -> UsageUploadStatus {
        let rt = self.runtime.lock().unwrap();
        // 撤销的**运行时**事实(落盘失败时状态文件里可能还没有)。
        let revoked = rt.revoked_pending;
        let mut out = UsageUploadStatus {
            enabled: false,
            consent_required: true,
            consent_version: String::new(),
            device_id: None,
            bucket_size: None,
            backfill_pending: false,
            last_sync_at: rt.last_sync_at.map(|t| t.to_rfc3339()),
            last_error: rt.last_error.clone(),
            last_result: rt.last_result.clone(),
            last_result_buckets: rt.last_result_buckets,
            last_result_reason: rt.last_result_reason.clone(),
            waiting_until: rt.waiting_until.map(|t| t.to_rfc3339()),
            revoked: false,
            syncing: rt.syncing,
            paused_reason: None,
            backfill_suppression_reason: None,
            backfill_history_available: false,
            history_scope: None,
            consent_scope: None,
            history_not_before: None,
        };
        let loaded = if self.deps.state_path.exists() {
            load_state(&self.deps.state_path)
        } else {
            // 目标未建立时也须把损坏的旧状态错误暴露给查询界面。
            load_legacy_state(&self.deps.legacy_state_path)
                .map(|state| state.unwrap_or_else(PersistedUploadState::disabled_default))
        };
        match loaded {
            Ok(state) => {
                let exists = self.deps.state_path.exists() || self.deps.legacy_state_path.exists();
                out.consent_scope = Some(consent_scope(
                    &state,
                    self.deps.deployment,
                    self.deps.session.login_epoch(),
                    exists,
                ));
                if out.last_sync_at.is_none() {
                    out.last_sync_at = state.last_sync_at.map(|t| t.to_rfc3339());
                }
                // 「有效开启」= 同意版本是**当前**版本 + 未撤销 + 已绑定
                // 账号 + 状态里的开关是开的。过期 consent 版本的旧同意
                // **不算开启**(否则界面显示「已开启」,后端却静默跳过)。
                let effective =
                    self.deps.state_path.exists() && consent_is_current(&state) && !revoked;
                out.enabled = effective;
                // 「需要重新同意」= 同意版本缺失 / 不是当前版本 / 已撤销。
                // 单纯关开关不改同意 ⇒ 不要求重新点同意。
                out.consent_required = state.consent_version.as_deref()
                    != Some(USAGE_UPLOAD_CONSENT_VERSION)
                    || state.revoked
                    || revoked;
                out.consent_version = state.consent_version.clone().unwrap_or_default();
                out.device_id = if self.deps.state_path.exists() {
                    Some(state.device_id.clone())
                } else {
                    None
                };
                out.bucket_size = state.bucket_size.map(|b| b.as_str().to_string());
                // 「正在回填」只在**真的会上传**时显示:未开启 / 未同意 /
                // 已撤销时不得显示回填进度(否则零上传却提示「正在回填
                // 最近 30 天」,与事实矛盾)。
                out.backfill_pending =
                    effective && !state.backfill_done && !state.backfill_suppressed;
                out.revoked = state.revoked || revoked;
                // 回填抑制原因(固定短码)—— 让界面能明说「最近 30 天
                // **没有**上传(及原因)」,而不是让「已同步 N 个桶」被
                // 读成「历史也传了」。
                out.backfill_suppression_reason =
                    state
                        .backfill_suppression_reason
                        .map(|reason| match reason {
                            BackfillSuppressionReason::LegacyUnverified => {
                                "legacy_unverified".to_string()
                            }
                            BackfillSuppressionReason::ToggleOff => "toggle_off".to_string(),
                            BackfillSuppressionReason::AccountChange => {
                                "account_change".to_string()
                            }
                            BackfillSuppressionReason::Revoked => "revoked".to_string(),
                        });
                // 上传被暂停的原因(固定短码)—— 「换号导致」与「用户主动
                // 关闭」必须可区分,否则用户看到开关变灰却不知道为什么
                // (2026-10-30 修复的「静默关闭」根因之一)。
                //
                // 判据:状态被**账号切换**顶掉(同意被作废 + 抑制原因是
                // 换账号)且尚未重新同意 ⇒ `account_changed`。
                //
                // `consent_version_changed`:用户**同意过**,但同意的是
                // 旧版数据说明(同意版本升级 ⇒ 旧同意作废)⇒ 上传暂停,
                // 需重新确认一次。这同样会让开关在**升级后**自己变灰,
                // 必须明说原因(否则用户只知道「关了」)。
                //
                // ⚠ 「用户**主动**关闭上传」的形状不计「系统暂停」——
                // 否则用户在**主动关闭**上传,却被推着「重新确认」
                // (误报成「同意版本过期」)。两种形状:
                // - `toggle_off`:同账号关闭时 `disable_toggle` 记的原因;
                // - **旧版 v1 开关循环**:v3.2.2 还没有原因字段,主动关闭留下
                //   的是 `enabled = false + consent_version = v1 + 无原因`
                //   (与 `enable_after_consent` 的 `legacy_v1_toggle` 同口径)。
                out.paused_reason = if state.revoked || revoked {
                    Some("revoked".to_string())
                } else if state.backfill_suppression_reason
                    == Some(BackfillSuppressionReason::LegacyUnverified)
                    && !state.enabled
                {
                    Some("legacy_unverified".to_string())
                } else if !state.enabled
                    && state.consent_version.is_none()
                    && state.backfill_suppression_reason
                        == Some(BackfillSuppressionReason::AccountChange)
                {
                    Some("account_changed".to_string())
                } else if state.consent_version.is_some()
                    && state.consent_version.as_deref() != Some(USAGE_UPLOAD_CONSENT_VERSION)
                    && !user_turned_off_deliberately(&state)
                {
                    Some("consent_version_changed".to_string())
                } else {
                    None
                };
                // 「可以显式要求回填历史」= 已同意且在上传 + 回填正被抑制
                // + 抑制原因是**换账号**。撤销态不提供(撤销是明确动作,
                // 不再复活);`toggle_off` 不提供(重开开关本身就恢复回填
                // 资格)。
                out.backfill_history_available = effective
                    && state.backfill_suppressed
                    && matches!(
                        state.backfill_suppression_reason,
                        Some(
                            BackfillSuppressionReason::AccountChange
                                | BackfillSuppressionReason::LegacyUnverified
                        )
                    );
                out.history_not_before = state.revocation_floor.map(|t| t.to_rfc3339());
                if out.backfill_history_available {
                    out.history_scope = Some(history_scope(
                        &state,
                        self.deps.deployment,
                        self.deps.session.login_epoch(),
                    ));
                }
            }
            Err(err) => {
                // 状态损坏 ⇒ fail-closed:不上传,并把固定码透给前端。
                out.last_error = Some(err.code().to_string());
                out.revoked = revoked;
            }
        }
        out
    }

    /// 发一次状态事件(载荷 = 状态 DTO)。
    fn emit_status(&self) {
        if let Some(emitter) = &self.emitter {
            emitter.emit_status(&self.status());
        }
    }

    /// 立即 kick worker(不等 60s 检查周期)。
    pub fn kick(&self) {
        self.kick.notify_one();
    }

    /// 通知「有用量事件已**成功落盘**」(进程级监听器调用)。
    ///
    /// **非阻塞**:只递增代际 + 唤醒 worker(`Notify` 的 permit 语义:最多
    /// 存 1 个;多次通知由代际计数兜底 ⇒ 通知不丢)。绝不在这里做 IO /
    /// 网络 / 锁 —— 调用方在 blocking 写线程里。
    pub fn notify_usage_event(&self) {
        self.usage_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.usage_notify.notify_one();
    }

    /// 当前用量事件代际(测试观察用)。
    pub fn usage_event_gen(&self) -> u64 {
        self.usage_gen.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 已被成功同步覆盖的用量事件代际。
    fn usage_gen_covered(&self) -> u64 {
        self.usage_gen_covered
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 推进「已覆盖代际」(一轮**真正跑完**后才推进)。
    ///
    /// **单调**(`fetch_max`):并发 / 乱序推进都不会把高水位拉低 —— 拉低
    /// 会让同一批事件被重复处理(或已被游标越过的数据被重传)。
    fn mark_usage_gen_covered(&self, gen: u64) {
        self.usage_gen_covered
            .fetch_max(gen, std::sync::atomic::Ordering::SeqCst);
    }

    /// 设置用量事件的 trailing debounce 时长(测试注入用;生产默认 5s)。
    ///
    /// 只在测试构建里存在(生产用常量 [`USAGE_EVENT_DEBOUNCE_SECS`]),
    /// 避免留一个没人调用的公开口子。
    #[cfg(test)]
    pub fn set_usage_debounce(&self, dur: std::time::Duration) {
        self.usage_debounce_ms
            .store(dur.as_millis() as u64, std::sync::atomic::Ordering::SeqCst);
    }

    /// 当前用量事件的 trailing debounce 时长。
    fn usage_debounce(&self) -> std::time::Duration {
        std::time::Duration::from_millis(
            self.usage_debounce_ms
                .load(std::sync::atomic::Ordering::SeqCst),
        )
    }

    /// 设置用量事件 debounce 的**兜底上限**(测试注入用;生产默认 =
    /// 兜底同步那一档 5min)。
    #[cfg(test)]
    pub fn set_usage_max_wait(&self, dur: std::time::Duration) {
        self.usage_max_wait_ms
            .store(dur.as_millis() as u64, std::sync::atomic::Ordering::SeqCst);
    }

    /// 当前用量事件 debounce 的兜底上限。
    fn usage_max_wait(&self) -> std::time::Duration {
        std::time::Duration::from_millis(
            self.usage_max_wait_ms
                .load(std::sync::atomic::Ordering::SeqCst),
        )
    }

    /// 设置「在途占用 ⇒ 跳过本轮」之后的短重试延迟(测试注入用;生产
    /// 默认 [`INFLIGHT_RETRY_SECS`] = 1s)。
    #[cfg(test)]
    pub fn set_usage_retry_delay(&self, dur: std::time::Duration) {
        self.usage_retry_ms
            .store(dur.as_millis() as u64, std::sync::atomic::Ordering::SeqCst);
    }

    /// 当前短重试延迟。
    fn usage_retry_delay(&self) -> std::time::Duration {
        std::time::Duration::from_millis(
            self.usage_retry_ms
                .load(std::sync::atomic::Ordering::SeqCst),
        )
    }

    /// 开关上传。
    ///
    /// - `enabled = true`:必须带**当前**同意版本(否则
    ///   `usage_upload_consent_required`),且必须已登录(否则
    ///   `usage_upload_login_required`);成功后走
    ///   [`enable_after_consent`] 落盘(撤销态 ⇒ 新设备 id + 只传授权后
    ///   的当前桶),
    ///   并立即 kick worker 去传一轮。
    /// - `enabled = false`:走 [`disable_toggle`] 落盘(停上传 + 游标推到
    ///   下一桶边界);**不调用云端**(更没有 DELETE —— 关开关只是本机
    ///   行为,云端数据不删)。落盘撞跨进程锁(`Locked`)时**带界重试**
    ///   (见 [`persist_disabled`])—— 否则关闭态没落盘,状态仍是「已开启」。
    ///
    /// ⚠ 关闭路径会**先置位取消闸、再等在途同步**:在途同步可能正卡在
    /// 429 的 `Retry-After` 等待里(不打断它,用户点「关闭上传」会一直
    /// 等,按钮像没反应)。取消闸在**关闭态落盘之后**复位(无论落盘成功
    /// 与否 —— 一次失败的关闭不得永久抑制后续同步);带界重试期间取消闸
    /// **保持置位**(本进程不在重试窗口里起另一轮上传)。
    ///
    /// 关闭路径另挂一个 **RAII 复位守卫**([`CancelReset`]):命令 future
    /// 被 abort / drop 时(调用方取消、窗口关闭)关闭态**永远不会落盘**,
    /// 落盘后的那句复位**永远不会执行** ⇒ 取消闸会永久置位 ⇒ 后续每一轮
    /// 同步都被 `skipped("cancelled")` 跳过。守卫的 `Drop` 覆盖**所有**
    /// 退出路径(正常返回 / 早退报错 / future 被 drop)。
    fn unlocked_consent_scope(&self, login_epoch: u64) -> Result<String, UploadError> {
        let exists = self.deps.state_path.exists() || self.deps.legacy_state_path.exists();
        let state = if self.deps.state_path.exists() {
            load_state(&self.deps.state_path)?
        } else {
            load_legacy_state(&self.deps.legacy_state_path)?
                .unwrap_or_else(PersistedUploadState::disabled_default)
        };
        Ok(consent_scope(
            &state,
            self.deps.deployment,
            login_epoch,
            exists,
        ))
    }

    pub async fn set_enabled_scoped(
        &self,
        enabled: bool,
        consent_version: Option<&str>,
        expected_scope: Option<&str>,
    ) -> Result<UsageUploadStatus, UploadError> {
        if enabled && consent_version != Some(USAGE_UPLOAD_CONSENT_VERSION) {
            // 同意版本不匹配 ⇒ 旧口径的同意不算数(换版本要重新点一次)。
            return Err(UploadError::Permanent("usage_upload_consent_required"));
        }
        // 旧版共享状态 → 本部署状态的一次性迁移在 `mutate_state` **锁内**
        // 完成(见 `load_or_migrate_state`):不迁移的话,旧文件里的账号 id
        // 会与当前账号不符 ⇒ 第一次观察就被判成「换账号」⇒ 上传被静默
        // 关闭 + 换设备 id + 抑制 30 天回填)。
        // 取消闸:**先置位,再等 inflight**。
        //
        // ⚠ 置位后**不要**在 `run_round` 起点复位 —— 那会让另一轮
        // worker 同步在「取消」与「落盘关闭态」之间插进来(又一轮
        // 网络请求)。复位只发生在关闭态落盘之后(见下),外加本守卫的
        // `Drop` 兜底(命令 future 被 abort / drop 的那条路径)。
        //
        // 守卫必须活在**函数作用域**(不是 `if` 块内)—— 它要跨过下面
        // 「等 inflight」这个 await 点,在整个关闭流程期间保持置位语义。
        let _cancel_reset = if !enabled {
            self.deps.cancel.store(true, Ordering::SeqCst);
            Some(CancelReset::new(self.deps.cancel.clone()))
        } else {
            None
        };
        // 进程内单飞:等在途同步结束,避免「同步推进游标」与「命令改状态」交错。
        let _guard = self.inflight.lock().await;

        if enabled {
            let login_epoch = self.deps.session.login_epoch();
            let expected_scope = expected_scope.map(str::to_string);
            let account = self
                .deps
                .session
                .account_id()
                .await
                .ok_or(UploadError::Permanent("usage_upload_login_required"))?;
            let current_scope = self.unlocked_consent_scope(login_epoch)?;
            let Some(expected_scope_ref) = expected_scope.as_deref() else {
                return Err(UploadError::Permanent("usage_upload_history_scope_changed"));
            };
            if self.deps.session.login_epoch() != login_epoch || current_scope != expected_scope_ref
            {
                return Err(UploadError::Permanent("usage_upload_history_scope_changed"));
            }
            self.deps.client.begin_round();
            let cloud = match self.deps.client.access_token(false).await {
                Ok(token) => {
                    self.deps
                        .client
                        .set_replay_guard(Arc::new(AuthorizationReplayGuard {
                            deps: self.deps.clone(),
                            account: account.clone(),
                            login_epoch,
                        }));
                    coverage(&self.deps.client, &token).await.ok()
                }
                Err(_) => None,
            };
            let now = Utc::now();
            let event_offsets = snapshot_event_offsets(&self.deps.usage_dir).await?;
            // 运行时已知撤销(但撤销态还没落盘)⇒ 重新同意时先把撤销态补
            // 写进状态,好让 `enable_after_consent` 走「撤销后重新同意 =
            // 新设备 id」分支。
            let runtime_revoked = self.runtime.lock().unwrap().revoked_pending;
            let deps = self.deps.clone();
            let account_for_state = account.clone();
            let session = deps.session.clone();
            let scope_deps = deps.clone();
            mutate_state(&deps, Some(account_for_state.clone()), move |state| {
                let exists =
                    scope_deps.state_path.exists() || scope_deps.legacy_state_path.exists();
                if session.login_epoch() != login_epoch
                    || Some(
                        consent_scope(state, scope_deps.deployment, login_epoch, exists).as_str(),
                    ) != expected_scope.as_deref()
                {
                    return Err(UploadError::Permanent("usage_upload_history_scope_changed"));
                }
                let size = state.bucket_size.unwrap_or(UploadBucketSize::Hour);
                observe_account(state, &account_for_state, now, size);
                if runtime_revoked && !state.revoked {
                    disable_for_revoke(state);
                }
                enable_after_consent_with_coverage(
                    state,
                    &account_for_state,
                    now,
                    size,
                    cloud,
                    &event_offsets,
                );
                Ok(())
            })
            .await?;
            self.reset_runtime();
        } else {
            let now = Utc::now();
            let deps = self.deps.clone();
            // 状态文件都不存在 ⇒ 没有可关的东西(不凭空建一个文件出来)。
            let outcome = if self.deps.state_path.exists() {
                persist_disabled(&deps, now).await
            } else {
                Ok(())
            };
            // 取消闸复位:**无论关闭态是否落盘成功** —— 一次失败的
            // 「关闭」不得永久抑制后续同步(否则用户再也传不了用量,
            // 且界面上看不出原因)。
            //
            // 这句是**正常路径**的复位;命令 future 被 abort / drop 的
            // 那条路径(关闭态根本没落盘)由 `CancelReset` 的 `Drop`
            // 兜底复位(幂等,两条路径殊途同归)。
            self.deps.cancel.store(false, Ordering::SeqCst);
            outcome?;
        }

        self.emit_status();
        if enabled {
            // 同意后不等 60s 周期,立刻传一轮。
            self.kick();
        }
        Ok(self.status())
    }

    /// 独立明确历史授权，仅解除AccountChange/LegacyUnverified的普通隔离。
    /// 等待inflight后持文件锁复验预览scope、当前账号和登录代际；旧确认不换绑。
    /// 必须已开启且同意有效；当前撤销/待重新授权拒绝。只清普通事件下界，
    /// 授权转换本身不动游标；完整回填成功后按云端当前桶重定游标。
    /// 不可降低的revocation_floor与撤销永久字节排除不变，累计值只能增大。完成后立刻kick。
    pub async fn backfill_history(
        &self,
        expected_scope: &str,
    ) -> Result<UsageUploadStatus, UploadError> {
        let _guard = self.inflight.lock().await;
        if self.runtime.lock().unwrap().revoked_pending {
            return Err(UploadError::DeviceRevoked);
        }
        let login_epoch = self.deps.session.login_epoch();
        let account = self
            .deps
            .session
            .account_id()
            .await
            .ok_or(UploadError::Permanent("usage_upload_login_required"))?;
        // 进程内单飞:等在途同步结束(与 `set_enabled` 同款)—— 否则命令会
        // 撞上跨进程锁(`Locked`)并回一句「另一个 kaya 进程正在同步」,
        // 而实际是**本进程**在同步 ⇒ 文案误导、用户还得再点一次。

        let deps = self.deps.clone();
        let account_for_state = account.clone();
        let expected_scope = expected_scope.to_string();
        let session = deps.session.clone();
        let deployment = deps.deployment;
        mutate_state(&deps, Some(account_for_state.clone()), move |state| {
            if state.revoked {
                // 撤销是明确动作 ⇒ 不复活。
                return Err(UploadError::Permanent("usage_upload_device_revoked"));
            }
            if !consent_is_current(state) {
                return Err(UploadError::Permanent("usage_upload_consent_required"));
            }
            // ⚠ **只有「换账号」原因可解除** —— 撤销隔离(`revoked` 原因)
            // 不得被这个命令解除(撤销前的用量永不补传)。这条闸在**后端**,
            // 不依赖前端是否显示按钮。
            if !matches!(
                state.backfill_suppression_reason,
                Some(
                    BackfillSuppressionReason::AccountChange
                        | BackfillSuppressionReason::LegacyUnverified
                )
            ) {
                return Err(UploadError::Permanent(
                    "usage_upload_backfill_not_available",
                ));
            }
            if session.login_epoch() != login_epoch
                || state.account_id.as_deref() != Some(account_for_state.as_str())
                || history_scope(state, deployment, login_epoch) != expected_scope
            {
                return Err(UploadError::Permanent("usage_upload_history_scope_changed"));
            }
            // 显式历史边界:只清普通排除区间;归正记录**不动** —— 身份不
            // 匹配的旧归正(死归正)永远命不中,却仍是「同名替换」的持续
            // 证据:聚合侧据此把重建后的整个文件判成「被替换」⇒ 既有内容
            // 按已计数处理(不重新归属),不会被重算成更小的累计值去覆盖
            // 云端既有值。恢复只走 §11 既有重绑流程(整轮同步成功后按当前
            // 身份绑定前缀、登记替换时仍开放的桶、清旧归正),之后新增事件
            // 按既有规则恢复。
            state.evidence_epoch = uuid::Uuid::new_v4().to_string();
            state.backfill_suppressed = false;
            state.backfill_done = false;
            state.backfill_suppression_reason = None;
            state.events_not_before = None;
            state.device_boundary_pending = false;
            state.event_exclusions.clear();
            state.event_exclusions_captured = false;
            state.disabled_event_offsets = None;
            Ok(())
        })
        .await?;
        // 只清「两次实际同步 ≥5min」的兜底水位 ⇒ 下一轮**立即**可跑。
        //
        // ⚠ **不复用 `reset_runtime()`**:它会顺带清掉 `revoked_pending`
        // (那是「撤销后零网络」的运行时保证,哪怕撤销态没落盘)与
        // `auto_paused` —— 本命令**不是重新同意**,不该作废这些事实。
        self.runtime.lock().unwrap().last_upload_at = None;
        // kick worker(回填走的是「窗口」而不是游标 ⇒ 不等下一个桶)。
        self.kick();
        Ok(self.status())
    }

    /// 手动同步一轮(单飞)。
    ///
    /// 已有在途同步 ⇒ **合并**到那一轮(不叠加请求),直接返回当前状态。
    /// 失败不抛错:错误码在状态 DTO 的 `last_error` 里(用户看得到),
    /// 命令本身恒 resolve。
    pub async fn sync_now(&self) -> Result<UsageUploadStatus, UploadError> {
        let _guard = match self.inflight.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                self.mark_already_syncing();
                self.emit_status();
                return Ok(self.status());
            }
        };
        // 代际取**本轮开始前**的值:本轮期间到达的事件不在本轮窗口里
        // ⇒ 不能被本轮覆盖(留待下一轮)。
        let gen_before = self.usage_event_gen();
        let result = self.run_round().await;
        // 只有**真的传了**(未被 consent / 登录 / 账号闸跳过)才推进已覆盖
        // 代际 —— 否则事件路径会在 debounce 之后又跑一轮冗余的。
        // 跳过 / 失败 ⇒ 待办保留(闸门放开后自动补)。
        if matches!(&result, Ok(outcome) if outcome.skipped.is_none()) {
            self.mark_usage_gen_covered(gen_before);
        }
        // 手动同步也 kick worker:让它立刻重新判定(账号变化收敛 /
        // 退避到期),不必等 60s。已上传过 ⇒ 5min 间隔闸会挡住重复上传。
        self.kick();
        Ok(self.status())
    }

    /// 跑一轮同步(含**一次** fresh coverage 重算恢复;**手动**语义)。
    ///
    /// 手动路径把错误(含 `Locked`)照常记进状态(`last_error`)供用户看见;
    /// 自动路径见 [`UploadEngine::run_round_auto`]。
    pub async fn run_round(&self) -> Result<SyncOutcome, UploadError> {
        self.run_round_inner(true).await
    }

    /// 跑一轮同步(**自动**路径:后台 worker / 事件驱动)。
    ///
    /// 与手动路径的差别只有一处:**`Locked`**(另一个 kaya 进程占着跨进程
    /// 锁)是**常态竞争**,不是故障 ⇒ 本轮跳过 —— 不写 `last_error`、
    /// 不进退避阶梯(否则高频事件会把 1~16m 的阶梯一格格推高,污染真实
    /// 错误的退避)。待办代际保留;worker 另外 arm 一个**短重试** ⇒ 锁
    /// 释放后**不需要新事件**也会自己补一轮(不必等满 60s tick),重试
    /// 仍走全部闸门(不绕过)。
    async fn run_round_auto(&self) -> Result<SyncOutcome, UploadError> {
        self.run_round_inner(false).await
    }

    /// 一轮同步的共用实现(`manual` 只影响 `Locked` 的处理)。
    async fn run_round_inner(&self, manual: bool) -> Result<SyncOutcome, UploadError> {
        if self.runtime.lock().unwrap().revoked_pending {
            // 设备已撤销(撤销态还没落盘也一样)⇒ **零网络**:
            // 手动同步与自动路径都不许再打云端;结果仍按本轮跳过记录。
            let result = Ok(SyncOutcome::skipped("device_revoked"));
            self.record_result(&result, manual);
            self.emit_status();
            return result;
        }
        self.set_syncing(true);
        // RAII 兜底:本 future 在途中被 drop(任务被 abort)时也必须复位
        // `syncing`,否则状态会永久显示「同步中」。
        let _syncing_reset = SyncingReset {
            runtime: &self.runtime,
        };
        self.emit_status();
        let first = sync_once(&self.deps).await;
        let result = match first {
            Ok(outcome) => Ok(outcome),
            Err(UploadError::BucketSizeMismatch | UploadError::TooOld) => {
                // 只允许**一次**恢复:第二轮重新拉 coverage 并按新的
                // retention / 桶粒度重算窗口。再失败就停(自动重试暂停,
                // 等手动)—— 不 tight loop。
                sync_once(&self.deps).await
            }
            Err(err) => Err(err),
        };
        self.record_result(&result, manual);
        match &result {
            Ok(outcome) => {
                if outcome.skipped == Some(CURSOR_AHEAD_SKIP) {
                    // 游标领先 ⇒ **等待**云端时钟追上来,不是「同步成功」:
                    // 不刷新 `last_sync_at`、不清 `last_error`、不动退避
                    // 阶梯(等待不是故障)。但要更新 `last_upload_at` ——
                    // 否则 60s 兜底检查会变成每 60s 一次的 coverage 轮询;
                    // 并置位 `cursor_ahead_waiting` ⇒ **事件驱动路径也
                    // 受同一条 5min 间隔节流**(等待期每轮必然是「跳过」,
                    // 放任事件路径只会变成每事件一次 coverage)。
                    self.mark_skipped_throttled();
                } else if outcome.skipped.is_none() {
                    self.mark_success();
                }
            }
            // 跨进程常态竞争 ⇒ 自动路径本轮跳过:**不写** `last_error`、
            // **不进**退避阶梯(由 worker arm 一个短重试自然再试);
            // 手动路径把错误码照常记进 `last_error`(用户看得见「另一个
            // kaya 进程正在同步」),但**同样不进退避阶梯** ⇒ 用户可以
            // 立即再点一次「立即同步」,不必干等退避到期。
            Err(UploadError::Locked) if !manual => {}
            Err(err) => self.handle_error(*err).await,
        }
        self.set_syncing(false);
        self.emit_status();
        result
    }

    /// 旧版**共享**状态文件 → 本部署状态文件的一次性迁移
    /// (2026-10-30;见 [`migrate_legacy_state`] 的判据与语义)。
    ///
    /// **只服务「读」路径**(查状态):写路径的迁移由 [`mutate_state`] 在
    /// **同一把锁内**完成(`load_or_migrate_state`)—— 写路径若单独抢锁
    /// 做迁移,「迁移没抢到 ⇒ 另一条路径先把默认态文件建出来」的竞态会
    /// 让迁移永久失效。
    ///
    /// **幂等**：已有正常目标不覆盖；pending只按同源严格映射读回复验。
    /// 无receipt的已有目标绝不补证；退休另取三锁验证双部署证明。
    ///
    /// 迁移失败只记一条 warn;目标尚未建立且旧状态损坏时,状态查询
    /// 同时暴露固定错误码。写命令的迁移错误直接 fail-closed。
    async fn migrate_legacy_if_needed(&self) -> bool {
        let Some(account) = self.deps.session.account_id().await else {
            return false;
        };
        let deps = self.deps.clone();
        let account = account.clone();
        let result = tauri::async_runtime::spawn_blocking(move || {
            let result = with_migration_locks(&deps.legacy_state_path, &deps.lock_path, || {
                migrate_legacy_state(&deps.legacy_state_path, &deps.state_path, &account)
            });
            if result.is_ok() {
                let _ = try_retire_legacy_source(&deps.legacy_state_path);
            }
            result
        })
        .await;
        match result {
            Ok(Ok(migrated)) => migrated,
            Ok(Err(err)) => {
                self.log_migration_failure_once(err).await;
                false
            }
            Err(_) => false,
        }
    }

    /// 迁移失败的诊断日志(**每进程只记一次**)。
    ///
    /// 查状态是高频路径,跨进程锁被占是**常态竞争**(同机另一个 kaya
    /// 进程在同步)⇒ 每轮都记一条 warn 会把 app_log 刷爆。失败本身是
    /// 尽力而为的(旧状态暂时还在,下一轮再试)⇒ 记一次足够定位。
    async fn log_migration_failure_once(&self, err: UploadError) {
        if self
            .migration_logged
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        log_migration_failure(&self.deps, err).await;
    }

    /// 账号变化 / 撤销等**状态收敛**(零网络)。
    ///
    /// **上传关闭 / 从未同意时也要跑**:账号观察是「首次 consent 之前
    /// 的换账号」的防线 —— 只在 `enabled` 时收敛,旧账号的历史就会
    /// 在新账号首次同意时被 30 天回填拖上云(跨账号用量元数据泄露)。
    ///
    /// **覆盖边界(如实声明)**:这道防线只能挡住**被 worker 观察到**
    /// 的切换。≤v3.2.1 没有上传器、不写状态文件 —— 在那期间发生的
    /// A→B 换账号直升本版后,与「同账号直升且有历史」形状完全不可
    /// 区分 ⇒ 首次观察只建基线、不置抑制,v2 同意会把归属不明的
    /// 本机历史一并回填。这是有意接受的窗口(恢复守卫会把本特性的
    /// 目标人群 —— 有历史的同账号直升用户 —— 一并挡死),已在
    /// consent 预览 / `docs/api/usage-stats.md` / PRIVACY 中英披露,
    /// 取舍记录在
    /// `docs/superpowers/specs/2026-10-27-usage-upload-experience-design.md`。
    ///
    /// 换账号 ⇒ 走 [`disable_for_account_change`]:停旧身份
    /// 上传、同意作废(要重新 consent)、游标推到下一桶边界并隔离历史，
    /// device_id 作为安装标识保持不变。
    ///
    /// 首次观察(此前没有账号基线)⇒ 只建立本地基线;已有历史不再
    /// 直接推进游标,由后续 v2 明确授权与隔离状态决定是否回填。
    ///
    /// 返回 `true` = 状态确实变了。
    pub async fn converge(&self) -> Result<bool, UploadError> {
        // 未登录 ⇒ 没有账号可观察(等登录态回来再继续)。
        let Some(account) = self.deps.session.account_id().await else {
            return Ok(false);
        };
        // 旧版共享状态 → 本部署状态的一次性迁移**在 `mutate_state` 锁内
        // 完成**(见 `load_or_migrate_state`):必须在账号观察**之前**,
        // 且必须与状态变更**同一把锁** —— 否则「迁移抢不到锁 ⇒ 另一条
        // 路径先把默认态文件建出来」会让迁移永久失效(用户的同意 / 设备
        // 身份失联 ⇒ 开关要重开 + 控制台多一台设备)。
        let now = Utc::now();
        let deps = self.deps.clone();
        let account_for_state = account.clone();
        let changed = mutate_state(&deps, Some(account_for_state.clone()), move |current| {
            // 锁内重读后再判一次(可能已被别的路径改过)。
            if current.account_id.as_deref() == Some(account_for_state.as_str()) {
                return Ok(false);
            }
            let size = current.bucket_size.unwrap_or(UploadBucketSize::Hour);
            Ok(observe_account(current, &account_for_state, now, size))
        })
        .await?;
        if changed {
            // 换账号后运行时闸复位(等用户重新同意)。
            self.reset_runtime();
            self.emit_status();
        }
        Ok(changed)
    }

    /// 自动路径的闸门:现在该不该跑一轮?
    fn should_run(&self, now: DateTime<Utc>) -> bool {
        self.should_run_inner(now, false)
    }

    /// 事件驱动路径的闸门:与 [`UploadEngine::should_run`] 同口径,但
    /// **不受**「两轮 ≥5min」限制(近实时要求)。
    ///
    /// 其余闸门(撤销 / 自动暂停 / 退避 / 等登录代际 / consent)完全一致
    /// —— 用量事件不得绕过任何一条。
    fn should_run_event(&self, now: DateTime<Utc>) -> bool {
        self.should_run_inner(now, true)
    }

    /// 闸门实现。
    ///
    /// `event_driven = true` 时**只**跳过「两轮 ≥5min」这一条
    /// (用量事件要求近实时);其余判定逐字一致。
    ///
    /// ⚠ **唯一例外**:**游标领先等待期**(`cursor_ahead_waiting`)里,
    /// 事件路径**同样**受「两轮 ≥5min」限制 —— 等待期每一轮都必然是
    /// 「跳过」(窗口为空),放任事件路径只会把等待变成每事件一次
    /// coverage 的高频轮询。
    fn should_run_inner(&self, now: DateTime<Utc>, event_driven: bool) -> bool {
        let mut rt = self.runtime.lock().unwrap();
        if rt.revoked_pending {
            // 设备已撤销(撤销态还没落盘)⇒ 零网络。
            return false;
        }
        if rt.auto_paused {
            // 永久类错误 / 重算仍失败 ⇒ 停自动重试(手动可试)。
            return false;
        }
        if let Some(until) = rt.backoff_until {
            if now < until {
                return false;
            }
        }
        if !event_driven || rt.cursor_ahead_waiting {
            if let Some(last) = rt.last_upload_at {
                if (now - last).num_seconds() < UPLOAD_INTERVAL_SECS {
                    return false;
                }
            }
        }
        if let Some(epoch) = rt.await_login_epoch {
            // 401 之后等下一次登录态变化(登录 / 登出都会 bump 代际)。
            if self.deps.session.login_epoch() == epoch {
                return false;
            }
            rt.await_login_epoch = None;
        }
        // 硬闸:未开启 / 未同意 / 已撤销 ⇒ 零网络(连锁都不碰)。
        match load_state(&self.deps.state_path) {
            Ok(state) => consent_is_current(&state),
            Err(_) => false,
        }
    }

    /// 后台 worker 主循环。
    ///
    /// 三条唤醒来源:
    /// - **60s 周期**(绝对截止时刻,不受事件唤醒影响 ⇒ 不会被饿死):
    ///   兜底同步(开关 / 账号 / 退避到期 / 网络恢复);真正上传仍是
    ///   5min 一轮(见 [`UPLOAD_INTERVAL_SECS`]);
    /// - **立即 kick**(同意 / 账号变化 / 手动同步):**不等** debounce,
    ///   沿用原有闸门语义;
    /// - **用量事件**(落盘成功后触发):走 ~5s **trailing debounce** 合并
    ///   连续事件(不是每事件一轮 HTTP;持续产出由兜底上限收口,轮次之间
    ///   仍有间隔);**不受** 5min 最小间隔限制(近实时),但退避 / 自动
    ///   暂停 / 等登录代际 / consent 闸门一条都不绕。
    ///
    /// worker 是独立 task:不阻塞 boot / chat / gateway / CLI。
    pub async fn run_worker(self: Arc<Self>) {
        // trailing debounce 的截止时刻。
        let mut debounce_until: Option<tokio::time::Instant> = None;
        // 已经 arm 过的代际(新代际 ⇒ 重新 arm ⇒ trailing 续期)。
        let mut armed_gen: u64 = 0;
        // 已经 arm 过的「已覆盖代际」—— 覆盖推进 ⇒ 新一批待办 ⇒ 兜底
        // 上限重新锚定。
        let mut armed_covered: u64 = 0;
        // 当前这一批待办的锚点(第一条**未被覆盖**的事件被观察到的时刻)
        // —— 兜底上限的起点。成功推进 covered ⇒ 本批已消费 ⇒ 清空(下一
        // 批重新锚定);不清 ⇒ cap 一直停在过去 ⇒ 持续事件下退化成背靠背
        // 上传(轮次之间没有间隔)。
        let mut batch_anchor: Option<tokio::time::Instant> = None;
        // 「在途占用 ⇒ 跳过本轮」之后的短重试时刻(不等满 60s tick)。
        let mut retry_at: Option<tokio::time::Instant> = None;
        // 周期检查的**绝对**截止时刻(事件唤醒不重置它 ⇒ 不会被饿死)。
        let mut tick_at = tokio::time::Instant::now()
            + std::time::Duration::from_secs(WORKER_CHECK_INTERVAL_SECS);
        // 本轮是被什么唤醒的(决定闸门与是否收敛账号)。
        let mut wake = WorkerWake::Tick;
        loop {
            // ① 账号收敛(零网络)。只在周期检查 / 立即 kick 时做 ——
            //    用量事件唤醒不做(登录态变化另有 auth 事件 kick;事件
            //    路径不该为每个事件都抢一次跨进程锁)。
            if matches!(wake, WorkerWake::Tick | WorkerWake::Immediate) {
                if let Err(err) = self.converge().await {
                    // 锁被占(另一个 kaya 进程在同步)是常态竞争,不是错误 ——
                    // 不写进状态提示(否则用户会看到「上次错误: locked」)。
                    if err != UploadError::Locked {
                        self.note_error(err);
                    }
                }
            }

            // ② 用量事件代际 + trailing debounce。
            let gen = self.usage_event_gen();
            let covered = self.usage_gen_covered();
            let pending = gen > covered;
            let mut rearm = false;
            if covered != armed_covered {
                // 覆盖推进了(本轮成功 / 手动同步成功)⇒ **新一批**待办 ⇒
                // 兜底上限重新锚定(否则 cap 停在过去 ⇒ 持续事件下退化成
                // 背靠背上传,轮次之间没有间隔)。
                armed_covered = covered;
                batch_anchor = None;
                rearm = true;
            }
            if gen != armed_gen {
                // 新一代事件 ⇒ trailing 续期(重新 arm)。
                armed_gen = gen;
                rearm = true;
            }
            if pending && rearm {
                if batch_anchor.is_none() {
                    // 本批第一条待办被观察到的时刻(兜底上限的起点)。
                    batch_anchor = Some(tokio::time::Instant::now());
                }
                // trailing:一串连续事件合并成一轮 —— 每来一条就把窗口
                // **续期**一次(通常在**最后一条之后**再等一个窗口);
                // 持续不断的产出由下面的兜底上限提前收口。
                let event_deadline = tokio::time::Instant::now() + self.usage_debounce();
                // **兜底上限**:trailing 在持续事件下会一直续期,没有上限
                // 就把上传**饿死**(5 分钟兜底同步的保证没了)。上限取兜底
                // 那一档 ⇒ 持续事件下最迟也在这一档内传一轮;零散事件仍
                // 是「事件后 5s 就传」。
                let cap_deadline = batch_anchor.unwrap() + self.usage_max_wait();
                debounce_until = Some(event_deadline.min(cap_deadline));
            }

            // ③ 本轮该不该跑。
            let now = Utc::now();
            let debounce_ready = debounce_until
                .map(|d| tokio::time::Instant::now() >= d)
                .unwrap_or(false);
            let due = match wake {
                // 「立即 kick」:不等 debounce(同意 / 账号变化 / 手动同步);
                // 闸门与兜底路径逐字一致(含 5min 最小间隔)。
                //
                // ⚠ 5min 最小间隔**只**约束兜底路径:若同时有待办事件,
                // 事件路径也要被评估 —— 否则 5min 闸会把事件路径一起吞掉
                // (事件仍待办,却要等满 60s tick 才补)。
                WorkerWake::Immediate => {
                    self.should_run(now)
                        || (pending && debounce_ready && self.should_run_event(now))
                }
                // 有待处理的事件 ⇒ 走事件路径:等 debounce 到期再传,
                // 且**不受** 5min 最小间隔限制(其余闸门一条不绕)。
                // 没有待处理的事件 ⇒ 走兜底路径(5min 间隔照旧)。
                _ if pending => debounce_ready && self.should_run_event(now),
                _ => self.should_run(now),
            };

            if due {
                let gen_before = gen;
                match self.inflight.try_lock() {
                    Ok(_guard) => {
                        let result = self.run_round_auto().await;
                        match &result {
                            // 只有**真的传了**(未被 consent / 登录 / 账号闸
                            // 跳过)才推进「已覆盖代际」—— 跳过 / 失败都保留
                            // 待办:闸门放开 / 退避到期后自动补一轮(通知不丢)。
                            Ok(outcome) if outcome.skipped.is_none() => {
                                self.mark_usage_gen_covered(gen_before);
                                // 本批待办已消费 ⇒ 锚点清空(下一批重新锚定
                                // 兜底上限,cap 不会停在过去)。
                                batch_anchor = None;
                                // 本轮跑通了 ⇒ 不再需要短重试。
                                retry_at = None;
                            }
                            // 跨进程锁被占(常态竞争)⇒ 本轮跳过(不写错误、
                            // 不进退避):arm 一个短重试 ⇒ 锁释放后**不需要
                            // 新事件**也会自己补一轮(不必等满 60s tick)。
                            // 重试仍走全部闸门(不绕过任何一条)。
                            Err(UploadError::Locked) => {
                                retry_at =
                                    Some(tokio::time::Instant::now() + self.usage_retry_delay());
                            }
                            // 其它跳过 / 失败:待办保留,按既有退避语义重试。
                            _ => {}
                        }
                    }
                    Err(_) => {
                        // 已有在途同步 ⇒ 这一轮跳过(不叠加请求);
                        // 待办代际不动 ⇒ 下一轮自动补(通知不丢)。
                        // **短延迟后重试**(不等满 60s tick):在途那轮结束
                        // 时会 kick,事件 debounce 也会到期;这里再兜一个
                        // 短重试,保证「跳过」不会把补轮拖到 60s 之后。
                        retry_at = Some(tokio::time::Instant::now() + self.usage_retry_delay());
                    }
                }
            }

            // ④ 等待下一次唤醒。
            let now_i = tokio::time::Instant::now();
            let debounce_wait = debounce_until.filter(|d| *d > now_i).map(|d| d - now_i);
            let retry_wait = retry_at.filter(|d| *d > now_i).map(|d| d - now_i);
            wake = tokio::select! {
                _ = tokio::time::sleep_until(tick_at) => {
                    tick_at = tokio::time::Instant::now()
                        + std::time::Duration::from_secs(WORKER_CHECK_INTERVAL_SECS);
                    WorkerWake::Tick
                }
                // debounce 到期(只在有待处理事件时存在)。
                _ = sleep_opt(debounce_wait) => WorkerWake::Usage,
                // 「在途占用 ⇒ 跳过」之后的短重试。
                _ = sleep_opt(retry_wait) => {
                    retry_at = None;
                    WorkerWake::Usage
                }
                // 立即 kick(同意 / 账号变化 / 手动同步)—— 不等 debounce。
                _ = self.kick.notified() => WorkerWake::Immediate,
                // 用量事件已落盘 —— 下一轮按代际重判(在那里重新 arm
                // debounce),这里不直接决定要不要传。
                _ = self.usage_notify.notified() => WorkerWake::Usage,
            };
        }
    }

    /// 记录最近一轮结果(固定短码 + 计数 / 有效等待下界,零内容)。
    fn record_result(&self, result: &Result<SyncOutcome, UploadError>, manual: bool) {
        let waiting_until = match result {
            Ok(outcome) if outcome.skipped == Some(CURSOR_AHEAD_SKIP) => outcome.waiting_until,
            _ => None,
        };
        let (kind, buckets, reason) = match result {
            Ok(outcome) if outcome.skipped == Some(CURSOR_AHEAD_SKIP) => {
                ("waiting_next_bucket", None, None)
            }
            // 跳过原因透传给前端:`cancelled` 之前可能已发出部分批次,
            // 其余原因(not_consented / not_logged_in / account_mismatch /
            // device_revoked / locked)都是**零发送**,文案必须区分
            // (2026-10-27 PR #140 review:笼统的「已发送的批次仍会保留
            // 在云端」对零发送场景是不实陈述)。
            Ok(outcome) if outcome.skipped.is_some() => {
                ("skipped", None, outcome.skipped.map(str::to_string))
            }
            Ok(outcome) if outcome.batches_sent == 0 => ("no_new_data", None, None),
            Ok(outcome) => ("synced", Some(outcome.updated), None),
            Err(UploadError::Locked) => (
                "skipped",
                None,
                Some(if manual { "locked_manual" } else { "locked" }.to_string()),
            ),
            Err(_) => ("error", None, None),
        };
        let mut rt = self.runtime.lock().unwrap();
        if !manual && rt.last_result_is_manual && kind == "no_new_data" {
            return;
        }
        rt.last_result = Some(kind.to_string());
        rt.last_result_buckets = buckets;
        rt.last_result_reason = reason;
        rt.waiting_until = waiting_until;
        rt.last_result_is_manual = manual;
    }

    fn mark_already_syncing(&self) {
        let mut rt = self.runtime.lock().unwrap();
        rt.last_result = Some("already_syncing".to_string());
        rt.last_result_buckets = None;
        rt.last_result_reason = None;
        rt.waiting_until = None;
        rt.last_result_is_manual = true;
    }

    /// 记一次失败(固定码)。
    fn note_error(&self, err: UploadError) {
        let mut rt = self.runtime.lock().unwrap();
        rt.last_error = Some(err.code().to_string());
    }

    /// 成功一轮 ⇒ 复位运行时闸。
    fn mark_success(&self) {
        let now = Utc::now();
        let mut rt = self.runtime.lock().unwrap();
        rt.last_sync_at = Some(now);
        rt.last_upload_at = Some(now);
        rt.last_error = None;
        rt.auto_paused = false;
        rt.backoff_step = 0;
        rt.backoff_until = None;
        rt.await_login_epoch = None;
        // 真的跑完一轮 ⇒ 不再是「等云端时钟」⇒ 事件路径恢复近实时。
        rt.cursor_ahead_waiting = false;
    }

    /// 「跳过」一轮(游标领先 ⇒ 等待云端时钟)⇒ 更新 `last_upload_at`
    /// 并置位 `cursor_ahead_waiting`。
    ///
    /// **不**动 `last_sync_at`(等待不是同步成功)、**不**清 `last_error`
    /// (跳过不是错误已恢复)、**不**动退避阶梯(等待不是故障)。
    ///
    /// 更新 `last_upload_at` 是为了**节流**:兜底路径(60s 周期)靠它
    /// 判「两轮 ≥5min」;不更新的话,等云端时钟追上来的那段
    /// 时间里每 60s 都会拉一次 coverage(纯轮询)。
    ///
    /// 置位 `cursor_ahead_waiting` 是为了**同样节流事件路径** ——
    /// 等待期里事件路径若不受限,每来一个用量事件就会再拉一次
    /// coverage(见 [`RuntimeState::cursor_ahead_waiting`]）。
    fn mark_skipped_throttled(&self) {
        let mut rt = self.runtime.lock().unwrap();
        rt.last_upload_at = Some(Utc::now());
        rt.cursor_ahead_waiting = true;
    }

    /// 复位运行时闸(同意 / 换账号之后)。
    ///
    /// **清 `last_upload_at`**:同意 / 换账号是一次**新的上传身份**(可能
    /// 换了设备 id、游标也重定基)⇒ 「两轮 ≥5min」这条闸不该把
    /// 它挡住(否则用户点完同意还要干等 5 分钟)。
    ///
    /// **清 `cursor_ahead_waiting`**:新的上传身份要重新判定(第一轮
    /// 若仍是游标领先,会重新置位)。
    ///
    /// 运行时 `last_sync_at` 也复位,避免跨账号 / 新设备带出旧身份时间;
    /// 同账号重开由 `status()` 从持久状态读回,不受影响。
    fn reset_runtime(&self) {
        let mut rt = self.runtime.lock().unwrap();
        rt.last_error = None;
        rt.auto_paused = false;
        rt.backoff_step = 0;
        rt.backoff_until = None;
        rt.await_login_epoch = None;
        rt.last_upload_at = None;
        rt.last_sync_at = None;
        rt.last_result = None;
        rt.last_result_buckets = None;
        rt.last_result_reason = None;
        rt.waiting_until = None;
        rt.last_result_is_manual = false;
        rt.cursor_ahead_waiting = false;
        // 重新同意 ⇒ 撤销事实作废(状态已按「撤销后重新同意」换新设备 id)。
        rt.revoked_pending = false;
    }

    fn set_syncing(&self, syncing: bool) {
        let mut rt = self.runtime.lock().unwrap();
        rt.syncing = syncing;
    }

    /// 按错误分类决定后续行为。
    ///
    /// - `Network` / 5xx / 锁占用 / 写盘失败 / 本地用量文件读不动 /
    ///   本机模型库读不动 ⇒ 退避阶梯 1m→16m(恢复后自动重试);
    /// - 429 ⇒ 优先用 `Retry-After`;
    /// - 401 ⇒ 等下一次登录态变化(不 tight loop);
    /// - 设备撤销 ⇒ **立即持久化** `disable_for_revoke`(之后零网络);
    /// - 桶粒度不符 / too_old ⇒ 一次性重算已用过 ⇒ 停自动重试;
    /// - 其它永久错误 ⇒ 停自动重试(手动可试)。
    async fn handle_error(&self, err: UploadError) {
        if err == UploadError::Cancelled {
            return;
        }
        {
            let mut rt = self.runtime.lock().unwrap();
            rt.last_error = Some(err.code().to_string());
            // 调度闸按**最新错误的类别**重建(不是只增设):可重试错误解除
            // `auto_paused`,非 401 错误解除 `await_login_epoch` —— 否则一次
            // 永久错误 / 401 留下的闸会把后续可恢复的错误(如网络抖动)永久
            // 挡在自动同步之外(2026-10-26 发版 review 修复)。
            match err {
                UploadError::Unauthorized => {
                    // 等下一次登录态变化(见 `should_run`):清掉退避阶梯与
                    // 自动暂停,登录代际变化后应立即能重试。
                    rt.auto_paused = false;
                    rt.backoff_step = 0;
                    rt.backoff_until = None;
                    rt.await_login_epoch = Some(self.deps.session.login_epoch());
                }
                UploadError::BucketSizeMismatch | UploadError::TooOld => {
                    // 一次性 coverage 重算已经用掉 ⇒ 停自动重试。
                    rt.await_login_epoch = None;
                    rt.auto_paused = true;
                }
                UploadError::DeviceRevoked
                | UploadError::Permanent(_)
                | UploadError::StateInvalid => {
                    rt.await_login_epoch = None;
                    rt.auto_paused = true;
                }
                UploadError::RetryAfter { .. } => {
                    // 429:优先用服务端给的等待时间(覆盖退避阶梯);可重试
                    // ⇒ 解除自动暂停与等登录闸。
                    rt.auto_paused = false;
                    rt.await_login_epoch = None;
                    // 钳制 + checked:天文数字不得让持锁期间 panic(毒化
                    // 互斥锁 ⇒ Drop 兜底二次 panic ⇒ 进程 abort)。
                    let seconds = clamp_retry_after(err.retry_after_seconds().unwrap_or(0));
                    rt.backoff_until = Utc::now()
                        .checked_add_signed(Duration::seconds(seconds as i64))
                        .or_else(|| {
                            Utc::now()
                                .checked_add_signed(Duration::seconds(MAX_RETRY_AFTER_SECS as i64))
                        });
                    rt.backoff_step = 0;
                }
                UploadError::Cancelled => {
                    // `sync_once` 已把取消归一为正常跳过,不会进入错误调度。
                }
                UploadError::Locked => {
                    // 跨进程常态竞争(另一个 kaya 进程正在同步)⇒ **不是**
                    // 服务故障:不进退避阶梯(否则常态竞争会把 1~16m 的
                    // 阶梯一格格推高,污染真实错误的退避),也不动其它调度闸
                    // (竞争结果不携带任何「该不该继续自动同步」的信息)。
                    // 自动路径连 `last_error` 都不写(见 `run_round_auto`);
                    // 手动路径写错误码但同样不 arm 退避 ⇒ 可以立即重试。
                }
                UploadError::Network
                | UploadError::StateIo
                | UploadError::UsageIo
                | UploadError::ModelLibraryUnreadable => {
                    // 网络 / 传输层 / 本地 I/O 故障(含模型库读不动)
                    // ⇒ 退避阶梯(1m→16m):恢复后自动重试,不停自动
                    // 同步;可重试 ⇒ 解除自动暂停与等登录闸。
                    rt.auto_paused = false;
                    rt.await_login_epoch = None;
                    let idx = rt.backoff_step.min(BACKOFF_LADDER_SECS.len() - 1);
                    rt.backoff_step = (idx + 1).min(BACKOFF_LADDER_SECS.len() - 1);
                    rt.backoff_until =
                        Some(Utc::now() + Duration::seconds(BACKOFF_LADDER_SECS[idx] as i64));
                }
            }
        }
        if err == UploadError::DeviceRevoked {
            // 设备被撤销 ⇒ **立即**记住(运行时)并持久化:
            // 运行时标记保证「撤销后零网络」,哪怕持久化失败(下一轮与
            // 手动同步都不许再打云端);持久化只做**有限重试**(锁被占是
            // 跨进程竞争,可重试),失败**不假装成功** —— 记固定码 + 停
            // 自动重试,状态视图显示 revoked / consent_required。
            {
                let mut rt = self.runtime.lock().unwrap();
                rt.revoked_pending = true;
                rt.auto_paused = true;
            }
            let deps = self.deps.clone();
            match persist_revoked(&deps).await {
                Ok(()) => {}
                Err(persist_err) => {
                    log_state_persist_failure(&deps, persist_err).await;
                }
            }
        }
    }
}

/// 落盘「关闭上传」态(**带界重试**:只重试 `Locked`)。
///
/// 为什么只有关闭路径要重试:跨进程锁 `upload-<部署>.lock` 是**协作锁** ——
/// 同机另一个 kaya 进程正在同步时,命令改状态会撞 `Locked`。撞上了就
/// 直接失败 ⇒ **关闭态没落盘** ⇒ 状态仍是「已开启」(用户以为关了,
/// 实际还在传)。`Locked` 是**竞争性失败** ⇒ 重试有意义(锁很快会
/// 释放);写盘失败(`StateIo` / `StateInvalid`)重试无意义 ⇒ 直接返回。
///
/// 有界:3 次尝试、间隔 100ms(与 [`persist_revoked`] 同款)—— 不做无限
/// 等待(界面不能卡住),也不引入持久化的取消文件。
///
/// ⚠ 调用方(`set_enabled(false)`)在整个重试期间保持**进程内取消闸**
/// 置位 ⇒ 本进程不会在重试窗口里起另一轮上传;取消闸在最终结果之后
/// 复位(成功 / 失败都复位,见 [`persist_revoked`] 的同款约定)。
async fn persist_disabled(deps: &SyncDeps, now: DateTime<Utc>) -> Result<(), UploadError> {
    const ATTEMPTS: usize = 3;
    let mut last = UploadError::StateIo;
    for attempt in 0..ATTEMPTS {
        let usage_dir = deps.usage_dir.clone();
        let result = mutate_state(deps, None, move |state| {
            if state.enabled {
                // 快照必须与关闭落盘同属跨进程锁临界区；否则另一进程可在
                // 两者之间上传事件，而重开时又把该事件误排除并缩小累计桶。
                let offsets = snapshot_event_offsets_blocking(&usage_dir).ok();
                // 桶粒度取状态里已知的服务端粒度(未知时退回 hour);
                // 这里不做任何网络调用(关开关不该出网)。
                let size = state.bucket_size.unwrap_or(UploadBucketSize::Hour);
                disable_toggle_with_offsets(state, now, size, offsets);
            }
            Ok(())
        })
        .await;
        match result {
            Ok(_) => return Ok(()),
            Err(err) => {
                last = err;
                if err != UploadError::Locked {
                    // 不是竞争性失败 ⇒ 不重试。
                    return Err(err);
                }
                if attempt + 1 < ATTEMPTS {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
    }
    Err(last)
}

/// 持久化撤销态(锁内重读 → `disable_for_revoke` → 写回)。
///
/// 有限重试:锁被占(`Locked`)是跨进程竞争,重试有意义;写盘失败
/// (`StateIo` / `StateInvalid`)重试无意义,直接返回。
///
/// 返回 `Err` ⇒ **没有**持久化成功(调用方不得假装成功)。
async fn persist_revoked(deps: &SyncDeps) -> Result<(), UploadError> {
    const ATTEMPTS: usize = 3;
    let mut last = UploadError::StateIo;
    for attempt in 0..ATTEMPTS {
        let result = mutate_state(deps, None, |state| {
            disable_for_revoke(state);
            Ok(())
        })
        .await;
        match result {
            Ok(_) => return Ok(()),
            Err(err) => {
                last = err;
                if err != UploadError::Locked {
                    // 不是竞争性失败 ⇒ 不重试。
                    return Err(err);
                }
                if attempt + 1 < ATTEMPTS {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
    }
    Err(last)
}

/// 状态写盘失败的诊断日志(**零内容**:只有固定码)。
async fn log_state_persist_failure(deps: &SyncDeps, err: UploadError) {
    let Some(dir) = &deps.log_dir else {
        return;
    };
    let payload = json!({"error": err.code(), "stage": "revoke_persist"});
    let _ = kaya_core::app_log::io::append_line_in(dir, "usage-upload", "warn", payload).await;
}

/// 旧版共享状态 → 本部署状态**迁移失败**的诊断日志(**零内容**:固定码)。
///
/// 失败是**尽力而为**的:迁移没跑成只是旧状态暂时还在(下一轮再试),
/// 绝不影响「查状态 / 开关 / 账号收敛」本身。
async fn log_migration_failure(deps: &SyncDeps, err: UploadError) {
    let Some(dir) = &deps.log_dir else {
        return;
    };
    let payload = json!({"error": err.code(), "stage": "legacy_state_migration"});
    let _ = kaya_core::app_log::io::append_line_in(dir, "usage-upload", "warn", payload).await;
}

/// Tauri 托管状态(命令与 worker 共用同一个引擎)。
pub struct UsageUploadState {
    engine: Arc<UploadEngine>,
}

impl UsageUploadState {
    /// 构造(测试 / 自定义装配用)。
    pub fn new(engine: Arc<UploadEngine>) -> Self {
        Self { engine }
    }

    /// 生产构造:真实登录态 + 模型库 + 数据目录 + Tauri 事件。
    pub fn production<R: tauri::Runtime>(
        app: tauri::AppHandle<R>,
        region: crate::auth_region::Region,
        staging: bool,
    ) -> Result<Self, UploadError> {
        Ok(Self::new(Arc::new(UploadEngine::production(
            app, region, staging,
        )?)))
    }

    /// 引擎(命令与 worker 共用)。
    pub fn engine(&self) -> &Arc<UploadEngine> {
        &self.engine
    }
}

/// 注册进程级「用量事件已成功落盘」监听器(桌面 setup 调用一次)。
///
/// 返回监听器 id(可注销;生产不注销 —— 监听器与进程同寿)。
///
/// - 监听器只持 `Weak<UploadEngine>` ⇒ **不拖住引擎**(无引用环);
/// - 回调只做「递增代际 + 唤醒 worker」—— **非阻塞**,绝不触碰 IO /
///   网络 / 锁(它跑在 blocking 写线程里)。
///
/// CLI 从不注册 ⇒ 零影响(CLI 没有云端上传器)。
pub fn register_usage_event_hook(engine: &Arc<UploadEngine>) -> u64 {
    let weak = Arc::downgrade(engine);
    // 回调带事件身份(`&UsageEvent`)但**生产实现忽略它** —— 身份只给测试
    // 做精确过滤用(避免兄弟测试的并行落盘把计数抬高)。事件内容**不**
    // 出本进程(不进前端 / 不进日志 / 不进云端上传内容)。
    kaya_core::usage_stats::add_persisted_event_listener(Arc::new(
        move |_ev: &kaya_core::usage_stats::UsageEvent| {
            if let Some(engine) = weak.upgrade() {
                engine.notify_usage_event();
            }
        },
    ))
}

/// 启动后台 worker(不阻塞 boot)。
///
/// worker 是独立 task:不阻塞 boot / chat / gateway / CLI。启停失败
/// 只影响「自动上传」,不影响 app 其它功能。
pub fn spawn_usage_upload_worker<R: tauri::Runtime>(app: tauri::AppHandle<R>) {
    tauri::async_runtime::spawn(async move {
        use tauri::Manager;
        let engine = {
            let state = app.state::<UsageUploadState>();
            state.engine().clone()
        };
        // 注册「用量事件已落盘」监听器(聊天 / 网关两条记账路径共用):
        // 落盘成功后近实时唤醒上传 worker(5s trailing debounce 合并)。
        register_usage_event_hook(&engine);
        // 登录态变化(登录完成 / 登出 / 换账号)⇒ 立即 kick:
        // 「账号变化」不再要等 60s 扫描才发现。
        spawn_auth_event_watch(&app, engine.clone());
        engine.run_worker().await;
    });
}

/// 订阅登录态事件 → kick worker(立即收敛账号变化)。
///
/// 复用**已有的** Tauri 事件(`auth:logged-in` / `auth:logged-out`):
/// 与 `remote_tauri::spawn_remote_auth_watch` 同一套机制(`app.emit`
/// 同时送达 Rust 与 JS listener),不新增架构、不改 `auth_tauri`。
///
/// - `auth:logged-in`:登录完成 / 换账号(快照已更新)⇒ worker 立刻
///   重新判定账号,必要时走「换账号」转换(停旧身份上传 + 作废旧
///   consent + **游标推进到下一桶边界** —— 这是**账号切换当下**的水位);
///   新-only 重新授权优先使用授权 coverage 的云端边界，离线则由首个同步 coverage 重定基，device_id 不变;
/// - `auth:logged-out`:登出 ⇒ worker 立刻判定「未登录 ⇒ 零上传」。
fn spawn_auth_event_watch<R: tauri::Runtime>(app: &tauri::AppHandle<R>, engine: Arc<UploadEngine>) {
    use tauri::Listener;
    for event in ["auth:logged-in", "auth:logged-out"] {
        let engine = engine.clone();
        app.listen(event, move |_| {
            engine.kick();
        });
    }
}

/// 查上传状态(零网络)。
#[tauri::command]
pub async fn usage_upload_get_status(app: tauri::AppHandle) -> Result<UsageUploadStatus, String> {
    let engine = {
        use tauri::Manager;
        let state = app.state::<UsageUploadState>();
        state.engine().clone()
    };
    // 旧版共享状态 → 本部署状态的一次性迁移(查状态是**最早**被调用的
    // 路径 ⇒ 界面第一次读到的就是迁移后的状态,不会先闪一下「已关闭」)。
    // 迁移失败由状态读路径检查旧文件并报告固定错误码。
    let _ = engine.migrate_legacy_if_needed().await;
    Ok(engine.status())
}

/// 开关云端用量上传。
///
/// 顶层参数走 camelCase(Tauri 2 默认映射):JS 传
/// `{ enabled, consentVersion }`。
#[tauri::command]
pub async fn usage_upload_set_enabled(
    app: tauri::AppHandle,
    enabled: bool,
    consent_version: Option<String>,
    expected_scope: Option<String>,
) -> Result<UsageUploadStatus, String> {
    let engine = {
        use tauri::Manager;
        let state = app.state::<UsageUploadState>();
        state.engine().clone()
    };
    engine
        .set_enabled_scoped(
            enabled,
            consent_version.as_deref(),
            expected_scope.as_deref(),
        )
        .await
        .map_err(|err| err.code().to_string())
}

/// 手动同步一轮(单飞;失败码在返回状态的 `last_error` 里)。
#[tauri::command]
pub async fn usage_upload_sync_now(app: tauri::AppHandle) -> Result<UsageUploadStatus, String> {
    let engine = {
        use tauri::Manager;
        let state = app.state::<UsageUploadState>();
        state.engine().clone()
    };
    engine
        .sync_now()
        .await
        .map_err(|err| err.code().to_string())
}

/// 用户**显式要求**回填最近 30 天本机历史(解除「换账号」身份隔离的
/// 回填抑制)。
///
/// 这是**唯一**能解除该隔离的用户动作入口 —— 界面必须先明示后果
/// (「这会上传本机记录的历史用量」),用户点了才走到这里。
#[tauri::command]
pub async fn usage_upload_backfill_history(
    app: tauri::AppHandle,
    expected_scope: String,
) -> Result<UsageUploadStatus, String> {
    let engine = {
        use tauri::Manager;
        let state = app.state::<UsageUploadState>();
        state.engine().clone()
    };
    engine
        .backfill_history(&expected_scope)
        .await
        .map_err(|err| err.code().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use wiremock::matchers::{method, path as url_path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn dt(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    // 测试调用方与真实UI同样在操作开始时捕获scope，不在等待后自动刷新。
    impl UploadEngine {
        async fn set_enabled(
            &self,
            enabled: bool,
            version: Option<&str>,
        ) -> Result<UsageUploadStatus, UploadError> {
            let scope = self.status().consent_scope;
            self.set_enabled_scoped(enabled, version, scope.as_deref())
                .await
        }
    }

    fn enabled_state(account_id: &str) -> PersistedUploadState {
        PersistedUploadState {
            version: STATE_VERSION,
            migration_receipt: None,
            evidence_epoch: uuid::Uuid::new_v4().to_string(),
            revocation_floor: None,
            revocation_pending: false,
            device_boundary_pending: false,
            device_id: "d_aaaa1111".into(),
            enabled: true,
            account_id: Some(account_id.into()),
            consent_version: Some(USAGE_UPLOAD_CONSENT_VERSION.into()),
            cursor: Some(dt("2026-10-25T08:00:00Z")),
            backfill_done: true,
            bucket_size: Some(UploadBucketSize::Hour),
            // 基线刻意留空:与「字段引入前的旧盘」同形,既有用例都走
            // `bucket_size` 兼容回退;锚语义由专门用例显式设定 / 断言。
            last_success_bucket_size: None,
            revoked: false,
            provider_keys: BTreeMap::new(),
            backfill_suppressed: false,
            backfill_suppression_reason: None,
            events_not_before: None,
            event_exclusions: BTreeMap::new(),
            revocation_event_exclusions: BTreeMap::new(),
            revocation_event_exclusions_captured: false,
            event_exclusions_captured: false,
            event_clock_corrections: BTreeMap::new(),
            event_bucket_exclusions: BTreeMap::new(),
            event_scan_watermarks: None,
            disabled_event_offsets: None,
            last_sync_at: None,
        }
    }

    fn coverage_fixture(size: UploadBucketSize, retention_days: u32, server_now: &str) -> Coverage {
        Coverage {
            bucket_size: size,
            retention_days,
            server_time: dt(server_now),
        }
    }

    fn correction(
        start: u64,
        end: u64,
        bucket_start: DateTime<Utc>,
    ) -> kaya_core::usage_stats::EventClockCorrection {
        kaya_core::usage_stats::EventClockCorrection {
            start,
            end,
            file_id: "file-a".to_string(),
            bucket_start,
        }
    }

    /// 缺失清理的桶跨度必须**统一取清理前状态的部署粒度**(不逐条追溯记录各自
    /// 粒度):历史 Day 归正桶 + 当轮 Hour 开放桶 ⇒ Day 桶要覆盖**完整一天**
    /// (只按当前 Hour 取会给 1 小时,该桶剩余部分仍可被重建文件的更小累计值
    /// 覆盖)。
    #[test]
    fn missing_file_guards_keep_historical_day_bucket_full_span() {
        let day_bucket = dt("2026-10-21T00:00:00Z");
        let guards = missing_file_bucket_guards(
            &[correction(0, 100, day_bucket)],
            Some(UploadBucketSize::Day),
            UploadBucketSize::Hour,
            Some(dt("2026-10-21T09:00:00Z")),
        );
        assert_eq!(guards.len(), 2, "{guards:?}");
        assert_eq!(guards[0].bucket_start, day_bucket);
        assert_eq!(
            guards[0].bucket_end,
            dt("2026-10-22T00:00:00Z"),
            "历史 Day 归正桶必须覆盖完整一天"
        );
        assert_eq!(guards[1].bucket_start, dt("2026-10-21T09:00:00Z"));
        assert_eq!(
            guards[1].bucket_end,
            dt("2026-10-21T10:00:00Z"),
            "当轮开放桶按当前粒度取跨度"
        );
    }

    /// 反向:历史 Hour 归正桶 + 当轮 Day 开放桶 ⇒ 两个桶之间**不留未覆盖
    /// 间隙**(Day 跨度盖住同一午夜起点的历史 Hour 桶;不同起点的 Hour 桶
    /// 自己保留 1 小时跨度)。
    #[test]
    fn missing_file_guards_leaves_no_gap_when_granularity_widens() {
        let midnight = dt("2026-10-21T00:00:00Z");
        let guards = missing_file_bucket_guards(
            &[
                correction(0, 100, midnight),
                correction(100, 200, dt("2026-10-21T09:00:00Z")),
            ],
            Some(UploadBucketSize::Hour),
            UploadBucketSize::Day,
            Some(midnight),
        );
        // 同一 `bucket_start` 两侧都出现 ⇒ 取较长跨度(Day),不留间隙。
        assert_eq!(guards.len(), 2, "{guards:?}");
        assert_eq!(guards[0].bucket_start, midnight);
        assert_eq!(
            guards[0].bucket_end,
            dt("2026-10-22T00:00:00Z"),
            "同一午夜起点取较长跨度(Day)"
        );
        assert_eq!(guards[1].bucket_start, dt("2026-10-21T09:00:00Z"));
        assert_eq!(guards[1].bucket_end, dt("2026-10-21T10:00:00Z"));
        // 覆盖判定:当轮 Day 开放桶 [00:00, 次日 00:00) 与其内任一小时都命中。
        let covers = |ts: DateTime<Utc>| {
            guards
                .iter()
                .any(|guard| ts >= guard.bucket_start && ts < guard.bucket_end)
        };
        for hour in 0..24 {
            let ts = midnight + chrono::Duration::hours(hour);
            assert!(covers(ts), "当轮 Day 开放桶内 {ts} 必须被覆盖");
        }
    }

    /// 粒度未变(常见路径)时两侧跨度一致,且与旧行为逐个相等。
    #[test]
    fn missing_file_guards_match_current_size_when_granularity_unchanged() {
        let open = dt("2026-10-21T09:00:00Z");
        let guards = missing_file_bucket_guards(
            &[correction(0, 100, dt("2026-10-21T08:00:00Z"))],
            Some(UploadBucketSize::Hour),
            UploadBucketSize::Hour,
            Some(open),
        );
        assert_eq!(
            guards,
            vec![
                kaya_core::usage_stats::EventBucketExclusion {
                    bucket_start: dt("2026-10-21T08:00:00Z"),
                    bucket_end: dt("2026-10-21T09:00:00Z"),
                },
                kaya_core::usage_stats::EventBucketExclusion {
                    bucket_start: open,
                    bucket_end: dt("2026-10-21T10:00:00Z"),
                },
            ]
        );
        // 无开放桶(更早天文件不登记)只输出历史固定桶。
        let only_historical = missing_file_bucket_guards(
            &[correction(0, 100, dt("2026-10-21T08:00:00Z"))],
            Some(UploadBucketSize::Hour),
            UploadBucketSize::Hour,
            None,
        );
        assert_eq!(only_historical.len(), 1);
        assert_eq!(only_historical[0].bucket_start, dt("2026-10-21T08:00:00Z"));
        // 从未成功同步(粒度未知)⇒ 退化用当前粒度,不 panic、不产出空跨度。
        let fallback = missing_file_bucket_guards(
            &[],
            None,
            UploadBucketSize::Day,
            Some(dt("2026-10-21T00:00:00Z")),
        );
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].bucket_end, dt("2026-10-22T00:00:00Z"));
    }

    /// 历史跨度来源是 [`last_success_granularity`]:**只有成功同步**推进锚;
    /// 旧盘(字段引入前)没有锚字段时,`confirm_upload_boundary` 在改写
    /// `bucket_size` **之前**用既有 `last_sync_at` 证据把锚补成**改写前的**粒度
    /// —— 兼容窗口据此关闭:边界轮随后失败也留下正确锚。从未成功过
    /// (`last_sync_at = None`)则不补假锚,仍走 `bucket_size` 回退。
    #[test]
    fn minor_last_success_granularity_falls_back_and_only_success_moves_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upload.json");
        // 旧盘:字段引入前的盘 —— 没有锚字段,但**有过一次成功同步**
        // (`last_sync_at` 只由真正成功的同步写入,是本用例的既有证据)。
        let mut legacy = enabled_state("user-a");
        legacy.bucket_size = Some(UploadBucketSize::Day);
        legacy.cursor = Some(dt("2026-10-25T00:00:00Z"));
        legacy.last_sync_at = Some(dt("2026-10-25T08:00:00Z"));
        let value = serde_json::to_value(&legacy).unwrap();
        assert!(
            value.get("last_success_bucket_size").is_none(),
            "None 不得落盘(保持既有 pending receipt 的 payload/digest 兼容): {value}"
        );
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let loaded = load_state(&path).unwrap();
        assert_eq!(loaded.last_success_bucket_size, None);
        assert_eq!(
            last_success_granularity(&loaded),
            Some(UploadBucketSize::Day),
            "锚缺省 ⇒ 按 bucket_size 回退(= 上一次成功同步的粒度)"
        );

        // 边界轮(Day → Hour,身份隔离):**先补锚再改粒度**。
        let mut state = loaded;
        state.backfill_suppressed = true;
        state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
        let hour = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T09:20:00Z");
        assert!(
            confirm_upload_boundary(&mut state, &hour),
            "身份隔离下的粒度切换必须先确认边界"
        );
        assert_eq!(state.bucket_size, Some(UploadBucketSize::Hour));
        assert_eq!(
            state.last_success_bucket_size,
            Some(UploadBucketSize::Day),
            "旧盘 + 成功同步证据 ⇒ 边界改写前把锚补成**改写前的 Day**;补成新粒度会让未成功的 \
             Hour 冒充历史锚(原 bug 仍可达)"
        );
        assert_eq!(
            last_success_granularity(&state),
            Some(UploadBucketSize::Day),
            "补锚之后历史跨度仍按 Day,不受本轮落盘的 Hour 影响"
        );

        // 成功同步 ⇒ 锚前进,并且落盘可读回。
        mark_sync_succeeded(&mut state, &hour, false);
        save_state(&path, &state).unwrap();
        let saved = load_state(&path).unwrap();
        assert_eq!(
            saved.last_success_bucket_size,
            Some(UploadBucketSize::Hour),
            "成功同步必须建立新锚"
        );
        assert_eq!(
            serde_json::to_value(&saved).unwrap()["last_success_bucket_size"],
            serde_json::json!("hour"),
            "有锚时必须落盘(重启后跨度来源不变)"
        );

        // 对称方向(Hour → Day):锚仍停在上一次成功的 Hour,不把历史 Hour 桶
        // 放宽成整天 —— 口径必须精确,不能靠「取较宽者」兜底。
        let mut state = saved;
        state.backfill_suppressed = true;
        let day = coverage_fixture(UploadBucketSize::Day, 90, "2026-10-26T08:00:00Z");
        assert!(confirm_upload_boundary(&mut state, &day));
        assert_eq!(state.bucket_size, Some(UploadBucketSize::Day));
        assert_eq!(
            last_success_granularity(&state),
            Some(UploadBucketSize::Hour),
            "边界轮不得把历史 Hour 桶跨度放宽成整天"
        );
        assert_eq!(
            missing_file_bucket_guards(
                &[correction(0, 100, dt("2026-10-25T09:00:00Z"))],
                last_success_granularity(&state),
                UploadBucketSize::Day,
                None
            ),
            vec![kaya_core::usage_stats::EventBucketExclusion {
                bucket_start: dt("2026-10-25T09:00:00Z"),
                bucket_end: dt("2026-10-25T10:00:00Z"),
            }],
            "历史 Hour 桶按上一次成功的 Hour 取跨度"
        );

        // 旧盘 + **从未成功同步**(`last_sync_at = None`)⇒ 不得补假锚:那种状态的
        // `bucket_size` 可能来自授权路径,没有任何桶按它上传过。
        let mut never_synced = enabled_state("user-a");
        never_synced.bucket_size = Some(UploadBucketSize::Day);
        never_synced.last_sync_at = None;
        never_synced.backfill_suppressed = true;
        assert!(confirm_upload_boundary(&mut never_synced, &hour));
        assert_eq!(never_synced.bucket_size, Some(UploadBucketSize::Hour));
        assert_eq!(
            never_synced.last_success_bucket_size, None,
            "从未成功同步 ⇒ 不得凭失败的边界轮伪造锚"
        );

        // 旧盘 + Hour → Day(对称方向):补出来的锚仍是**改写前的 Hour**,
        // 不把历史 Hour 桶放宽成整天。
        let mut legacy_hour = enabled_state("user-a");
        legacy_hour.bucket_size = Some(UploadBucketSize::Hour);
        legacy_hour.last_sync_at = Some(dt("2026-10-25T09:00:00Z"));
        legacy_hour.backfill_suppressed = true;
        assert!(confirm_upload_boundary(&mut legacy_hour, &day));
        assert_eq!(legacy_hour.bucket_size, Some(UploadBucketSize::Day));
        assert_eq!(
            legacy_hour.last_success_bucket_size,
            Some(UploadBucketSize::Hour),
            "旧盘的对称方向补的是改写前的 Hour,不放宽成整天"
        );
    }

    /// 授权路径(`start_stable_event_boundary`)在**清 `last_sync_at` 之前**就要补锚:
    /// 它同时写入授权当下的桶粒度,若等到之后的 `confirm_upload_boundary` 才补,
    /// 证据(`last_sync_at`)已经被这个函数自己抹掉 ⇒ 旧盘又退回「未成功的粒度当锚」。
    #[test]
    fn minor_account_boundary_seeds_anchor_before_clearing_last_sync_at() {
        let mut state = enabled_state("user-a");
        state.bucket_size = Some(UploadBucketSize::Day);
        state.last_success_bucket_size = None;
        state.last_sync_at = Some(dt("2026-10-25T08:00:00Z"));
        let name = "events-2026-10-25.jsonl".to_string();
        state.event_clock_corrections.insert(
            name.clone(),
            vec![correction(0, 100, dt("2026-10-25T00:00:00Z"))],
        );
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T09:20:00Z");
        start_stable_event_boundary(
            &mut state,
            dt("2026-10-25T09:20:00Z"),
            UploadBucketSize::Hour,
            Some(cov),
            &BTreeMap::new(),
        );
        assert_eq!(
            state.bucket_size,
            Some(UploadBucketSize::Hour),
            "授权写的是授权当下的新粒度"
        );
        assert_eq!(state.last_sync_at, None, "本函数会清掉最近成功同步时间");
        assert_eq!(
            state.last_success_bucket_size,
            Some(UploadBucketSize::Day),
            "清证据**之前**必须先把旧盘锚补成改写前的 Day"
        );
        assert_eq!(
            missing_file_bucket_guards(
                state
                    .event_clock_corrections
                    .get(&name)
                    .map_or(&[], |list| list.as_slice()),
                last_success_granularity(&state),
                UploadBucketSize::Hour,
                None
            )[0]
            .bucket_end,
            dt("2026-10-26T00:00:00Z"),
            "历史 Day 归正桶仍按完整一天,不受授权写入的 Hour 影响"
        );
    }

    /// 换账号停止上传(`disable_for_account_change`)会先清 `last_sync_at`,但那次
    /// 成功同步留下的归正记录仍在盘上 ⇒ 之后的边界确认必须凭 corrections 补锚
    /// (旧盘在「换账号 → 重新同意 → 粒度变化」链上不该丢证据)。
    #[test]
    fn minor_account_change_keeps_corrections_as_anchor_evidence() {
        let mut state = enabled_state("user-a");
        state.bucket_size = Some(UploadBucketSize::Day);
        state.last_success_bucket_size = None;
        state.last_sync_at = Some(dt("2026-10-25T08:00:00Z"));
        state.event_clock_corrections.insert(
            "events-2026-10-25.jsonl".into(),
            vec![correction(0, 100, dt("2026-10-25T00:00:00Z"))],
        );
        disable_for_account_change(
            &mut state,
            "user-b",
            dt("2026-10-25T09:20:00Z"),
            UploadBucketSize::Day,
        );
        assert_eq!(state.last_sync_at, None, "换账号清掉最近成功时间");
        assert_eq!(
            state.last_success_bucket_size, None,
            "停止上传本身不是粒度变化,此刻仍没有锚"
        );
        assert_eq!(
            state.bucket_size,
            Some(UploadBucketSize::Day),
            "停止上传沿用已知粒度"
        );
        assert!(
            !state.event_clock_corrections.is_empty(),
            "归正记录必须保留(reviewer 核实的补锚证据)"
        );

        // 重新同意后首个 coverage 是 Hour:边界确认凭 corrections 补 Day 锚。
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T09:20:00Z");
        assert!(confirm_upload_boundary(&mut state, &cov));
        assert_eq!(state.bucket_size, Some(UploadBucketSize::Hour));
        assert_eq!(
            state.last_success_bucket_size,
            Some(UploadBucketSize::Day),
            "没有 last_sync_at 但有归正记录 ⇒ 仍须补成改写前的 Day"
        );
    }

    /// 无证据(既没有成功时间也没有归正记录)⇒ 任何路径都不得伪造锚。
    #[test]
    fn minor_seed_requires_success_time_or_corrections() {
        let mut state = enabled_state("user-a");
        state.bucket_size = Some(UploadBucketSize::Day);
        state.last_success_bucket_size = None;
        state.last_sync_at = None;
        state.event_clock_corrections.clear();
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T09:20:00Z");
        start_stable_event_boundary(
            &mut state,
            dt("2026-10-25T09:20:00Z"),
            UploadBucketSize::Hour,
            Some(cov),
            &BTreeMap::new(),
        );
        assert_eq!(state.bucket_size, Some(UploadBucketSize::Hour));
        assert_eq!(
            state.last_success_bucket_size, None,
            "授权路径不得凭无证据伪造锚"
        );

        // 再走边界确认:同样不补。
        state.bucket_size = Some(UploadBucketSize::Day);
        state.backfill_suppressed = true;
        assert!(confirm_upload_boundary(&mut state, &cov));
        assert_eq!(state.bucket_size, Some(UploadBucketSize::Hour));
        assert_eq!(
            state.last_success_bucket_size, None,
            "边界确认同样不得凭无证据伪造锚"
        );
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_event_offsets_keeps_metadata_and_identity_on_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let name = "events-2026-10-20.jsonl";
        let path = dir.path().join(name);
        std::fs::write(&path, b"old").unwrap();
        let old_file = std::fs::File::open(&path).unwrap();
        let old_id = kaya_core::usage_stats::event_file_id(&old_file).unwrap();
        drop(old_file);

        // 在 metadata 已读取、身份尚待查询的交界处删除重建。快照必须保留
        // 已打开旧文件的完整 (file_id, len)，不能混用替换文件的任一字段。
        let mut replaced = false;
        let mut replace_after_metadata = |_: &Path| {
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, b"replacement").unwrap();
            replaced = true;
        };
        let offsets =
            snapshot_event_offsets_blocking_impl(dir.path(), Some(&mut replace_after_metadata))
                .unwrap();
        assert!(replaced, "测试必须实际触发 metadata/identity 交界处的替换");
        let watermark = &offsets[name];
        assert_eq!(watermark.file_id, old_id);
        assert_eq!(watermark.offset, 3);

        let new_file = std::fs::File::open(&path).unwrap();
        assert_ne!(
            watermark.file_id,
            kaya_core::usage_stats::event_file_id(&new_file).unwrap()
        );
        assert_ne!(watermark.offset, new_file.metadata().unwrap().len());
    }

    /// Unix 下目录里**无关**的非 UTF-8 文件名不得让整个快照失败。
    ///
    /// 快照是「授权 / 重新开启上传」的入口:一个无关的坏文件名让快照整体
    /// 失败 ⇒ 用户再也开不了上传(用量永远传不上去)。
    ///
    /// 口径(与核心层聚合一致):先按 **OsStr 字节形态**筛 `events-*.jsonl`,
    /// 再只对命中的项做 UTF-8 转换 ⇒ 无关名与「命中但非 UTF-8」的名都跳过。
    #[cfg(unix)]
    #[test]
    fn minor_snapshot_skips_non_utf8_file_names() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        // 字节形态筛选口径(与平台无关):非 UTF-8 的名字一律不是事件文件。
        assert!(!is_event_file_name(OsStr::from_bytes(
            b"\xff\xfe-notes.txt"
        )));
        assert!(is_event_file_name(OsStr::from_bytes(
            b"events-2026-10-20.jsonl"
        )));
        // 形状命中(前缀 + 后缀)但名字不是合法 UTF-8 ⇒ UTF-8 转换阶段跳过。
        assert!(event_file_name(OsStr::from_bytes(b"events-2026-10-21\xff.jsonl")).is_none());
        // 无关名(连形状都不像)⇒ 形状闸直接跳过。
        assert!(event_file_name(OsStr::from_bytes(b"\xff\xfe-notes.txt")).is_none());
        assert_eq!(
            event_file_name(OsStr::from_bytes(b"events-2026-10-20.jsonl")).as_deref(),
            Some("events-2026-10-20.jsonl")
        );

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("events-2026-10-20.jsonl"), b"line\n").unwrap();
        // 无关文件(合法 UTF-8)本来就必须被跳过。
        std::fs::write(dir.path().join("notes.txt"), b"x").unwrap();
        // 非 UTF-8 文件名:**macOS 的内核不允许创建**(open / rename 都报
        // EILSEQ)⇒ 端到端断言只在允许创建的平台上做;过滤口径由上面的纯
        // 函数断言钉死(与平台无关)。
        let unrelated = dir.path().join(OsStr::from_bytes(b"\xff\xfe-notes.txt"));
        let shaped = dir
            .path()
            .join(OsStr::from_bytes(b"events-2026-10-21\xff.jsonl"));
        if std::fs::write(&unrelated, b"x").is_ok() {
            std::fs::write(&shaped, b"x").unwrap();
        }

        let offsets = snapshot_event_offsets_blocking(dir.path()).unwrap();
        assert_eq!(offsets.len(), 1, "只有合法的事件文件进快照: {offsets:?}");
        assert_eq!(offsets["events-2026-10-20.jsonl"].offset, 5);
    }

    // ── 2026-10-30:按部署分状态(跨部署翻转的根因修复)─────────────────
    //
    // 背景:CN 与 Intl 是**两套独立的云端与账号**,却共用过同一份上传
    // 状态文件 ⇒ 账号 id 来回翻转 ⇒ 每次翻转都被判成「换账号」⇒
    // ① 上传被静默关闭(同意作废,用户无感知);
    // ② 每次翻转都换一个新 device_id(控制台设备数虚增:两台机器四台
    //    设备);
    // ③ 30 天回填被永久抑制(历史永远不传,界面却照常显示「已同步」)。

    /// 状态 / 锁文件**按部署分**。
    #[test]
    fn minor_v1_state_never_auto_trusts_legacy_identity() {
        for (enabled, reason) in [
            (false, serde_json::Value::Null),
            (false, serde_json::json!("toggle_off")),
            (true, serde_json::Value::Null),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("state.json");
            let mut value = serde_json::to_value(enabled_state("user-a")).unwrap();
            value["version"] = serde_json::json!(1);
            value["enabled"] = serde_json::json!(enabled);
            value["backfill_suppression_reason"] = reason;
            std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            let state = load_state(&path).unwrap();
            assert!(!consent_is_current(&state));
            assert!(!state.enabled);
            assert_eq!(state.version, 2);
            assert_eq!(
                serde_json::to_value(&state).unwrap()["backfill_suppression_reason"],
                "legacy_unverified"
            );
        }
    }

    #[test]
    fn minor_first_isolation_boundary_keeps_device_and_skips_partial_bucket() {
        let mut state = enabled_state("user-a");
        state.backfill_suppressed = true;
        state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
        state.events_not_before = None;
        let mut legacy = serde_json::to_value(&state).unwrap();
        legacy["version"] = serde_json::json!(1);
        let mut state = decode_state(&serde_json::to_vec(&legacy).unwrap()).unwrap();
        let old_device = state.device_id.clone();
        enable_after_consent(
            &mut state,
            "user-a",
            dt("2026-10-25T08:25:00Z"),
            UploadBucketSize::Hour,
        );
        assert_eq!(state.device_id, old_device);
        assert_eq!(state.cursor, Some(dt("2026-10-25T09:00:00Z")));
        assert!(state.device_boundary_pending);
        assert_eq!(state.events_not_before, Some(dt("2026-10-25T08:25:00Z")));
    }

    #[test]
    fn minor_revocation_floor_survives_account_aba_and_history_reset() {
        let mut state = enabled_state("user-a");
        disable_for_revoke(&mut state);
        let consent_at = dt("2026-10-25T08:25:00Z");
        enable_after_consent(&mut state, "user-a", consent_at, UploadBucketSize::Hour);
        for account in ["user-b", "user-a"] {
            disable_for_account_change(&mut state, account, consent_at, UploadBucketSize::Hour);
            enable_after_consent(&mut state, account, consent_at, UploadBucketSize::Hour);
        }
        // 显式历史授权可放宽账号隔离，但绝不能放宽既有撤销禁传窗口。
        state.backfill_suppressed = false;
        state.backfill_done = false;
        state.events_not_before = None;
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:40:00Z");
        assert_eq!(next_window(&state, &cov, cov.server_time).from, consent_at);
    }

    #[test]
    fn state_paths_are_scoped_per_deployment() {
        let cn = state_path(crate::auth_region::Region::Cn).unwrap();
        let intl = state_path(crate::auth_region::Region::Intl).unwrap();
        assert_ne!(cn, intl, "两个部署不得共用状态文件");
        assert!(cn.ends_with("upload-cn.json"), "CN 状态文件名: got {cn:?}");
        assert!(
            intl.ends_with("upload-intl.json"),
            "Intl 状态文件名: got {intl:?}"
        );
        let cn_lock = lock_path(crate::auth_region::Region::Cn).unwrap();
        let intl_lock = lock_path(crate::auth_region::Region::Intl).unwrap();
        assert_ne!(cn_lock, intl_lock, "两个部署不得共用锁文件");
        assert!(
            cn_lock.ends_with("upload-cn.lock"),
            "CN 锁文件名: got {cn_lock:?}"
        );
        // 旧版共享文件只作**迁移源**。
        assert!(
            legacy_state_path().unwrap().ends_with("upload.json"),
            "旧版共享状态文件只作迁移源"
        );
    }

    /// 跨部署翻转后的**旧版状态形状**:上传被关 + 同意作废 + 回填被抑制
    /// + 事件下界落在翻转那一刻。
    ///
    /// = 「用户点过同意,同意后来被**另一个部署的登录**悄悄销毁」的形状
    /// (盘上**无法**与「同部署内真正的换账号」区分 —— 两者都由
    /// `disable_for_account_change` 写下同一组字段)。
    fn flipped_legacy_state(account: &str) -> PersistedUploadState {
        let mut s = enabled_state(account);
        s.enabled = false;
        s.consent_version = None;
        s.backfill_suppressed = true;
        s.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
        s.backfill_done = true;
        s.events_not_before = Some(dt("2026-10-30T01:32:55Z"));
        s.provider_keys
            .insert("p_0922b922".into(), "preset:kimi-code-plan-cn".into());
        s.last_sync_at = Some(dt("2026-10-29T04:30:56Z"));
        s
    }

    /// 当前schema2的可信fixture搬迁保留同意与设备；真实v1解码另行保守转换。
    #[test]
    fn migrate_trusted_schema2_keeps_the_recorded_consent_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("upload.json");
        let target = dir.path().join("upload-cn.json");
        // 盘上**记着**同意(用户自己点过)⇒ 原样保留。
        let mut legacy_state = flipped_legacy_state("user-a");
        legacy_state.enabled = true;
        legacy_state.consent_version = Some(USAGE_UPLOAD_CONSENT_VERSION.to_string());
        let device = legacy_state.device_id.clone();
        save_state(&legacy, &legacy_state).unwrap();

        assert!(
            migrate_legacy_state(&legacy, &target, "user-a").unwrap(),
            "schema2同账号映射可迁移，但不证明旧事件的历史归属"
        );
        let migrated = load_state(&target).unwrap();
        assert!(
            migrated.enabled,
            "盘上记着同意 ⇒ 开关必须仍开着(更新后上传不该静默关闭)"
        );
        assert_eq!(
            migrated.consent_version.as_deref(),
            Some(USAGE_UPLOAD_CONSENT_VERSION),
            "用户的原始同意必须保留"
        );
        assert_eq!(
            migrated.device_id, device,
            "设备身份必须延续(否则控制台设备数虚增)"
        );
        assert_eq!(migrated.account_id.as_deref(), Some("user-a"));
    }

    /// 同意被**跨部署翻转销毁**(盘上 `consent = null`)⇒ 迁移**不恢复**
    /// 同意:盘上无法区分「翻转销毁」与「真正的换账号」⇒ 不得猜、更不得
    /// 替用户点同意(那会让新账号在用户没同意过的情况下开始上传)。
    /// 用户点一次同意即可(界面明说原因)。
    #[test]
    fn migrate_legacy_state_does_not_restore_a_wiped_consent() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("upload.json");
        let target = dir.path().join("upload-cn.json");
        save_state(&legacy, &flipped_legacy_state("user-a")).unwrap();

        assert!(migrate_legacy_state(&legacy, &target, "user-a").unwrap());
        let migrated = load_state(&target).unwrap();
        assert!(
            !migrated.enabled,
            "同意被销毁时不得自动开启上传(真正的换号场景下新账号没同意过)"
        );
        assert!(migrated.consent_version.is_none(), "不得凭空造同意版本");
        // 设备身份与供应商维度映射仍要延续(否则控制台设备数虚增)。
        assert_eq!(
            migrated.provider_keys.get("p_0922b922").map(String::as_str),
            Some("preset:kimi-code-plan-cn"),
            "供应商维度映射必须延续"
        );
    }

    /// **身份隔离必须原样保留**(2026-10-30 review 的 Critical #2):盘上
    /// **无法区分**「跨部署翻转(伪换号)」与「同部署内真正的换账号」——
    /// 两者留下同一组字段 ⇒ 迁移**不得猜**、不得解除。
    #[test]
    fn migrate_legacy_state_preserves_identity_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("upload.json");
        let target = dir.path().join("upload-cn.json");
        save_state(&legacy, &flipped_legacy_state("user-a")).unwrap();

        assert!(migrate_legacy_state(&legacy, &target, "user-a").unwrap());
        let migrated = load_state(&target).unwrap();
        assert!(
            migrated.backfill_suppressed,
            "回填抑制必须原样保留(解除它可能把另一个账号的历史传上去)"
        );
        assert_eq!(
            migrated.backfill_suppression_reason,
            Some(BackfillSuppressionReason::AccountChange),
            "抑制原因必须原样保留"
        );
        assert_eq!(
            migrated.events_not_before,
            Some(dt("2026-10-30T01:32:55Z")),
            "事件下界必须原样保留(它挡着旧身份的历史)"
        );
        assert!(
            migrated.backfill_done,
            "回填标记必须原样保留(否则界面会说「正在回填」而实际没跑)"
        );
    }

    /// **从未同意过**的旧版状态(v3.2.2 的「首次观察 + 本机已有历史」形状:
    /// 那台机器上每个登录用户都会留下 `enabled=false + consent=null +
    /// backfill_suppressed=true`,却**从未点过同意**)⇒ 迁移**不得替用户
    /// 点同意**(那会让「未取得显式同意前零上传」这条底线破功)。
    #[test]
    fn migrate_legacy_state_never_fabricates_consent_without_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("upload.json");
        let target = dir.path().join("upload-cn.json");
        let mut never_consented = enabled_state("user-a");
        // v3.2.2 首次观察形状:从未同意 + 回填被抑制 + 无原因。
        never_consented.enabled = false;
        never_consented.consent_version = None;
        never_consented.backfill_suppressed = true;
        never_consented.backfill_suppression_reason = None;
        never_consented.backfill_done = true;
        never_consented.provider_keys.clear();
        never_consented.last_sync_at = None;
        save_state(&legacy, &never_consented).unwrap();

        assert!(migrate_legacy_state(&legacy, &target, "user-a").unwrap());
        let migrated = load_state(&target).unwrap();
        assert!(
            !migrated.enabled,
            "从未同意过的用户不得被迁移「顺手打开」上传"
        );
        assert!(
            migrated.consent_version.is_none(),
            "不得凭空造同意版本(同意版本是用户点的,不是迁移造的)"
        );
        assert!(migrated.backfill_suppressed, "回填抑制必须原样保留");
    }

    /// **撤销后重新同意**的形状(`reenable_after_revoke` 写出的:`revoked =
    /// false` 但原因仍是 `revoked` + 有事件下界)⇒ 迁移必须**原样**保留
    /// 撤销隔离(撤销前的历史永不补传)。
    #[test]
    fn migrate_legacy_state_preserves_post_reconsent_revoke_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("upload.json");
        let target = dir.path().join("upload-cn.json");
        let mut revoked_then_reconsented = enabled_state("user-a");
        revoked_then_reconsented.revoked = false;
        revoked_then_reconsented.backfill_suppressed = true;
        revoked_then_reconsented.backfill_suppression_reason =
            Some(BackfillSuppressionReason::Revoked);
        revoked_then_reconsented.backfill_done = true;
        revoked_then_reconsented.events_not_before = Some(dt("2026-10-28T09:00:00Z"));
        save_state(&legacy, &revoked_then_reconsented).unwrap();

        assert!(migrate_legacy_state(&legacy, &target, "user-a").unwrap());
        let migrated = load_state(&target).unwrap();
        assert_eq!(
            migrated.backfill_suppression_reason,
            Some(BackfillSuppressionReason::Revoked),
            "撤销隔离必须原样保留(撤销前的用量不会补传)"
        );
        assert_eq!(
            migrated.events_not_before,
            Some(dt("2026-10-28T09:00:00Z")),
            "撤销后的事件下界必须保留"
        );
        assert!(migrated.backfill_suppressed, "撤销隔离不得被迁移解除");
    }

    /// **真正的同部署换账号**的形状(`disable_for_account_change` 写的:
    /// 同意作废 + 换设备 id + 原因 `account_change` + 事件下界清空)⇒
    /// 迁移**不得**解除隔离(那会把旧账号的历史传到新账号名下)。
    #[test]
    fn migrate_legacy_state_preserves_real_account_change_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("upload.json");
        let target = dir.path().join("upload-cn.json");
        let mut switched = enabled_state("user-b");
        switched.enabled = false;
        switched.consent_version = None;
        switched.backfill_suppressed = true;
        switched.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
        switched.backfill_done = true;
        switched.events_not_before = None;
        switched.provider_keys.clear();
        switched.last_sync_at = None;
        save_state(&legacy, &switched).unwrap();

        assert!(migrate_legacy_state(&legacy, &target, "user-b").unwrap());
        let migrated = load_state(&target).unwrap();
        assert!(migrated.backfill_suppressed, "真换账号的回填隔离必须保留");
        assert_eq!(
            migrated.backfill_suppression_reason,
            Some(BackfillSuppressionReason::AccountChange)
        );
        assert!(
            !migrated.enabled,
            "同意被真换号作废 ⇒ 不得凭空恢复(要用户自己重新同意)"
        );
    }

    /// 迁移后**回填仍被抑制** ⇒ 界面会明说「最近 30 天未回填」;用户想
    /// 要那 30 天历史时走**显式动作**(`backfill_history`)。
    #[test]
    fn migrated_state_does_not_want_backfill_until_the_user_asks() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("upload.json");
        let target = dir.path().join("upload-cn.json");
        save_state(&legacy, &flipped_legacy_state("user-a")).unwrap();
        migrate_legacy_state(&legacy, &target, "user-a").unwrap();

        let migrated = load_state(&target).unwrap();
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-30T02:30:00Z");
        let window = next_window(&migrated, &cov, dt("2026-10-30T02:30:00Z"));
        assert!(
            window.backfill.is_none(),
            "迁移不得擅自解除身份隔离(回填窗口必须等用户显式要求): got {window:?}"
        );
    }

    /// 当前schema2合成fixture搬迁：保留已授权状态、设备/供应商映射及隔离范围。
    /// fixture借用旧事故的部分字段形状，但不是实际schema v1文件，不能用它
    /// 证明旧身份可信。真实v1转换另有磁盘输入回归，必须清旧同意并保守隔离。
    #[test]
    fn migrate_trusted_schema2_preserves_isolated_shape() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("upload.json");
        let target = dir.path().join("upload-cn.json");
        let mut real = enabled_state("cn-user");
        real.backfill_suppressed = true;
        real.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
        real.backfill_done = true;
        real.events_not_before = Some(dt("2026-10-30T01:32:55Z"));
        // 伪换号把游标推到下一桶边界(未来水位)。
        real.cursor = Some(dt("2026-10-30T03:00:00Z"));
        real.provider_keys
            .insert("p_0922b922".into(), "preset:kimi-code-plan-cn".into());
        let device = real.device_id.clone();
        save_state(&legacy, &real).unwrap();

        assert!(migrate_legacy_state(&legacy, &target, "cn-user").unwrap());
        let migrated = load_state(&target).unwrap();
        assert!(migrated.enabled, "开关必须仍开着");
        assert_eq!(
            migrated.consent_version.as_deref(),
            Some(USAGE_UPLOAD_CONSENT_VERSION),
            "同意版本必须原样保留(用户不必重新点同意)"
        );
        assert_eq!(migrated.device_id, device, "设备身份必须延续");
        assert_eq!(
            migrated.provider_keys.get("p_0922b922").map(String::as_str),
            Some("preset:kimi-code-plan-cn"),
            "供应商维度映射必须延续(否则重发同一旧桶会换维度)"
        );
        assert!(
            migrated.backfill_suppressed,
            "身份隔离必须原样保留(解除它可能把另一个账号的历史传上去)"
        );
        assert_eq!(
            migrated.events_not_before,
            Some(dt("2026-10-30T01:32:55Z")),
            "事件下界必须原样保留"
        );
    }

    /// 账号不同不能证明部署不同，也可能是同部署内换号；保守创建隔离目标，
    /// 保留安装设备 id 与供应商首见映射，但不继承同意，继续保留已知撤销限制。
    #[test]
    fn migrate_legacy_state_creates_isolated_target_when_account_differs() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("upload.json");
        let target = dir.path().join("upload-cn.json");
        save_state(&legacy, &flipped_legacy_state("intl-user")).unwrap();

        assert!(migrate_legacy_state(&legacy, &target, "cn-user").unwrap());
        let migrated = load_state(&target).unwrap();
        assert_eq!(
            migrated.device_id,
            flipped_legacy_state("intl-user").device_id,
            "账号不匹配也不改变安装设备 id"
        );
        assert!(migrated.device_boundary_pending);
        assert!(!migrated.enabled);
        assert_eq!(migrated.consent_version, None);
        assert_eq!(migrated.account_id.as_deref(), Some("cn-user"));
        assert!(migrated.backfill_suppressed);
        assert_eq!(
            migrated.backfill_suppression_reason,
            Some(BackfillSuppressionReason::AccountChange)
        );
        assert_eq!(
            migrated.provider_keys.get("p_0922b922").map(String::as_str),
            Some("preset:kimi-code-plan-cn"),
            "稳定设备上的供应商首见映射必须跨账号迁移保持连续"
        );
    }

    #[tokio::test]
    async fn migrate_old_mismatch_pending_receipt_restores_stable_identity_for_history() {
        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("upload.json");
        let target = dir.path().join("upload-cn.json");
        let legacy_state = enabled_state("old-account");
        let mut value = serde_json::to_value(&legacy_state).unwrap();
        value["version"] = serde_json::json!(1);
        value["provider_keys"] = serde_json::json!({"p_0922b922":"preset:old"});
        let bytes = serde_json::to_vec(&value).unwrap();
        std::fs::write(&legacy, &bytes).unwrap();

        // origin/master 旧实现的 mismatch pending：随机新设备、boundary=false。
        // 新版必须按原 payload 验证，而不是用新默认值覆盖后拒绝续迁移。
        let mut pending = PersistedUploadState::disabled_default();
        pending.account_id = Some("new-account".into());
        pending.backfill_done = true;
        pending.backfill_suppressed = true;
        pending.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
        pending.migration_receipt = Some(MigrationReceipt {
            schema: 1,
            deployment: "cn".into(),
            source_digest: digest(&bytes),
            target_digest: migration_payload_digest(&pending).unwrap(),
            disposition: "mismatch_isolated".into(),
            verified: false,
        });
        save_state(&target, &pending).unwrap();

        migrate_legacy_state(&legacy, &target, "new-account").unwrap();
        let migrated = load_state(&target).unwrap();
        assert!(migrated.migration_receipt.unwrap().verified);
        assert_eq!(migrated.device_id, legacy_state.device_id);
        assert!(migrated.device_boundary_pending);
        assert_eq!(
            migrated.provider_keys.get("p_0922b922").map(String::as_str),
            Some("preset:old"),
            "原 pending 按旧 payload 验证，完成后恢复安装级设备和首见映射"
        );

        kaya_core::usage_stats::append_event(
            dir.path(),
            &kaya_core::usage_stats::UsageEvent {
                deployment: Some("cn".into()),
                ts: "2026-10-25T10:10:00Z".into(),
                source: "chat".into(),
                agent: "cli".into(),
                provider_id: "p_0922b922".into(),
                model_id: "default".into(),
                prompt_tokens: None,
                completion_tokens: None,
                total_tokens: Some(15),
            },
        )
        .unwrap();
        let model_file = dir.path().join("model-library.json");
        std::fs::write(&model_file, br#"{"version":2,"providers":[]}"#).unwrap();
        let log_dir = dir.path().join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let server = MockServer::start().await;
        expect_json(
            &server,
            "GET",
            "/user/usage/tokens/coverage",
            coverage_body("hour", 90, "2026-10-25T11:30:00Z"),
        )
        .await;
        expect_json(
            &server,
            "POST",
            "/user/devices",
            json!({"code":0,"data":{},"message":"ok"}),
        )
        .await;
        expect_json(
            &server,
            "POST",
            "/user/usage/tokens/backfill",
            ingest_body(1, json!([])),
        )
        .await;
        let tokens: Arc<dyn TokenProvider> = Arc::new(FakeTokens::new(&["test-jwt"]));
        let client = Arc::new(CloudClient::new(&server.uri(), tokens).unwrap());
        let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("new-account"));
        let deps = SyncDeps {
            deployment: kaya_core::usage_stats::UsageDeployment::Cn,
            client,
            session,
            state_path: target.clone(),
            lock_path: target.with_extension("lock"),
            legacy_state_path: legacy.clone(),
            usage_dir: dir.path().to_path_buf(),
            model_library_path: model_file,
            log_dir: Some(log_dir),
            cancel: Arc::new(AtomicBool::new(false)),
            mutate_attempts: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        let engine = Arc::new(UploadEngine::with_emitter(deps, None));
        engine
            .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
            .await
            .unwrap();
        let scope = engine.status().history_scope.unwrap();
        engine.backfill_history(&scope).await.unwrap();
        engine.sync_now().await.unwrap();

        let requests = captured(&server).await;
        let backfill = requests
            .iter()
            .find(|request| request.path == "/user/usage/tokens/backfill")
            .unwrap();
        assert_eq!(backfill.body["device_id"], legacy_state.device_id);
        assert_ne!(backfill.body["device_id"], pending.device_id);
        assert_eq!(
            backfill.body["buckets"][0]["provider_key"], "preset:old",
            "历史回填不得换到另一供应商桶维度"
        );
    }

    #[test]
    fn invalid_legacy_never_creates_a_target_or_default() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("upload.json");
        let target = dir.path().join("upload-cn.json");
        let invalid_states = [
            (b"{".to_vec(), UploadError::StateInvalid),
            (
                serde_json::to_vec(&serde_json::json!({"version": 999})).unwrap(),
                UploadError::Permanent("usage_upload_state_unsupported"),
            ),
            (
                serde_json::to_vec(&PersistedUploadState {
                    device_id: "bad".into(),
                    // 版本外的 UUID 含 999，不得被误判为未来版本。
                    evidence_epoch: "99900000-0000-4000-8000-000000000000".into(),
                    ..enabled_state("a")
                })
                .unwrap(),
                UploadError::StateInvalid,
            ),
            (
                serde_json::to_vec(&PersistedUploadState {
                    revoked: true,
                    ..enabled_state("a")
                })
                .unwrap(),
                UploadError::StateInvalid,
            ),
        ];
        for (bytes, expected) in invalid_states {
            std::fs::write(&legacy, bytes).unwrap();
            assert_eq!(
                load_or_migrate_state(&target, &legacy, Some("a"), None).unwrap_err(),
                expected
            );
            assert!(!target.exists());
        }
        std::fs::remove_file(&legacy).unwrap();
        std::fs::create_dir(&legacy).unwrap();
        assert_eq!(
            load_or_migrate_state(&target, &legacy, Some("a"), None).unwrap_err(),
            UploadError::StateInvalid
        );
        assert!(!target.exists());
        std::fs::remove_dir(&legacy).unwrap();
        save_state(&legacy, &enabled_state("a")).unwrap();
        assert_eq!(
            load_or_migrate_state(&target, &legacy, Some("a"), None)
                .unwrap()
                .account_id
                .as_deref(),
            Some("a")
        );
    }

    /// 已迁移过 ⇒ 幂等(不得覆盖新状态)。
    #[test]
    fn migrate_legacy_state_is_noop_when_target_exists() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("upload.json");
        let target = dir.path().join("upload-cn.json");
        save_state(&legacy, &flipped_legacy_state("user-a")).unwrap();
        let mut existing = enabled_state("user-a");
        existing.device_id = "d_bbbb2222".into();
        save_state(&target, &existing).unwrap();

        assert!(!migrate_legacy_state(&legacy, &target, "user-a").unwrap());
        assert_eq!(
            load_state(&target).unwrap().device_id,
            "d_bbbb2222",
            "已有状态不得被旧文件覆盖"
        );
    }

    /// 撤销态原样迁移:撤销是用户的明确动作,不得被迁移复活。
    #[test]
    fn migrate_legacy_state_keeps_revoked_state_revoked() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("upload.json");
        let target = dir.path().join("upload-cn.json");
        let mut legacy_state = flipped_legacy_state("user-a");
        legacy_state.revoked = true;
        save_state(&legacy, &legacy_state).unwrap();

        assert!(migrate_legacy_state(&legacy, &target, "user-a").unwrap());
        let migrated = load_state(&target).unwrap();
        assert!(migrated.revoked, "撤销必须保持");
        assert!(!migrated.enabled, "撤销后不得自动开启");
        assert!(
            migrated.backfill_suppressed,
            "撤销隔离必须保持(撤销前的历史不回填)"
        );
    }

    /// HOME 重定向(测试隔离真实用户目录)。
    struct HomeGuard {
        previous: Option<String>,
        previous_userprofile: Option<String>,
        tmp: PathBuf,
    }

    impl HomeGuard {
        fn new() -> Self {
            let tmp =
                std::env::temp_dir().join(format!("kaya-usage-upload-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&tmp).unwrap();
            let previous = std::env::var("HOME").ok();
            // SAFETY:Drop 恢复;并行测试靠 HOME_LOCK 串行 + 独立 tempdir。
            std::env::set_var("HOME", &tmp);
            let previous_userprofile = std::env::var("USERPROFILE").ok();
            std::env::set_var("USERPROFILE", &tmp);
            Self {
                previous,
                previous_userprofile,
                tmp,
            }
        }

        fn home(&self) -> &Path {
            &self.tmp
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match &self.previous_userprofile {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
            let _ = std::fs::remove_dir_all(&self.tmp);
        }
    }

    // ── 账号切换 / 撤销隔离(brief 给定用例) ─────────────────────────────

    #[test]
    fn account_switch_never_backfills_old_events() {
        let mut s = enabled_state("user-a");
        disable_for_account_change(
            &mut s,
            "user-b",
            dt("2026-10-25T08:20:00Z"),
            UploadBucketSize::Hour,
        );
        assert!(!s.enabled);
        assert_eq!(s.account_id.as_deref(), Some("user-b"));
        assert_eq!(s.cursor, Some(dt("2026-10-25T09:00:00Z")));
        assert_eq!(s.device_id, "d_aaaa1111", "换账号不改变设备安装标识");
        assert!(s.device_boundary_pending);
        assert!(s.backfill_done); // 重新 consent 后只走 batch,不走 backfill
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::AccountChange)
        );
    }

    #[test]
    fn revoked_device_requires_new_id_and_skips_history() {
        let mut s = enabled_state("user-a");
        let old = s.device_id.clone();
        disable_for_revoke(&mut s);
        assert!(!s.enabled && s.revoked);
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::Revoked)
        );
        reenable_after_revoke(&mut s, dt("2026-10-25T08:20:00Z"), UploadBucketSize::Hour);
        assert_ne!(s.device_id, old);
        assert!(s.enabled && !s.revoked && s.backfill_done);
        assert_eq!(
            s.cursor,
            Some(dt("2026-10-25T08:00:00Z")),
            "重新同意后游标重定到当前桶起点"
        );
        assert_eq!(
            s.events_not_before,
            Some(dt("2026-10-25T08:20:00Z")),
            "撤销前的历史由事件下界排除"
        );
    }

    // ── 同账号关开关 / 首次与重新同意(review fix round 1) ───────────────

    #[test]
    fn state_toggle_off_stops_upload_but_keeps_account_device_and_consent() {
        let mut s = enabled_state("user-a");
        let device = s.device_id.clone();
        disable_toggle(&mut s, dt("2026-10-25T08:20:00Z"), UploadBucketSize::Hour);
        assert!(!s.enabled);
        assert_eq!(
            s.cursor,
            Some(dt("2026-10-25T09:00:00Z")),
            "关开关 → 下一桶边界"
        );
        assert!(s.backfill_done);
        assert_eq!(s.account_id.as_deref(), Some("user-a"), "关开关不改账号");
        assert_eq!(s.device_id, device, "关开关不改设备 id");
        assert_eq!(
            s.consent_version.as_deref(),
            Some(USAGE_UPLOAD_CONSENT_VERSION),
            "关开关不改同意(再打开无需重新同意)"
        );
        assert!(s.backfill_suppressed, "关开关后不得再回填历史");
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::ToggleOff)
        );
    }

    #[test]
    fn state_toggle_off_window_is_empty_during_closed_period() {
        let mut s = enabled_state("user-a");
        disable_toggle(&mut s, dt("2026-10-25T08:20:00Z"), UploadBucketSize::Hour);
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:30:00Z");
        let w = next_window(&s, &cov, dt("2026-10-25T08:30:00Z"));
        assert_eq!(w.backfill, None);
        assert!(
            w.from > w.to,
            "关闭期间窗口必须为空(事件不补传): from={} to={}",
            w.from,
            w.to
        );
    }

    #[test]
    fn state_consent_keeps_existing_watermarks() {
        let mut s = enabled_state("user-a");
        s.cursor = Some(dt("2026-10-25T08:00:00Z"));
        s.backfill_done = true;
        s.bucket_size = Some(UploadBucketSize::Hour);
        let device = s.device_id.clone();
        enable_after_consent(
            &mut s,
            "user-a",
            dt("2026-10-25T08:20:00Z"),
            UploadBucketSize::Hour,
        );
        assert!(s.enabled);
        assert_eq!(s.account_id.as_deref(), Some("user-a"));
        assert_eq!(
            s.consent_version.as_deref(),
            Some(USAGE_UPLOAD_CONSENT_VERSION)
        );
        assert_eq!(
            s.cursor,
            Some(dt("2026-10-25T08:00:00Z")),
            "同意不改历史水位"
        );
        assert!(s.backfill_done);
        assert_eq!(s.bucket_size, Some(UploadBucketSize::Hour));
        assert_eq!(s.device_id, device, "同意不改设备 id");
    }

    #[test]
    fn state_consent_after_revoke_creates_new_device_id() {
        let mut s = enabled_state("user-a");
        disable_for_revoke(&mut s);
        let old = s.device_id.clone();
        enable_after_consent(
            &mut s,
            "user-a",
            dt("2026-10-25T08:20:00Z"),
            UploadBucketSize::Hour,
        );
        assert_ne!(s.device_id, old, "撤销后重新同意必须换新设备 id");
        assert!(
            s.enabled && !s.revoked,
            "矛盾态 revoked && enabled 不得出现"
        );
        assert_eq!(s.cursor, Some(dt("2026-10-25T08:00:00Z")), "当前桶起点");
        assert_eq!(
            s.events_not_before,
            Some(dt("2026-10-25T08:20:00Z")),
            "撤销前的历史由事件下界排除"
        );
        assert!(s.backfill_done);
        assert!(s.backfill_suppressed, "撤销后不得回填旧历史");
    }

    #[test]
    fn state_revoked_and_enabled_fails_closed_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upload.json");
        std::fs::write(
            &path,
            br#"{"version":1,"device_id":"d_aaaa1111","enabled":true,"account_id":"user-a",
                 "consent_version":"kaya-usage-upload-v1","cursor":null,"backfill_done":true,
                 "bucket_size":"hour","revoked":true,"provider_keys":{}}"#,
        )
        .unwrap();
        assert_eq!(
            load_state(&path).unwrap_err(),
            UploadError::StateInvalid,
            "矛盾态(revoked && enabled)必须 fail-closed"
        );
    }

    #[test]
    fn state_old_state_file_without_latch_loads_as_unverified() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upload.json");
        std::fs::write(
            &path,
            br#"{"version":1,"device_id":"d_aaaa1111","enabled":true,"account_id":"user-a",
                 "consent_version":"kaya-usage-upload-v1","cursor":null,"backfill_done":true,
                 "bucket_size":"hour","revoked":false,"provider_keys":{}}"#,
        )
        .unwrap();
        let s = load_state(&path).unwrap();
        assert!(s.backfill_suppressed, "旧状态不因缺字段获得历史授权");
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::LegacyUnverified)
        );
    }

    // ── 历史隔离:关闭 / 换账号 / 撤销后不得因换粒度而回填 ───────────────

    #[test]
    fn state_bucket_size_change_after_account_switch_does_not_backfill() {
        let mut s = enabled_state("user-a");
        disable_for_account_change(
            &mut s,
            "user-b",
            dt("2026-10-25T08:20:00Z"),
            UploadBucketSize::Hour,
        );
        // 部署粒度 hour → day:不得重跑 30 天回填(旧账号历史不得补传)。
        let cov = coverage_fixture(UploadBucketSize::Day, 90, "2026-10-25T09:20:00Z");
        let w = next_window(&s, &cov, dt("2026-10-25T09:20:00Z"));
        assert_eq!(w.backfill, None, "换账号后换粒度也不得回填");
        assert_eq!(
            w.from,
            dt("2026-10-25T09:00:00Z"),
            "尚未重新授权前只从下一桶继续"
        );
        assert!(
            w.from > cov.server_time - Duration::days(30),
            "窗口不得回溯到回填起点"
        );
    }

    #[test]
    fn state_bucket_size_change_after_revoke_does_not_backfill() {
        let mut s = enabled_state("user-a");
        disable_for_revoke(&mut s);
        reenable_after_revoke(&mut s, dt("2026-10-25T08:20:00Z"), UploadBucketSize::Hour);
        let cov = coverage_fixture(UploadBucketSize::Day, 90, "2026-10-25T09:20:00Z");
        let w = next_window(&s, &cov, dt("2026-10-25T09:20:00Z"));
        assert_eq!(w.backfill, None, "撤销后换粒度也不得回填");
        assert_eq!(
            w.from,
            dt("2026-10-25T08:20:00Z"),
            "窗口下界 = 事件下界(撤销前的历史不外传)"
        );
    }

    #[test]
    fn state_bucket_size_change_after_toggle_does_not_backfill() {
        let mut s = enabled_state("user-a");
        disable_toggle(&mut s, dt("2026-10-25T08:20:00Z"), UploadBucketSize::Hour);
        let cov = coverage_fixture(UploadBucketSize::Day, 90, "2026-10-25T09:20:00Z");
        let w = next_window(&s, &cov, dt("2026-10-25T09:20:00Z"));
        assert_eq!(w.backfill, None, "关开关后换粒度也不得回填");
        assert_eq!(w.from, dt("2026-10-25T09:00:00Z"));
    }

    #[test]
    fn state_fresh_install_first_consent_still_backfills() {
        let mut s = PersistedUploadState::disabled_default();
        assert!(!s.backfill_suppressed, "全新安装缺省不抑制回填");
        enable_after_consent(
            &mut s,
            "user-a",
            dt("2026-10-25T08:20:00Z"),
            UploadBucketSize::Hour,
        );
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:20:00Z");
        let w = next_window(&s, &cov, dt("2026-10-25T08:20:00Z"));
        assert_eq!(w.backfill, Some(30), "全新安装首次同意仍要回填");
        assert_eq!(
            s.events_not_before, None,
            "首次授权不设事件下界(回填 30 天是既有行为)"
        );
    }

    // ── 重新授权的回填资格与身份隔离(2026-10-28)──────────────────────
    //
    // 两条并行的口径:
    // - **同账号重新授权** ⇒ **重新获得回填资格**:授权后立即按新到旧
    //   回填最近 30 天本机历史(当前桶优先),不再只传授权后的新数据。
    //   覆盖明确 ToggleOff 关闭后重开 / 旧版 `enabled = false` 且保留 v1 consent 的开关循环 /
    //   其它需要重新 consent 的同账号重开。
    // - **明确识别出的身份变更**(换账号 / 撤销)⇒ **保持隔离**:不回填
    //   旧身份历史;事件下界 `events_not_before` = 授权当下。账号 / legacy
    //   边界从下一完整桶开始；撤销后的新设备仍可立即上传当前桶。

    /// v3.2.2 已观察到的账号切换(`backfill_suppressed = true`、无原因、
    /// `consent_version = null`)重新授权 ⇒ 保持身份隔离;补记
    /// `account_change` 原因,后续开关循环也不得重新开放旧账号历史。
    #[test]
    fn state_legacy_reasonless_account_change_keeps_isolation_after_toggle_cycle() {
        let mut s = enabled_state("user-b");
        s.backfill_suppressed = true;
        s.backfill_suppression_reason = None;
        s.enabled = false;
        s.consent_version = None;
        s.cursor = Some(dt("2026-10-25T09:00:00Z"));

        let consent_at = dt("2026-10-25T08:20:00Z");
        enable_after_consent(&mut s, "user-b", consent_at, UploadBucketSize::Hour);

        assert!(s.backfill_suppressed, "账号切换后必须保持回填抑制");
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::AccountChange),
            "旧版账号切换形状必须补记隔离原因"
        );
        assert!(s.backfill_done, "账号切换后不得重新开放 /backfill");
        assert_eq!(s.events_not_before, Some(consent_at));
        assert_eq!(s.cursor, Some(UploadBucketSize::Hour.ceil(consent_at)));

        disable_toggle(&mut s, dt("2026-10-25T09:20:00Z"), UploadBucketSize::Hour);
        let reopen_at = dt("2026-10-25T10:20:00Z");
        enable_after_consent(&mut s, "user-b", reopen_at, UploadBucketSize::Hour);
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::AccountChange),
            "开关循环不得把账号切换改写为同账号重开"
        );
        assert!(s.backfill_suppressed && s.backfill_done);
        assert_eq!(s.events_not_before, Some(consent_at));

        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T10:30:00Z");
        let w = next_window(&s, &cov, reopen_at);
        assert_eq!(w.backfill, None, "账号切换后不得回填旧账号历史");
        assert!(
            w.from >= consent_at,
            "窗口不得覆盖授权前历史: from={}",
            w.from
        );
    }

    #[test]
    fn state_pending_boundary_reopen_preserves_authorized_cursor() {
        let mut s = enabled_state("user-a");
        disable_for_account_change(
            &mut s,
            "user-b",
            dt("2026-10-25T08:10:00Z"),
            UploadBucketSize::Hour,
        );
        enable_after_consent(
            &mut s,
            "user-b",
            dt("2026-10-25T08:20:00Z"),
            UploadBucketSize::Hour,
        );
        disable_toggle(&mut s, dt("2026-10-25T09:20:00Z"), UploadBucketSize::Hour);
        enable_after_consent(
            &mut s,
            "user-b",
            dt("2026-10-25T09:25:00Z"),
            UploadBucketSize::Hour,
        );

        assert!(s.device_boundary_pending, "本机跨桶不能确认云端边界");
        assert_eq!(s.cursor, Some(dt("2026-10-25T09:00:00Z")));
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T09:40:00Z");
        let w = next_window(&s, &cov, dt("2026-10-25T09:40:00Z"));
        assert_eq!(w.from, dt("2026-10-25T09:00:00Z"));
    }

    #[test]
    fn state_identity_reopen_never_skips_or_regresses_authorized_cursor() {
        for pending in [false, true] {
            let mut s = enabled_state("user-b");
            s.backfill_suppressed = true;
            s.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            s.events_not_before = Some(dt("2026-10-25T08:20:00Z"));
            s.cursor = Some(dt("2026-10-25T09:00:00Z"));
            s.device_boundary_pending = pending;
            disable_toggle(&mut s, dt("2026-10-25T09:20:00Z"), UploadBucketSize::Hour);
            enable_after_consent(
                &mut s,
                "user-b",
                dt("2026-10-25T09:25:00Z"),
                UploadBucketSize::Hour,
            );
            assert_eq!(s.cursor, Some(dt("2026-10-25T09:00:00Z")));
            assert_eq!(s.device_boundary_pending, pending);
        }
    }

    #[test]
    fn state_cloud_consent_uses_server_time_and_keeps_aligned_bucket() {
        for (authorized_at, expected) in [
            ("2026-10-25T08:20:00Z", "2026-10-25T09:00:00Z"),
            ("2026-10-25T09:00:00Z", "2026-10-25T09:00:00Z"),
        ] {
            let mut s = enabled_state("user-a");
            disable_for_account_change(
                &mut s,
                "user-b",
                dt("2026-10-25T08:10:00Z"),
                UploadBucketSize::Hour,
            );
            let cloud = coverage_fixture(UploadBucketSize::Hour, 90, authorized_at);
            enable_after_consent_with_coverage(
                &mut s,
                "user-b",
                dt("2026-10-25T07:20:00Z"),
                UploadBucketSize::Hour,
                Some(cloud),
                &BTreeMap::new(),
            );
            assert_eq!(s.events_not_before, Some(dt(authorized_at)));
            assert_eq!(s.cursor, Some(dt(expected)));
            assert!(!s.device_boundary_pending);
        }
    }

    #[test]
    fn state_online_reopen_consumes_pending_boundary_coverage() {
        let mut s = enabled_state("user-a");
        disable_for_account_change(
            &mut s,
            "user-b",
            dt("2026-10-25T08:10:00Z"),
            UploadBucketSize::Hour,
        );
        enable_after_consent(
            &mut s,
            "user-b",
            dt("2026-10-25T08:20:00Z"),
            UploadBucketSize::Hour,
        );
        assert!(s.device_boundary_pending);
        let cloud = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T10:20:00Z");
        enable_after_consent_with_coverage(
            &mut s,
            "user-b",
            dt("2026-10-25T10:20:00Z"),
            UploadBucketSize::Hour,
            Some(cloud),
            &BTreeMap::new(),
        );
        assert!(!s.device_boundary_pending);
        assert_eq!(s.events_not_before, Some(cloud.server_time));
        assert_eq!(s.cursor, Some(dt("2026-10-25T11:00:00Z")));
    }

    #[test]
    fn state_revoke_consent_excludes_events_existing_before_reconsent() {
        let mut s = enabled_state("user-a");
        disable_for_revoke(&mut s);
        let offsets = BTreeMap::from([(
            "events-2026-10-25.jsonl".into(),
            kaya_core::usage_stats::EventFileWatermark {
                file_id: "file-a".into(),
                offset: 123,
            },
        )]);
        let cloud = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:20:00Z");
        enable_after_consent_with_coverage(
            &mut s,
            "user-a",
            dt("2026-10-25T07:20:00Z"),
            UploadBucketSize::Hour,
            Some(cloud),
            &offsets,
        );
        assert_eq!(
            s.event_exclusions.get("events-2026-10-25.jsonl"),
            Some(&vec![kaya_core::usage_stats::EventByteRange {
                start: 0,
                end: 123,
                file_id: Some("file-a".into()),
            }])
        );
        assert!(s.event_exclusions_captured);
        assert!(!s.device_boundary_pending);
    }

    #[test]
    fn state_offline_consent_rebases_at_first_coverage() {
        let mut s = enabled_state("user-a");
        s.last_sync_at = Some(dt("2026-10-25T06:00:00Z"));
        disable_for_account_change(
            &mut s,
            "user-b",
            dt("2026-10-25T07:10:00Z"),
            UploadBucketSize::Hour,
        );
        enable_after_consent(
            &mut s,
            "user-b",
            dt("2026-10-25T07:20:00Z"),
            UploadBucketSize::Hour,
        );
        assert!(s.device_boundary_pending);
        assert_eq!(s.last_sync_at, None);
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T12:30:00Z");
        assert!(confirm_upload_boundary(&mut s, &cov));
        assert_eq!(s.events_not_before, Some(cov.server_time));
        assert_eq!(s.cursor, Some(dt("2026-10-25T13:00:00Z")));
        assert!(!s.device_boundary_pending);
    }

    #[test]
    fn state_suppressed_bucket_change_aligns_server_and_existing_cursor() {
        let mut s = enabled_state("user-a");
        s.backfill_suppressed = true;
        s.cursor = Some(dt("2026-10-25T09:00:00Z"));
        s.bucket_size = Some(UploadBucketSize::Hour);
        let cov = coverage_fixture(UploadBucketSize::Day, 90, "2026-10-25T00:00:00Z");
        assert!(confirm_upload_boundary(&mut s, &cov));
        assert_eq!(s.cursor, Some(dt("2026-10-26T00:00:00Z")));
        assert_eq!(s.bucket_size, Some(UploadBucketSize::Day));

        let mut authorized = enabled_state("user-a");
        authorized.backfill_suppressed = true;
        authorized.events_not_before = Some(dt("2026-10-23T08:20:00Z"));
        authorized.cursor = Some(dt("2026-10-25T09:00:00Z"));
        authorized.bucket_size = Some(UploadBucketSize::Hour);
        let cov = coverage_fixture(UploadBucketSize::Day, 90, "2026-10-25T09:20:00Z");
        assert!(confirm_upload_boundary(&mut authorized, &cov));
        assert_eq!(authorized.cursor, Some(dt("2026-10-25T00:00:00Z")));

        authorized.cursor = Some(dt("2026-10-24T09:00:00Z"));
        authorized.bucket_size = Some(UploadBucketSize::Hour);
        let delayed = coverage_fixture(UploadBucketSize::Day, 90, "2026-10-25T12:30:00Z");
        assert!(confirm_upload_boundary(&mut authorized, &delayed));
        assert_eq!(authorized.cursor, Some(dt("2026-10-24T00:00:00Z")));
    }

    /// v1 撤销后重新同意与同账号重开都会留下 `enabled = true`、v1
    /// consent、无原因的抑制状态,盘上字段无法区分。隐私优先:这个模糊
    /// 形状必须按撤销隔离,不得开放 30 天回填。
    #[test]
    fn state_legacy_v1_enabled_reasonless_reconsent_keeps_revoked_isolation() {
        let mut s = enabled_state("user-a");
        s.enabled = true;
        s.revoked = false;
        s.consent_version = Some(LEGACY_V1_CONSENT_VERSION.to_string());
        s.backfill_suppressed = true;
        s.backfill_suppression_reason = None;
        s.backfill_done = true;

        let consent_at = dt("2026-10-25T08:20:00Z");
        enable_after_consent(&mut s, "user-a", consent_at, UploadBucketSize::Hour);

        assert!(s.backfill_suppressed, "legacy 模糊形状必须保持回填抑制");
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::Revoked)
        );
        assert!(s.backfill_done, "legacy 模糊形状不得重新开放 /backfill");
        assert_eq!(s.events_not_before, Some(consent_at));
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:30:00Z");
        assert_eq!(next_window(&s, &cov, consent_at).backfill, None);

        disable_toggle(&mut s, dt("2026-10-25T09:20:00Z"), UploadBucketSize::Hour);
        enable_after_consent(
            &mut s,
            "user-a",
            dt("2026-10-25T10:20:00Z"),
            UploadBucketSize::Hour,
        );
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::Revoked),
            "后续开关循环不得把 legacy 模糊形状降级成同账号重开"
        );
        assert!(s.backfill_suppressed && s.backfill_done);
    }

    /// 本版首次触达 `enabled = true` + v1 的 legacy 模糊形状时,必须在
    /// 关开关当下定格撤销隔离,不能先降级成同账号开关形状再开放回填。
    #[test]
    fn state_legacy_v1_enabled_reasonless_toggle_is_pinned_to_revoked() {
        let mut s = enabled_state("user-a");
        s.consent_version = Some(LEGACY_V1_CONSENT_VERSION.to_string());
        s.backfill_suppressed = true;
        s.backfill_suppression_reason = None;
        s.backfill_done = true;

        disable_toggle(&mut s, dt("2026-10-25T09:20:00Z"), UploadBucketSize::Hour);
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::Revoked)
        );

        let consent_at = dt("2026-10-25T10:20:00Z");
        enable_after_consent(&mut s, "user-a", consent_at, UploadBucketSize::Hour);
        assert!(s.backfill_suppressed && s.backfill_done);
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T10:30:00Z");
        assert_eq!(next_window(&s, &cov, consent_at).backfill, None);
    }

    /// v3.2.2 账号切换后在 v3.2.3 重新同意,会把 consent 升级为 v2 而
    /// 保留「抑制闩置位 + 无原因」。本版首次关开关时必须直接定格
    /// `AccountChange`,不能先降级成同账号开关形状再开放回填。
    #[test]
    fn state_legacy_v2_reasonless_suppression_is_pinned_to_account_change() {
        let mut s = enabled_state("user-b");
        s.backfill_suppressed = true;
        s.backfill_suppression_reason = None;
        s.consent_version = Some(USAGE_UPLOAD_CONSENT_VERSION.to_string());

        disable_toggle(&mut s, dt("2026-10-25T09:20:00Z"), UploadBucketSize::Hour);
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::AccountChange)
        );

        let consent_at = dt("2026-10-25T10:20:00Z");
        enable_after_consent(&mut s, "user-b", consent_at, UploadBucketSize::Hour);
        assert!(s.backfill_suppressed && s.backfill_done);
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::AccountChange)
        );
        assert_eq!(s.events_not_before, Some(consent_at));
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T10:30:00Z");
        assert_eq!(next_window(&s, &cov, consent_at).backfill, None);
    }

    /// 旧版**无原因**的撤销态(`revoked = true` + `backfill_suppressed =
    /// true` + `reason = None`)重新授权 ⇒ 走「撤销后重新同意 = 新设备 id
    /// + 身份隔离」,**必须显式写回 `revoked` 原因**。
    ///
    /// 否则原因一直是「无原因」⇒ 随后的「关开关」(`disable_toggle`)会把
    /// 它覆写成 `toggle_off` ⇒ 再「重开」时被误判成**同账号重开** ⇒
    /// 解除抑制 + 重置回填标记 ⇒ 30 天回填把**撤销前**的历史重新拖上云
    /// (撤销隔离被复活)。
    #[test]
    fn state_legacy_reasonless_revoked_reconsent_keeps_revoked_isolation() {
        let mut s = enabled_state("user-a");
        // 旧版形状:撤销过、抑制闩置位,但**没有原因**。
        s.revoked = true;
        s.enabled = false;
        s.consent_version = None;
        s.backfill_suppressed = true;
        s.backfill_suppression_reason = None;

        // ① 重新同意 ⇒ 撤销后重新同意分支(新设备 id + 隔离重定基)。
        let consent_at = dt("2026-10-25T08:20:00Z");
        enable_after_consent(&mut s, "user-a", consent_at, UploadBucketSize::Hour);
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::Revoked),
            "撤销后重新同意必须显式写回 revoked 原因(旧版无原因状态要补齐)"
        );
        assert_eq!(
            s.events_not_before,
            Some(consent_at),
            "事件下界 = 授权当下(撤销前的历史不外传)"
        );

        // ② 关开关 ⇒ 身份隔离原因**不得**被覆写成 toggle_off。
        disable_toggle(&mut s, dt("2026-10-25T09:20:00Z"), UploadBucketSize::Hour);
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::Revoked),
            "关开关不得把撤销原因覆写成 toggle_off"
        );
        assert_eq!(
            s.events_not_before,
            Some(consent_at),
            "关开关不得清除事件下界"
        );

        // ③ 再重开 ⇒ 仍是身份隔离(不回填 30 天历史)。
        let reopen_at = dt("2026-10-25T10:20:00Z");
        enable_after_consent(&mut s, "user-a", reopen_at, UploadBucketSize::Hour);
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::Revoked),
            "重开后仍是撤销隔离(不得被当成同账号重开)"
        );
        assert!(s.backfill_suppressed, "撤销隔离必须保持");
        assert!(
            s.backfill_done,
            "撤销隔离下不得重置回填标记(否则会走 /backfill)"
        );
        assert_eq!(
            s.events_not_before,
            Some(consent_at),
            "事件下界只保持或提前,不得被清除或抬高"
        );

        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T10:30:00Z");
        let w = next_window(&s, &cov, reopen_at);
        assert_eq!(w.backfill, None, "撤销隔离期间不得回填历史");
        assert!(
            w.from >= consent_at,
            "窗口下界不早于授权当下(撤销前的历史不外传): from={}",
            w.from
        );
    }

    /// 明确 ToggleOff 的关闭后重开 ⇒ 同样重新获得回填资格(关闭期间的
    /// 历史也进 30 天回填)。
    #[test]
    fn state_toggle_off_reconsent_regains_backfill() {
        let mut s = enabled_state("user-a");
        let closed_at = dt("2026-10-25T06:20:00Z");
        disable_toggle(&mut s, closed_at, UploadBucketSize::Hour);
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::ToggleOff)
        );

        let now = dt("2026-10-25T08:20:00Z");
        enable_after_consent(&mut s, "user-a", now, UploadBucketSize::Hour);

        assert!(!s.backfill_suppressed, "同账号重开解除回填抑制");
        assert_eq!(s.backfill_suppression_reason, None);
        assert!(!s.backfill_done, "重置回填标记");
        assert_eq!(s.events_not_before, None);
        assert_eq!(s.cursor, Some(dt("2026-10-25T08:00:00Z")));

        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:30:00Z");
        let w = next_window(&s, &cov, now);
        assert_eq!(w.backfill, Some(30), "重开后立即回填 30 天");
        assert!(
            w.from <= closed_at,
            "关闭期间的历史也在回填窗口内(from={})",
            w.from
        );
    }

    /// 连续开启、已正常完成回填的状态 ⇒ 重新 consent **不重复回填**。
    #[test]
    fn state_continuous_enabled_state_does_not_repeat_backfill() {
        let mut s = enabled_state("user-a");
        let now = dt("2026-10-25T08:20:00Z");
        enable_after_consent(&mut s, "user-a", now, UploadBucketSize::Hour);
        assert!(s.backfill_done, "连续开启的状态不得被重置(不重复回填)");
        assert!(!s.backfill_suppressed);
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:30:00Z");
        let w = next_window(&s, &cov, now);
        assert_eq!(w.backfill, None, "连续开启的状态不重复回填");
    }

    #[test]
    fn state_enabled_consent_update_preserves_authorized_boundary() {
        let mut s = enabled_state("user-a");
        s.consent_version = Some("old-consent".into());
        s.backfill_suppressed = true;
        s.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
        s.events_not_before = Some(dt("2026-10-25T08:20:00Z"));
        s.event_exclusions_captured = true;
        s.cursor = Some(dt("2026-10-25T09:00:00Z"));
        s.event_exclusions.insert(
            "events-2026-10-25.jsonl".into(),
            vec![kaya_core::usage_stats::EventByteRange {
                start: 0,
                end: 100,
                file_id: Some("file-a".into()),
            }],
        );
        let expected = s.event_exclusions.clone();
        let offsets = BTreeMap::from([(
            "events-2026-10-25.jsonl".into(),
            kaya_core::usage_stats::EventFileWatermark {
                file_id: "file-a".into(),
                offset: 500,
            },
        )]);

        enable_after_consent_with_coverage(
            &mut s,
            "user-a",
            dt("2026-10-25T10:20:00Z"),
            UploadBucketSize::Hour,
            Some(coverage_fixture(
                UploadBucketSize::Hour,
                90,
                "2026-10-25T10:20:00Z",
            )),
            &offsets,
        );

        assert_eq!(s.events_not_before, Some(dt("2026-10-25T08:20:00Z")));
        assert_eq!(s.cursor, Some(dt("2026-10-25T09:00:00Z")));
        assert_eq!(s.event_exclusions, expected);
        assert_eq!(
            s.consent_version.as_deref(),
            Some(USAGE_UPLOAD_CONSENT_VERSION)
        );
    }

    /// 关开关**不得覆盖身份隔离原因**(换账号 / 撤销)—— 否则重新授权会
    /// 回填 30 天,把旧身份的历史拖上云。
    #[test]
    fn state_disable_toggle_keeps_identity_isolation_reason() {
        let mut s = enabled_state("user-a");
        disable_for_account_change(
            &mut s,
            "user-b",
            dt("2026-10-25T06:20:00Z"),
            UploadBucketSize::Hour,
        );
        disable_toggle(&mut s, dt("2026-10-25T07:20:00Z"), UploadBucketSize::Hour);
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::AccountChange),
            "身份隔离原因不得被 ToggleOff 覆盖"
        );

        let mut s = enabled_state("user-a");
        disable_for_revoke(&mut s);
        disable_toggle(&mut s, dt("2026-10-25T07:20:00Z"), UploadBucketSize::Hour);
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::Revoked),
            "撤销原因不得被 ToggleOff 覆盖"
        );
    }

    /// 身份隔离后的重新授权从下一完整桶开始，边界桶不以半截累计值覆盖旧桶。
    #[test]
    fn state_reconsent_window_starts_at_next_complete_bucket() {
        let mut s = enabled_state("user-a");
        disable_for_account_change(
            &mut s,
            "user-b",
            dt("2026-10-25T06:20:00Z"),
            UploadBucketSize::Hour,
        );
        let now = dt("2026-10-25T08:20:00Z");
        enable_after_consent(&mut s, "user-b", now, UploadBucketSize::Hour);

        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:30:00Z");
        let w = next_window(&s, &cov, now);
        assert_eq!(w.backfill, None, "身份隔离态不得回填");
        assert_eq!(w.from, dt("2026-10-25T09:00:00Z"));
        assert!(w.from > w.to, "边界桶尚未结束时保持空窗");
    }

    #[test]
    fn state_identity_reopen_before_boundary_keeps_next_bucket() {
        let mut s = enabled_state("user-a");
        disable_for_account_change(
            &mut s,
            "user-b",
            dt("2026-10-25T06:20:00Z"),
            UploadBucketSize::Hour,
        );
        enable_after_consent(
            &mut s,
            "user-b",
            dt("2026-10-25T08:20:00Z"),
            UploadBucketSize::Hour,
        );
        // 首个 coverage 已确定 09:00，但边界尚未到达。
        s.device_boundary_pending = false;
        s.cursor = Some(dt("2026-10-25T09:00:00Z"));
        disable_toggle(&mut s, dt("2026-10-25T08:30:00Z"), UploadBucketSize::Hour);
        enable_after_consent(
            &mut s,
            "user-b",
            dt("2026-10-25T08:40:00Z"),
            UploadBucketSize::Hour,
        );
        assert_eq!(s.cursor, Some(dt("2026-10-25T09:00:00Z")));
        assert_eq!(s.events_not_before, Some(dt("2026-10-25T08:20:00Z")));
    }

    /// 跨下一整点后,事件下界**仍然保留** ⇒ 旧事件不会回流(身份隔离)。
    #[test]
    fn state_reconsent_events_floor_survives_next_bucket_boundary() {
        let mut s = enabled_state("user-a");
        disable_for_account_change(
            &mut s,
            "user-b",
            dt("2026-10-25T06:20:00Z"),
            UploadBucketSize::Hour,
        );
        let now = dt("2026-10-25T08:20:00Z");
        enable_after_consent(&mut s, "user-b", now, UploadBucketSize::Hour);

        // 下一整点之后:游标与事件下界共同阻止旧事件回流。
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T09:10:00Z");
        let w = next_window(&s, &cov, dt("2026-10-25T09:10:00Z"));
        assert_eq!(w.from, dt("2026-10-25T09:00:00Z"));
        assert_eq!(w.to, dt("2026-10-25T09:10:00Z"));
    }

    /// 换账号 → 重新授权:旧账号区间的事件不得进窗口(身份隔离)。
    #[test]
    fn state_account_change_then_reconsent_excludes_old_account_period() {
        let mut s = enabled_state("user-a");
        let switched_at = dt("2026-10-25T06:20:00Z");
        disable_for_account_change(&mut s, "user-b", switched_at, UploadBucketSize::Hour);

        let now = dt("2026-10-25T08:20:00Z");
        enable_after_consent(&mut s, "user-b", now, UploadBucketSize::Hour);
        assert_eq!(s.events_not_before, Some(now), "记下重新授权时刻");
        assert_eq!(s.cursor, Some(dt("2026-10-25T09:00:00Z")));
        assert_eq!(s.device_id, "d_aaaa1111", "账号切换不改变设备 id");
        assert!(
            s.backfill_suppressed,
            "换账号后保持回填抑制(不回填旧账号历史)"
        );
        assert_eq!(
            s.backfill_suppression_reason,
            Some(BackfillSuppressionReason::AccountChange)
        );

        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:30:00Z");
        let w = next_window(&s, &cov, now);
        assert_eq!(w.backfill, None, "换账号后不得回填");
        assert_eq!(w.from, dt("2026-10-25T09:00:00Z"));
        assert!(w.from > w.to, "边界桶不上传半截累计值");
    }

    /// 撤销后重新同意:新设备 id + 事件下界(撤销前的历史永不外传)。
    #[test]
    fn state_revoke_then_reconsent_records_events_floor() {
        let mut s = enabled_state("user-a");
        disable_for_revoke(&mut s);
        let old = s.device_id.clone();

        let now = dt("2026-10-25T08:20:00Z");
        enable_after_consent(&mut s, "user-a", now, UploadBucketSize::Hour);
        assert_ne!(s.device_id, old, "撤销后重新同意必须换新设备 id");
        assert_eq!(
            s.cursor,
            Some(dt("2026-10-25T08:00:00Z")),
            "重新同意后游标重定到当前桶起点"
        );
        assert_eq!(s.events_not_before, Some(now), "撤销前的历史被排除");
    }

    /// 旧状态文件(没有 `events_not_before` 键)照常读入(缺省 None)。
    #[test]
    fn state_old_state_file_without_events_not_before_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upload.json");
        std::fs::write(
            &path,
            br#"{"version":1,"device_id":"d_aaaa1111","enabled":true,"account_id":"user-a",
                 "consent_version":"kaya-usage-upload-v2","cursor":null,"backfill_done":true,
                 "bucket_size":"hour","revoked":false,"provider_keys":{}}"#,
        )
        .unwrap();
        let s = load_state(&path).unwrap();
        assert_eq!(
            s.events_not_before, None,
            "旧状态文件缺事件下界(行为与本字段引入前一致)"
        );
    }

    /// 状态 DTO **不**增加字段(事件下界是本机实现细节,不上前端)。
    #[test]
    fn status_dto_has_no_events_not_before_field() {
        let status = UsageUploadStatus::default();
        let value = serde_json::to_value(&status).unwrap();
        let obj = value.as_object().unwrap();
        assert!(
            !obj.contains_key("events_not_before"),
            "状态 DTO 不得暴露事件下界: {obj:?}"
        );
    }

    // ── 账号观察基线(C1:首次 consent 之前的换账号)──────────────────────

    /// I2:token 失败的**类别**必须被保留(网络 ⇒ 可重试;会话失效 ⇒ 等
    /// 登录代际;其它 ⇒ 永久),且**不外泄上游原文**。
    #[test]
    fn token_failures_keep_their_category_without_leaking_upstream_text() {
        use crate::auth_tauri::ChatTokenErrorKind;
        assert_eq!(
            classify_token_failure(ChatTokenErrorKind::Network),
            UploadError::Network,
            "网络失败必须进退避阶梯(可重试)"
        );
        assert_eq!(
            classify_token_failure(ChatTokenErrorKind::Unauthorized),
            UploadError::Unauthorized,
            "会话失效必须等登录代际变化"
        );
        assert_eq!(
            classify_token_failure(ChatTokenErrorKind::Permanent),
            UploadError::Permanent("usage_upload_token_unavailable"),
            "其它本地永久错误才是永久错误"
        );
    }

    /// 首次观察只建立账号基线,保留首次同意的 30 天回填。
    #[test]
    fn state_observe_first_time_keeps_backfill_possible() {
        let mut s = PersistedUploadState::disabled_default();
        let now = dt("2026-10-25T08:20:00Z");
        assert!(
            observe_account(&mut s, "user-a", now, UploadBucketSize::Hour),
            "首次观察必须建立基线"
        );
        assert_eq!(s.account_id.as_deref(), Some("user-a"));
        assert!(!s.backfill_suppressed);
        assert!(!s.backfill_done);
        assert!(s.cursor.is_none(), "首次观察不得推进游标");
    }

    /// 关闭态换账号 ⇒ 一样要截断历史(否则新账号首次同意会回填旧账号
    /// 的历史)。
    #[test]
    fn state_observe_account_change_cuts_history_even_when_disabled() {
        let mut s = PersistedUploadState::disabled_default();
        let now = dt("2026-10-25T08:20:00Z");
        observe_account(&mut s, "user-a", now, UploadBucketSize::Hour);
        s.enabled = false;
        s.consent_version = Some(USAGE_UPLOAD_CONSENT_VERSION.into());
        assert!(observe_account(
            &mut s,
            "user-b",
            now,
            UploadBucketSize::Hour
        ));
        assert_eq!(s.account_id.as_deref(), Some("user-b"));
        assert!(!s.enabled, "换账号后停上传");
        assert!(s.consent_version.is_none(), "换账号后要重新同意");
        assert!(s.backfill_suppressed);
        assert!(s.backfill_done);
        assert_eq!(s.cursor, Some(UploadBucketSize::Hour.ceil(now)));
    }

    #[test]
    fn state_backfill_suppression_survives_successful_sync() {
        let mut s = enabled_state("user-a");
        disable_toggle(&mut s, dt("2026-10-25T08:20:00Z"), UploadBucketSize::Hour);
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T09:20:00Z");
        mark_sync_succeeded(&mut s, &cov, false);
        assert!(
            s.backfill_suppressed,
            "成功同步不得清除抑制闩(解除只发生在重新授权时)"
        );
        // 之后即便再换粒度也不回填(**尚未重新授权**时)。
        let cov2 = coverage_fixture(UploadBucketSize::Day, 90, "2026-10-25T10:20:00Z");
        let w = next_window(&s, &cov2, dt("2026-10-25T10:20:00Z"));
        assert_eq!(w.backfill, None);
    }

    #[test]
    fn state_consent_gate_requires_current_consent_and_not_revoked() {
        let mut s = enabled_state("user-a");
        assert!(consent_is_current(&s));
        s.consent_version = Some("kaya-usage-upload-v0".into());
        assert!(!consent_is_current(&s), "旧口径同意不得上传");
        s.consent_version = Some(USAGE_UPLOAD_CONSENT_VERSION.into());
        s.revoked = true;
        assert!(!consent_is_current(&s), "撤销后不得上传");
        s.revoked = false;
        s.enabled = false;
        assert!(!consent_is_current(&s), "未开启不得上传");
    }

    // ── 窗口计算 ──────────────────────────────────────────────────────────

    #[test]
    fn state_first_consent_backfills_from_retention_window() {
        let mut s = enabled_state("user-a");
        s.backfill_done = false; // 首次同意,还没跑过回填
        s.cursor = None;
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:20:00Z");
        let w = next_window(&s, &cov, dt("2026-10-25T08:20:00Z"));
        assert_eq!(w.backfill, Some(30), "回填天数上限 30");
        assert_eq!(w.from, dt("2026-09-25T08:00:00Z"));
        assert_eq!(w.to, dt("2026-10-25T08:20:00Z"));
    }

    #[test]
    fn state_backfill_days_is_min_of_30_and_retention() {
        let s = PersistedUploadState::disabled_default();
        // 期望起点 = max(回填起点取整, 保留边界的数学 ceiling)。
        // retention ≤ 30 时回填起点**就是**保留边界 ⇒ 取 ceiling(那一桶
        // 的 bucket_start 早于边界 ⇒ 服务端按 `too_old` 整批拒收)。
        for (retention, expect_days, expect_from) in [
            (90u32, 30u32, "2026-09-25T00:00:00Z"),
            (30, 30, "2026-09-26T00:00:00Z"),
            (7, 7, "2026-10-19T00:00:00Z"),
        ] {
            let cov = coverage_fixture(UploadBucketSize::Day, retention, "2026-10-25T08:20:00Z");
            let w = next_window(&s, &cov, dt("2026-10-25T08:20:00Z"));
            assert_eq!(w.backfill, Some(expect_days), "retention={retention}");
            assert_eq!(w.from, dt(expect_from), "retention={retention}");
        }
    }

    #[test]
    fn minor_window_lower_bound_source_matrix() {
        let now = dt("2026-10-25T08:20:00Z");
        let coverage = coverage_fixture(UploadBucketSize::Hour, 1, "2026-10-25T08:20:00Z");
        // cursor / retention ceiling / event boundary 各自成为有效下界。
        for (cursor, event, expected) in [
            ("2026-10-25T07:00:00Z", None, "2026-10-25T07:00:00Z"),
            ("2026-10-20T00:00:00Z", None, "2026-10-24T09:00:00Z"),
            (
                "2026-10-25T07:00:00Z",
                Some("2026-10-25T08:10:00Z"),
                "2026-10-25T08:10:00Z",
            ),
            (
                "2026-10-25T09:00:00Z",
                Some("2026-10-25T08:10:00Z"),
                "2026-10-25T09:00:00Z",
            ),
            (
                "2026-10-25T07:00:00Z",
                Some("2026-10-25T09:10:00Z"),
                "2026-10-25T09:10:00Z",
            ),
        ] {
            let mut state = enabled_state("user-a");
            state.backfill_done = true;
            state.bucket_size = Some(UploadBucketSize::Hour);
            state.cursor = Some(dt(cursor));
            state.events_not_before = event.map(dt);
            let window = next_window(&state, &coverage, now);
            assert_eq!(window.from, dt(expected));
            assert_eq!(window.to, now);
        }
    }

    #[test]
    fn state_subsequent_window_starts_at_persisted_cursor() {
        let s = enabled_state("user-a");
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T09:20:00Z");
        let w = next_window(&s, &cov, dt("2026-10-25T09:20:00Z"));
        assert_eq!(w.from, dt("2026-10-25T08:00:00Z"));
        assert_eq!(w.to, dt("2026-10-25T09:20:00Z"));
        assert_eq!(w.backfill, None, "后续同步不回填");
    }

    #[test]
    fn state_bucket_size_change_reruns_backfill() {
        let mut s = enabled_state("user-a");
        s.bucket_size = Some(UploadBucketSize::Hour);
        let cov = coverage_fixture(UploadBucketSize::Day, 90, "2026-10-25T09:20:00Z");
        let w = next_window(&s, &cov, dt("2026-10-25T09:20:00Z"));
        assert_eq!(w.backfill, Some(30), "换粒度必须重跑首次回填");
        assert_eq!(w.from, dt("2026-09-25T00:00:00Z"), "按新粒度取桶边界");
        assert_eq!(w.to, dt("2026-10-25T09:20:00Z"));
    }

    #[test]
    fn state_cursor_beyond_retention_is_clamped() {
        let mut s = enabled_state("user-a");
        s.cursor = Some(dt("2026-01-01T00:00:00Z"));
        let cov = coverage_fixture(UploadBucketSize::Hour, 30, "2026-10-25T09:20:00Z");
        let w = next_window(&s, &cov, dt("2026-10-25T09:20:00Z"));
        // 保留边界 = server_now - 30d = 2026-09-25T09:20(分数秒,不对齐桶
        // 边界)⇒ 最早可发桶的起点 = 数学 ceiling = 2026-09-25T10:00。
        // 取 09:00 那一桶会因 `bucket_start`(09:00)早于保留边界(09:20)
        // 被服务端按 `too_old` 整批拒收 ⇒ 客户端永久卡在同一批。
        assert_eq!(
            w.from,
            dt("2026-09-25T10:00:00Z"),
            "游标超出保留期 → 钳到保留边界(ceiling)"
        );
        assert_eq!(w.backfill, None);
    }

    /// fix round 1 / I-3:分数秒的 server_time 下,最早桶不得早于保留
    /// 边界(否则服务端 `too_old` 整批拒收 ⇒ 永久循环)。
    #[test]
    fn state_fractional_server_time_ceil_retention_boundary() {
        let mut s = enabled_state("user-a");
        s.cursor = Some(dt("2026-01-01T00:00:00Z"));
        // 边界 2026-09-25T08:30 → ceiling → 2026-09-25T09:00。
        let cov = coverage_fixture(UploadBucketSize::Hour, 30, "2026-10-25T08:30:00Z");
        let w = next_window(&s, &cov, dt("2026-10-25T08:30:00Z"));
        assert_eq!(w.from, dt("2026-09-25T09:00:00Z"));
        assert!(
            w.from > dt("2026-09-25T08:30:00Z"),
            "最早桶必须晚于保留边界本身(否则 too_old)"
        );
    }

    /// fix round 1 / I-3:对齐点不得额外丢一整个桶。
    #[test]
    fn state_aligned_server_time_keeps_boundary_bucket() {
        let mut s = enabled_state("user-a");
        s.cursor = Some(dt("2026-01-01T00:00:00Z"));
        // 边界 2026-09-25T08:00 已对齐 ⇒ ceiling 返回自身(不是 09:00)。
        let cov = coverage_fixture(UploadBucketSize::Hour, 30, "2026-10-25T08:00:00Z");
        let w = next_window(&s, &cov, dt("2026-10-25T08:00:00Z"));
        assert_eq!(
            w.from,
            dt("2026-09-25T08:00:00Z"),
            "对齐点不得额外丢一整个桶"
        );
    }

    /// fix round 1 / I-3:回填分支同样不得让首桶早于保留边界。
    #[test]
    fn state_backfill_window_first_bucket_not_before_retention_boundary() {
        // 全新状态 ⇒ 走回填分支;边界 = server_now - 30d(分数秒)。
        let s = PersistedUploadState::disabled_default();
        let cov = coverage_fixture(UploadBucketSize::Hour, 30, "2026-10-25T08:30:00Z");
        let w = next_window(&s, &cov, dt("2026-10-25T08:30:00Z"));
        assert_eq!(w.backfill, Some(30));
        assert_eq!(
            w.from,
            dt("2026-09-25T09:00:00Z"),
            "回填首桶 = 保留边界的 ceiling(不早于边界)"
        );
        // 对齐点:回填首桶 = 边界本身。
        let cov2 = coverage_fixture(UploadBucketSize::Hour, 30, "2026-10-25T08:00:00Z");
        let w2 = next_window(&s, &cov2, dt("2026-10-25T08:00:00Z"));
        assert_eq!(w2.from, dt("2026-09-25T08:00:00Z"));
    }

    #[test]
    fn state_account_switch_resumes_from_next_bucket_only() {
        let mut s = enabled_state("user-a");
        disable_for_account_change(
            &mut s,
            "user-b",
            dt("2026-10-25T08:20:00Z"),
            UploadBucketSize::Hour,
        );
        assert_eq!(s.consent_version, None, "换账号后旧同意作废");
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:30:00Z");
        let w = next_window(&s, &cov, dt("2026-10-25T08:30:00Z"));
        assert_eq!(w.backfill, None, "重新同意后只走 batch");
        assert_eq!(
            w.from,
            dt("2026-10-25T09:00:00Z"),
            "尚未重新授权前只传下一桶"
        );
        assert!(w.from > w.to, "窗口在下一桶之前 → 空窗,不补传关闭期间事件");
    }

    #[test]
    fn state_empty_result_still_advances_cursor() {
        let mut s = enabled_state("user-a");
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T09:20:00Z");
        // 本轮聚合出 0 个桶(空目录):成功即推进游标,避免反复全扫。
        mark_sync_succeeded(&mut s, &cov, false);
        assert_eq!(s.cursor, Some(dt("2026-10-25T09:00:00Z")));
        assert!(s.backfill_done);
        assert_eq!(s.bucket_size, Some(UploadBucketSize::Hour));
    }

    #[test]
    fn state_cursor_never_moves_backwards() {
        let mut s = enabled_state("user-a");
        s.cursor = Some(dt("2026-10-25T09:00:00Z")); // 关闭/换账号留下的未来水位
        let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:30:00Z");
        mark_sync_succeeded(&mut s, &cov, false);
        assert_eq!(
            s.cursor,
            Some(dt("2026-10-25T09:00:00Z")),
            "游标不得回退(否则关闭期间事件会被补传)"
        );
    }

    #[test]
    fn state_cursor_is_rebased_on_bucket_size_change() {
        let mut s = enabled_state("user-a");
        s.bucket_size = Some(UploadBucketSize::Hour);
        let cov = coverage_fixture(UploadBucketSize::Day, 90, "2026-10-25T09:20:00Z");
        mark_sync_succeeded(&mut s, &cov, false);
        assert_eq!(
            s.cursor,
            Some(dt("2026-10-25T00:00:00Z")),
            "换粒度后游标按新粒度重定基(否则当天的 day 桶会残缺)"
        );
    }

    // ── 游标单调不减:关开关 / 换账号 / 撤销后重新同意 ──────────────────
    //
    // 这三种转换都把游标推到「下一个桶边界」,但**不得回退**已有的更高
    // 水位(上一次关闭留下的未来水位)—— 回退会把关闭期间的事件补传。
    // 首次观察只建立账号基线,不改游标。

    #[test]
    fn state_disable_transitions_never_regress_cursor() {
        let later = dt("2026-10-25T12:00:00Z"); // 已有的更高水位
        let now = dt("2026-10-25T08:20:00Z"); // 本机时钟更早
        let size = UploadBucketSize::Hour;

        // ① 关开关(同账号)。
        let mut s = enabled_state("user-a");
        s.cursor = Some(later);
        disable_toggle(&mut s, now, size);
        assert_eq!(s.cursor, Some(later), "关开关不得把游标拉回");

        // ② 换账号。
        let mut s = enabled_state("user-a");
        s.cursor = Some(later);
        disable_for_account_change(&mut s, "user-b", now, size);
        assert_eq!(s.cursor, Some(later), "换账号不得把游标拉回");
        assert_eq!(s.account_id.as_deref(), Some("user-b"));

        // ③ 撤销后重新同意:**唯一允许游标回退的转换**(隔离重定基)。
        //    回退的正当性来自**事件下界**(授权当天下界)—— 隔离区间的
        //    事件仍不得外传,不是靠游标挡。
        let mut s = enabled_state("user-a");
        s.cursor = Some(later);
        reenable_after_revoke(&mut s, now, size);
        assert_eq!(
            s.cursor,
            Some(size.floor(now)),
            "撤销后重新同意:游标重定到当前桶起点(授权后的新数据立即可传)"
        );
        assert_eq!(
            s.events_not_before,
            Some(now),
            "隔离由事件下界承担(撤销前的历史不得外传)"
        );
        // 事件下界生效 ⇒ 窗口下界不得早于授权当下。
        let cov = coverage_fixture(size, 90, "2026-10-25T09:20:00Z");
        let w = next_window(&s, &cov, now);
        assert_eq!(w.from, now, "窗口下界 = 授权当下");
        assert!(w.from < w.to, "窗口不得为空(授权后的新数据要能立即传)");

        // ④ 首次观察只建立账号基线,不推进或回退游标。
        let mut s = enabled_state("user-a");
        s.account_id = None;
        s.cursor = Some(later);
        observe_account(&mut s, "user-a", now, size);
        assert_eq!(s.cursor, Some(later), "首次观察不得改变游标");
        assert!(!s.backfill_suppressed, "首次观察不直接决定回填资格");
    }

    #[test]
    fn state_disable_transitions_still_advance_cursor_when_it_is_behind() {
        // 游标**低于**下一桶边界时照常推进(不得因为单调性而卡住)。
        let now = dt("2026-10-25T08:20:00Z");
        let size = UploadBucketSize::Hour;
        let mut s = enabled_state("user-a");
        s.cursor = Some(dt("2026-10-25T08:00:00Z"));
        disable_toggle(&mut s, now, size);
        assert_eq!(s.cursor, Some(dt("2026-10-25T09:00:00Z")));
    }

    #[test]
    fn state_revoke_keeps_device_id_until_explicit_consent() {
        let mut s = enabled_state("user-a");
        let old = s.device_id.clone();
        disable_for_revoke(&mut s);
        assert_eq!(s.device_id, old, "撤销不自动换 id");
        assert!(!s.enabled && s.revoked);
        assert_eq!(s.consent_version, None, "撤销后同意作废");
    }

    // ── 状态文件 IO ───────────────────────────────────────────────────────

    #[test]
    fn state_missing_file_defaults_to_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upload.json");
        let s = load_state(&path).unwrap();
        assert!(!s.enabled, "缺文件 → 默认关闭");
        assert!(!s.backfill_done, "缺文件 → 首次同意要回填");
        assert!(!s.revoked);
        assert!(is_valid_device_id(&s.device_id));
    }

    #[test]
    fn state_corrupt_file_fails_closed_with_fixed_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upload.json");
        std::fs::write(&path, b"{not json at all").unwrap();
        let err = load_state(&path).unwrap_err();
        assert_eq!(err, UploadError::StateInvalid);
        assert_eq!(err.code(), "usage_upload_state_invalid");
    }

    /// 文件故障只针对指定路径的第N次真实操作；不存在全局failpoint。
    struct FaultMigrationIo {
        path: PathBuf,
        read_at: usize,
        mismatch: bool,
        write_at: usize,
        reads: std::cell::Cell<usize>,
        writes: std::cell::Cell<usize>,
    }
    impl FaultMigrationIo {
        fn new(path: &Path, read_at: usize, write_at: usize) -> Self {
            Self {
                path: path.to_owned(),
                read_at,
                mismatch: false,
                write_at,
                reads: 0.into(),
                writes: 0.into(),
            }
        }
    }
    impl MigrationIo for FaultMigrationIo {
        fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
            if path == self.path {
                self.reads.set(self.reads.get() + 1);
                if self.reads.get() == self.read_at {
                    if self.mismatch {
                        let mut bytes = NativeMigrationIo.read(path)?;
                        bytes.push(b' ');
                        return Ok(bytes);
                    }
                    return Err(std::io::Error::other("fixture readback"));
                }
            }
            NativeMigrationIo.read(path)
        }
        fn write_atomic(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
            if path == self.path {
                self.writes.set(self.writes.get() + 1);
                if self.writes.get() == self.write_at {
                    return Err(std::io::Error::other("fixture commit"));
                }
            }
            NativeMigrationIo.write_atomic(path, bytes)
        }
    }
    fn receipt_fixture(dir: &Path) -> (PathBuf, PathBuf, PathBuf, Vec<u8>) {
        let legacy = dir.join("upload.json");
        let cn = dir.join("upload-cn.json");
        let intl = dir.join("upload-intl.json");
        let mut value = serde_json::to_value(enabled_state("a")).unwrap();
        value["version"] = serde_json::json!(1);
        let bytes = serde_json::to_vec(&value).unwrap();
        std::fs::write(&legacy, &bytes).unwrap();
        (legacy, cn, intl, bytes)
    }

    #[test]
    fn minor_receipt_failure_retry_uses_same_source_and_actual_readback() {
        // Initial commit, initial readback, second payload read, verified commit/readback.
        for (read_at, write_at) in [(0, 1), (2, 0), (3, 0), (0, 2), (4, 0)] {
            for account in ["a", "b"] {
                let dir = tempfile::tempdir().unwrap();
                let (legacy, cn, intl, bytes) = receipt_fixture(dir.path());
                let io = FaultMigrationIo::new(&cn, read_at, write_at);
                assert!(migrate_legacy_state_with(&io, &legacy, &cn, account).is_err());
                assert_eq!(std::fs::read(&legacy).unwrap(), bytes);
                if cn.exists() {
                    assert!(!consent_is_current(&load_state(&cn).unwrap()));
                }
                migrate_legacy_state(&legacy, &cn, account).unwrap();
                assert!(load_state(&cn).unwrap().migration_receipt.unwrap().verified);
                assert!(
                    !try_retire_legacy_source(&legacy).unwrap(),
                    "单部署不能退休"
                );
                migrate_legacy_state(&legacy, &intl, "b").unwrap();
                assert!(try_retire_legacy_source(&legacy).unwrap());
                assert_eq!(std::fs::read(&legacy).unwrap(), RETIRED_SOURCE);
                assert!(!try_retire_legacy_source(&legacy).unwrap());
            }
        }
    }

    #[test]
    fn minor_receipt_mismatch_preserves_explicit_revoke_without_pending_hint() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("upload.json");
        let target = dir.path().join("upload-cn.json");
        let mut state = enabled_state("a");
        state.enabled = false;
        state.revoked = true;
        state.revocation_pending = false;
        state.revocation_floor = Some(dt("2026-10-25T08:10:00Z"));
        save_state(&legacy, &state).unwrap();
        migrate_legacy_state(&legacy, &target, "b").unwrap();
        let target = load_state(&target).unwrap();
        assert!(
            target.revocation_pending,
            "明确revoked不能因pending hint缺省而被跨账号映射丢掉"
        );
        assert_eq!(target.revocation_floor, state.revocation_floor);
    }

    #[test]
    fn minor_receipt_readback_bytes_must_match() {
        for at in [2, 4] {
            let dir = tempfile::tempdir().unwrap();
            let (legacy, cn, _, bytes) = receipt_fixture(dir.path());
            let mut io = FaultMigrationIo::new(&cn, at, 0);
            io.mismatch = true;
            assert_eq!(
                migrate_legacy_state_with(&io, &legacy, &cn, "a").unwrap_err(),
                UploadError::StateIo
            );
            assert_eq!(std::fs::read(&legacy).unwrap(), bytes);
            migrate_legacy_state(&legacy, &cn, "a").unwrap();
            assert!(load_state(&cn).unwrap().migration_receipt.unwrap().verified);
        }
    }

    #[test]
    fn minor_parallel_deployments_use_fixed_locks_and_retry() {
        let dir = tempfile::tempdir().unwrap();
        let (legacy, cn, intl, _) = receipt_fixture(dir.path());
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let handles: Vec<_> = [(cn, "a"), (intl, "b")]
                .into_iter()
                .map(|(target, account)| {
                    let legacy = &legacy;
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        for _ in 0..100 {
                            match with_migration_locks(
                                legacy,
                                &target.with_extension("lock"),
                                || migrate_legacy_state(legacy, &target, account),
                            ) {
                                Ok(_) => {
                                    let _ = try_retire_legacy_source(legacy);
                                    return;
                                }
                                Err(UploadError::Locked) => {
                                    std::thread::sleep(std::time::Duration::from_millis(1))
                                }
                                Err(e) => panic!("unexpected {e:?}"),
                            }
                        }
                        panic!("nonblocking retry did not progress");
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap();
            }
        });
        let _ = try_retire_legacy_source(&legacy).unwrap();
        assert_eq!(std::fs::read(&legacy).unwrap(), RETIRED_SOURCE);
        for dep in ["cn", "intl"] {
            let state = load_state(&dir.path().join(format!("upload-{dep}.json"))).unwrap();
            assert_eq!(state.migration_receipt.unwrap().deployment, dep);
        }
    }

    #[test]
    fn minor_receipt_never_promotes_existing_or_changed_source() {
        for target in [b"{bad".as_slice(), br#"{"version":999}"#.as_slice()] {
            let dir = tempfile::tempdir().unwrap();
            let (legacy, cn, _, bytes) = receipt_fixture(dir.path());
            std::fs::write(&cn, target).unwrap();
            assert!(migrate_legacy_state(&legacy, &cn, "a").is_err());
            assert!(try_retire_legacy_source(&legacy).is_err());
            assert_eq!(std::fs::read(&legacy).unwrap(), bytes);
        }
        let dir = tempfile::tempdir().unwrap();
        let (legacy, cn, intl, bytes) = receipt_fixture(dir.path());
        save_state(&cn, &PersistedUploadState::disabled_default()).unwrap();
        assert!(!migrate_legacy_state(&legacy, &cn, "a").unwrap());
        migrate_legacy_state(&legacy, &intl, "b").unwrap();
        assert!(!try_retire_legacy_source(&legacy).unwrap());
        assert!(load_state(&cn).unwrap().migration_receipt.is_none());
        assert_eq!(std::fs::read(&legacy).unwrap(), bytes);

        std::fs::remove_file(&cn).unwrap();
        let io = FaultMigrationIo::new(&cn, 2, 0);
        assert!(migrate_legacy_state_with(&io, &legacy, &cn, "a").is_err());
        let mut changed = bytes.clone();
        changed.push(b' ');
        std::fs::write(&legacy, &changed).unwrap();
        assert_eq!(
            migrate_legacy_state(&legacy, &cn, "a").unwrap_err(),
            UploadError::StateInvalid
        );
        assert!(!try_retire_legacy_source(&legacy).unwrap());
        assert_eq!(std::fs::read(&legacy).unwrap(), changed);
        // Even two verified receipts of different source revisions cannot retire.
        std::fs::remove_file(&cn).unwrap();
        migrate_legacy_state(&legacy, &cn, "a").unwrap();
        assert!(!try_retire_legacy_source(&legacy).unwrap());
    }

    #[test]
    fn minor_receipt_pending_payload_tamper_cannot_resume() {
        let dir = tempfile::tempdir().unwrap();
        let (legacy, cn, _, bytes) = receipt_fixture(dir.path());
        assert!(
            migrate_legacy_state_with(&FaultMigrationIo::new(&cn, 2, 0), &legacy, &cn, "b")
                .is_err()
        );
        let mut pending = load_state(&cn).unwrap();
        pending.events_not_before = Some(dt("2026-10-25T08:10:00Z"));
        // Even matching payload digest cannot justify a mapping different from source.
        pending.migration_receipt.as_mut().unwrap().target_digest =
            migration_payload_digest(&pending).unwrap();
        save_state(&cn, &pending).unwrap();
        assert_eq!(
            migrate_legacy_state(&legacy, &cn, "b").unwrap_err(),
            UploadError::StateInvalid
        );
        assert_eq!(std::fs::read(&legacy).unwrap(), bytes);
    }

    #[test]
    fn minor_retirement_locks_retry_failures_and_legacy_reader() {
        let dir = tempfile::tempdir().unwrap();
        let (legacy, cn, intl, bytes) = receipt_fixture(dir.path());
        migrate_legacy_state(&legacy, &cn, "a").unwrap();
        migrate_legacy_state(&legacy, &intl, "b").unwrap();
        for path in [
            legacy.with_extension("lock"),
            cn.with_extension("lock"),
            intl.with_extension("lock"),
        ] {
            let mut held = UploadFileLock::open(&path).unwrap();
            let guard = held.try_write().unwrap();
            assert_eq!(
                try_retire_legacy_source(&legacy).unwrap_err(),
                UploadError::Locked
            );
            assert_eq!(std::fs::read(&legacy).unwrap(), bytes);
            drop(guard);
        }
        assert!(
            try_retire_legacy_source_with(&FaultMigrationIo::new(&legacy, 0, 1), &legacy).is_err()
        );
        assert_eq!(std::fs::read(&legacy).unwrap(), bytes);
        // A committed tombstone with failed readback is uncertain to caller, then safely retryable.
        assert!(
            try_retire_legacy_source_with(&FaultMigrationIo::new(&legacy, 2, 0), &legacy).is_err()
        );
        assert_eq!(std::fs::read(&legacy).unwrap(), RETIRED_SOURCE);
        assert!(!try_retire_legacy_source(&legacy).unwrap());
        assert!(load_legacy_state(&legacy).unwrap().is_none());
        assert_eq!(
            load_state(&legacy).unwrap_err().code(),
            "usage_upload_state_unsupported"
        );
        // Old reader required the original state fields then version==1: tombstone fails closed.
        assert!(serde_json::from_slice::<PersistedUploadState>(RETIRED_SOURCE).is_err());
        std::fs::remove_file(&cn).unwrap();
        assert!(!migrate_legacy_state(&legacy, &cn, "a").unwrap());
        assert!(!cn.exists(), "无身份tombstone不恢复旧账号/设备");
    }

    #[test]
    fn minor_mutation_uses_legacy_then_target_nonblocking_order() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("upload.json");
        let target = dir.path().join("upload-cn.lock");
        let mut held = UploadFileLock::open(&target).unwrap();
        let guard = held.try_write().unwrap();
        assert_eq!(
            with_migration_locks(&legacy, &target, || Ok(())).unwrap_err(),
            UploadError::Locked
        );
        // Failure must release the earlier legacy lock, not leave migration deadlocked.
        let mut old = UploadFileLock::open(&legacy.with_extension("lock")).unwrap();
        let _old = old.try_write().unwrap();
        drop(guard);
        assert_eq!(
            with_migration_locks(&legacy, &target, || Ok(())).unwrap_err(),
            UploadError::Locked
        );
        let _target = held.try_write().unwrap();
    }

    #[test]
    fn state_future_version_has_fixed_upgrade_error() {
        assert_eq!(
            decode_state(br#"{"version":999}"#).unwrap_err().code(),
            "usage_upload_state_unsupported"
        );
    }

    #[test]
    fn state_current_version_without_epoch_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upload.json");
        std::fs::write(
            &path,
            br#"{"version":2,"device_id":"d_aaaa1111","enabled":true,"account_id":null,
                 "consent_version":null,"cursor":null,"backfill_done":true,
                 "bucket_size":null,"revoked":false,"provider_keys":{}}"#,
        )
        .unwrap();
        assert_eq!(load_state(&path).unwrap_err(), UploadError::StateInvalid);
    }

    #[test]
    fn state_unreadable_file_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upload.json");
        std::fs::create_dir(&path).unwrap(); // 读路径是目录 → 读错误
        assert_eq!(load_state(&path).unwrap_err(), UploadError::StateInvalid);
    }

    #[test]
    fn state_roundtrip_preserves_all_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upload.json");
        let mut s = enabled_state("user-a");
        s.device_boundary_pending = true;
        s.event_exclusions_captured = true;
        s.revocation_event_exclusions_captured = true;
        s.provider_keys
            .insert("p_aaaa1111".into(), "preset:deepseek".into());
        save_state(&path, &s).unwrap();
        let back = load_state(&path).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn state_file_contains_no_secret_or_provider_name_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upload.json");
        let mut s = enabled_state("user-a");
        s.provider_keys
            .insert("p_aaaa1111".into(), "preset:deepseek".into());
        save_state(&path, &s).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let obj = value.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "account_id",
                "backfill_done",
                "backfill_suppressed",
                "backfill_suppression_reason",
                "bucket_size",
                "consent_version",
                "cursor",
                "device_boundary_pending",
                "device_id",
                "enabled",
                "events_not_before",
                "evidence_epoch",
                "last_sync_at",
                "provider_keys",
                "revocation_floor",
                "revocation_pending",
                "revoked",
                "version",
            ]
        );
        let lower = raw.to_lowercase();
        for forbidden in [
            "token",
            "api_key",
            "base_url",
            "secret",
            "provider_name",
            "display_name",
            "preset_name",
        ] {
            assert!(
                !lower.contains(forbidden),
                "状态文件不得包含 {forbidden}: {raw}"
            );
        }
    }

    /// 状态 DTO 的 wire 形状锁死(2026-10-26 第三轮 review):前端
    /// `src/lib/usageUpload.ts` 与 e2e shim 按这组 snake_case 键消费,
    /// Rust 侧改名不会编译失败 ⇒ 需要这条 tripwire 兜住。
    #[test]
    fn status_dto_wire_keys_are_locked() {
        let value = serde_json::to_value(UsageUploadStatus::default()).unwrap();
        let obj = value.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "backfill_history_available",
                "backfill_pending",
                "backfill_suppression_reason",
                "bucket_size",
                "consent_required",
                "consent_scope",
                "consent_version",
                "device_id",
                "enabled",
                "history_not_before",
                "history_scope",
                "last_error",
                "last_result",
                "last_result_buckets",
                "last_result_reason",
                "last_sync_at",
                "paused_reason",
                "revoked",
                "syncing",
                "waiting_until",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn state_file_is_0600_and_dir_is_0700() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let usage = dir.path().join("usage");
        let path = usage.join("upload.json");
        save_state(&path, &enabled_state("user-a")).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "状态文件必须 0600");
        let dmode = std::fs::metadata(&usage).unwrap().permissions().mode() & 0o777;
        assert_eq!(dmode, 0o700, "用量目录必须 0700");
    }

    #[test]
    fn state_default_path_lives_under_kaya_usage_dir() {
        let _lock = crate::HOME_LOCK.lock();
        let home = HomeGuard::new();
        let usage = home.home().join(".kaya").join("usage");
        // 状态 / 锁**按部署分**(CN 与 Intl 两套云端与账号不得共用一份)。
        assert_eq!(
            state_path(crate::auth_region::Region::Cn).unwrap(),
            usage.join("upload-cn.json")
        );
        assert_eq!(
            state_path(crate::auth_region::Region::Intl).unwrap(),
            usage.join("upload-intl.json")
        );
        assert_eq!(
            lock_path(crate::auth_region::Region::Cn).unwrap(),
            usage.join("upload-cn.lock")
        );
        assert_eq!(
            lock_path(crate::auth_region::Region::Intl).unwrap(),
            usage.join("upload-intl.lock")
        );
        // 旧版共享文件只作迁移源。
        assert_eq!(
            legacy_state_path().unwrap(),
            usage.join("upload.json"),
            "旧版共享状态文件只作一次性迁移源"
        );
    }

    // ── device id ─────────────────────────────────────────────────────────

    #[test]
    fn state_device_id_shape_is_valid_and_unique() {
        let id = new_device_id();
        assert!(is_valid_device_id(&id), "{id}");
        assert!(id.starts_with("d_"));
        assert_eq!(id.len(), 2 + 16);
        assert!(id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'));
        assert_ne!(id, new_device_id(), "设备 id 必须每台设备唯一");
    }

    #[test]
    fn state_device_id_rejects_bad_shapes() {
        for bad in [
            "",
            "d_",
            "d_short",
            "d_AAAA1111",
            "x_aaaa1111",
            "d_aaaa-111",
        ] {
            assert!(!is_valid_device_id(bad), "{bad} 必须是非法形状");
        }
        assert!(is_valid_device_id("d_aaaa1111"));
        assert!(is_valid_device_id(&format!("d_{}", "a".repeat(32))));
        assert!(!is_valid_device_id(&format!("d_{}", "a".repeat(33))));
    }

    // ── 文件锁 ────────────────────────────────────────────────────────────

    #[test]
    fn lock_blocks_second_writer_until_guard_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upload.lock");
        let mut a = UploadFileLock::open(&path).unwrap();
        let guard = a.try_write().unwrap();
        let mut b = UploadFileLock::open(&path).unwrap();
        assert_eq!(b.try_write().unwrap_err(), UploadError::Locked);
        drop(guard);
        assert!(b.try_write().is_ok(), "guard drop 后必须能重新获取");
    }

    #[test]
    fn with_upload_lock_runs_body_and_reloads_state_inside_lock() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("upload.lock");
        let state_file = dir.path().join("upload.json");
        save_state(&state_file, &enabled_state("user-a")).unwrap();
        let seen = with_upload_lock(&lock, || load_state(&state_file)).unwrap();
        assert_eq!(seen.account_id.as_deref(), Some("user-a"));
    }

    // ── 共享夹具 ────────────────────────────────────────────────────────

    /// 固定 token provider:按调用顺序返回预置 token,并记录 force 参数。
    ///
    /// 预置 token 用尽后**重复最后一个**(模拟 token 缓存命中);预置为空
    /// 时报错。
    struct FakeTokens {
        tokens: Mutex<Vec<Result<String, UploadError>>>,
        idx: AtomicUsize,
        calls: Mutex<Vec<bool>>,
    }

    impl FakeTokens {
        fn new(tokens: &[&str]) -> Self {
            Self::scripted(
                tokens
                    .iter()
                    .map(|s| Ok(s.to_string()))
                    .collect::<Vec<Result<String, UploadError>>>(),
            )
        }

        /// 按脚本返回 token / 错误(用尽后重复最后一个)。
        ///
        /// 用来模拟「首次取 token 网络失败」「401 强制刷新时网络失败」
        /// 这类**带类别**的失败(I2:错误类别必须被保留,不能一律归
        /// 永久错误)。
        fn scripted(steps: Vec<Result<String, UploadError>>) -> Self {
            Self {
                tokens: Mutex::new(steps),
                idx: AtomicUsize::new(0),
                calls: Mutex::new(Vec::new()),
            }
        }

        /// 记录到的 force 参数序列(断言「401 只强制刷新一次」用)。
        fn calls(&self) -> Vec<bool> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl TokenProvider for FakeTokens {
        async fn token(&self, force: bool) -> Result<String, UploadError> {
            self.calls.lock().unwrap().push(force);
            let i = self.idx.fetch_add(1, Ordering::SeqCst);
            let toks = self.tokens.lock().unwrap();
            if toks.is_empty() {
                return Err(UploadError::Permanent("no_token"));
            }
            let last = toks.len() - 1;
            match &toks[i.min(last)] {
                Ok(token) => Ok(token.clone()),
                Err(err) => Err(*err),
            }
        }
    }

    /// 会话源:账号 id 按调用顺序返回(末尾值重复),可模拟「回合中途换账号」。
    struct FakeSession {
        accounts: Mutex<Vec<Option<String>>>,
        idx: AtomicUsize,
        /// 登录代际(401 后等它变化才自动重试)。
        epoch: std::sync::atomic::AtomicU64,
    }

    impl FakeSession {
        fn new(accounts: &[Option<&str>]) -> Self {
            Self {
                accounts: Mutex::new(accounts.iter().map(|a| a.map(|s| s.to_string())).collect()),
                idx: AtomicUsize::new(0),
                epoch: std::sync::atomic::AtomicU64::new(0),
            }
        }

        fn single(account: &str) -> Self {
            Self::new(&[Some(account)])
        }

        /// 模拟「登录态变化」(登录 / 登出都会 bump 代际)。
        fn set_epoch(&self, epoch: u64) {
            self.epoch.store(epoch, Ordering::SeqCst);
        }

        /// 模拟「换账号」(worker 的账号变化收敛用)。
        fn set_account(&self, account: Option<&str>) {
            let mut accounts = self.accounts.lock().unwrap();
            accounts.clear();
            accounts.push(account.map(|a| a.to_string()));
            self.idx.store(0, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl SessionSource for FakeSession {
        async fn account_id(&self) -> Option<String> {
            let i = self.idx.fetch_add(1, Ordering::SeqCst);
            let acc = self.accounts.lock().unwrap();
            if acc.is_empty() {
                return None;
            }
            let last = acc.len() - 1;
            acc.get(i).unwrap_or(&acc[last]).clone()
        }

        fn platform(&self) -> &'static str {
            "macos"
        }

        fn app_version(&self) -> String {
            "3.2.1".to_string()
        }

        fn login_epoch(&self) -> u64 {
            self.epoch.load(Ordering::SeqCst)
        }
    }

    /// 一个聚合桶 fixture(spec §3.2 字段全集)。
    fn one_bucket() -> UploadBucket {
        UploadBucket {
            bucket_start: "2026-10-20T01:00:00Z".into(),
            bucket_size: UploadBucketSize::Hour,
            source: "chat".into(),
            agent_key: "chat".into(),
            provider_key: "builtin".into(),
            model_key: "default".into(),
            prompt_tokens: 10,
            completion_tokens: 5,
            total_tokens: 15,
            requests: 1,
        }
    }

    /// wiremock:挂一个 JSON 响应(不限次数)。
    async fn expect_json(server: &MockServer, verb: &str, path: &str, body: serde_json::Value) {
        Mock::given(method(verb))
            .and(url_path(path))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// coverage 响应体(§4.5)。
    fn coverage_body(size: &str, retention_days: u32, server_time: &str) -> serde_json::Value {
        serde_json::json!({
            "code": 0,
            "data": {
                "bucket_size": size,
                "retention_days": retention_days,
                "export_max_rows": 500000,
                "server_time": server_time,
                "earliest_bucket": null,
                "latest_bucket": null,
                "devices": []
            },
            "message": "ok"
        })
    }

    /// ingest 响应体(§3.2)。
    fn ingest_body(accepted: u64, discarded: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "code": 0,
            "data": {"accepted": accepted, "updated": accepted, "discarded": discarded},
            "message": "ok"
        })
    }

    /// 抓到的请求(逐字段断言用)。
    #[derive(Clone, Debug)]
    struct CapturedRequest {
        method: String,
        path: String,
        auth: Option<String>,
        body: serde_json::Value,
    }

    async fn captured(server: &MockServer) -> Vec<CapturedRequest> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .map(|r| CapturedRequest {
                method: r.method.to_string(),
                path: r.url.path().to_string(),
                auth: r
                    .headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string()),
                body: serde_json::from_slice(&r.body).unwrap_or(serde_json::Value::Null),
            })
            .collect()
    }

    // ── HTTP 层(wiremock)─────────────────────────────────────────────────

    mod http {
        use super::*;
        use serde_json::json;
        use wiremock::matchers::{method, path as url_path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        struct AllowReplay;

        #[async_trait]
        impl ReplayGuard for AllowReplay {
            async fn check(&self) -> Result<(), UploadError> {
                Ok(())
            }
        }

        fn make_client(
            server: &MockServer,
            tokens: &[&str],
        ) -> (Arc<CloudClient>, Arc<FakeTokens>) {
            let ft = Arc::new(FakeTokens::new(tokens));
            let provider: Arc<dyn TokenProvider> = ft.clone();
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let client = CloudClient::new(&server.uri(), provider).unwrap();
            client.set_replay_guard(Arc::new(AllowReplay));
            (Arc::new(client), ft)
        }

        #[tokio::test]
        async fn http_register_and_ingest_use_contract_wire_shapes() {
            let server = MockServer::start().await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code": 0, "data": {}, "message": "ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                json!({"code":0,"data":{"accepted":1,"updated":1,"discarded":[]},"message":"ok"}),
            )
            .await;
            let (client, _tokens) = make_client(&server, &["test-jwt"]);
            let state = enabled_state("user-a");

            register_device(&client, "test-jwt", &state, "macos", "3.2.1")
                .await
                .unwrap();
            let batch = UploadBatch::new(&state.device_id, vec![one_bucket()], Some(30));
            let result = ingest(&client, "test-jwt", &batch).await.unwrap();
            assert_eq!(result.accepted, 1);
            assert_eq!(result.updated, 1);
            assert_eq!(result.discarded, 0);

            let reqs = captured(&server).await;
            assert_eq!(reqs.len(), 2);

            // 设备注册:只有 4 个字段,无 label / hostname。
            let reg = &reqs[0];
            assert_eq!(reg.method, "POST");
            assert_eq!(reg.path, "/user/devices");
            assert_eq!(reg.auth.as_deref(), Some("Bearer test-jwt"));
            assert_eq!(reg.body["device_id"], "d_aaaa1111");
            assert_eq!(reg.body["platform"], "macos");
            assert_eq!(reg.body["app_version"], "3.2.1");
            assert_eq!(reg.body["consent_version"], USAGE_UPLOAD_CONSENT_VERSION);
            assert!(reg.body.get("label").is_none(), "不得上传 label");
            assert!(reg.body.get("hostname").is_none(), "不得上传 hostname");
            assert!(reg.body.get("user_id").is_none(), "不得上传 user_id");

            // 回填批次:schema_version / backfill / max_days。
            let ing = &reqs[1];
            assert_eq!(ing.method, "POST");
            assert_eq!(ing.path, "/user/usage/tokens/backfill");
            assert_eq!(ing.auth.as_deref(), Some("Bearer test-jwt"));
            assert_eq!(ing.body["schema_version"], 1);
            assert_eq!(ing.body["device_id"], "d_aaaa1111");
            assert_eq!(ing.body["backfill"], true);
            assert_eq!(ing.body["max_days"], 30);
            assert_eq!(ing.body["buckets"][0]["bucket_size"], "hour");
            assert_eq!(
                ing.body["buckets"][0]["bucket_start"],
                "2026-10-20T01:00:00Z"
            );
            assert!(ing.body.get("user_id").is_none());
            assert!(ing.body.get("name").is_none());
            assert!(ing.body.get("base_url").is_none());
        }

        #[tokio::test]
        async fn http_coverage_parses_hour_and_day() {
            for (size, expect) in [
                ("hour", UploadBucketSize::Hour),
                ("day", UploadBucketSize::Day),
            ] {
                let server = MockServer::start().await;
                expect_json(
                    &server,
                    "GET",
                    "/user/usage/tokens/coverage",
                    coverage_body(size, 180, "2026-10-22T08:05:00Z"),
                )
                .await;
                let (client, _t) = make_client(&server, &["test-jwt"]);
                let cov = coverage(&client, "test-jwt").await.unwrap();
                assert_eq!(cov.bucket_size, expect);
                assert_eq!(cov.retention_days, 180);
                assert_eq!(cov.server_time, dt("2026-10-22T08:05:00Z"));

                let reqs = captured(&server).await;
                assert_eq!(reqs.len(), 1);
                assert_eq!(reqs[0].method, "GET");
                assert_eq!(reqs[0].path, "/user/usage/tokens/coverage");
                assert_eq!(reqs[0].auth.as_deref(), Some("Bearer test-jwt"));
            }
        }

        #[tokio::test]
        async fn http_401_refreshes_once_and_replays_same_body() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(
                    ResponseTemplate::new(401).set_body_json(
                        json!({"code":401,"error":"unauthorized","message":"expired"}),
                    ),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                json!({"code":0,"data":{"accepted":1,"updated":1,"discarded":[]},"message":"ok"}),
            )
            .await;
            let (client, tokens) = make_client(&server, &["fresh-jwt"]);
            let batch = UploadBatch::new("d_aaaa1111", vec![one_bucket()], None);
            let result = ingest(&client, "test-jwt", &batch).await.unwrap();
            assert_eq!(result.accepted, 1);

            let reqs = captured(&server).await;
            assert_eq!(reqs.len(), 2, "401 后只重放一次");
            assert_eq!(reqs[0].auth.as_deref(), Some("Bearer test-jwt"));
            assert_eq!(reqs[1].auth.as_deref(), Some("Bearer fresh-jwt"));
            assert_eq!(
                reqs[0].body["buckets"], reqs[1].body["buckets"],
                "重放必须用同一 body"
            );
            assert_eq!(
                reqs[0].body["batch_id"], reqs[1].body["batch_id"],
                "重放必须用同一 batch_id"
            );
            assert_eq!(tokens.calls(), vec![true], "只强制刷新一次");
        }

        #[tokio::test]
        async fn http_second_401_is_not_retried_again() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(
                    ResponseTemplate::new(401).set_body_json(
                        json!({"code":401,"error":"unauthorized","message":"expired"}),
                    ),
                )
                .mount(&server)
                .await;
            let (client, tokens) = make_client(&server, &["fresh-jwt"]);
            let batch = UploadBatch::new("d_aaaa1111", vec![one_bucket()], None);
            let err = ingest(&client, "test-jwt", &batch).await.unwrap_err();
            assert_eq!(err, UploadError::Unauthorized);
            let reqs = captured(&server).await;
            assert_eq!(reqs.len(), 2, "二次 401 不得再重试");
            assert_eq!(tokens.calls(), vec![true]);
        }

        #[tokio::test]
        async fn http_429_reads_retry_after_header() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(
                    ResponseTemplate::new(429)
                        .insert_header("Retry-After", "42")
                        .set_body_json(json!({"code":429,"error":"rate_limited","message":"slow"})),
                )
                .mount(&server)
                .await;
            let (client, _t) = make_client(&server, &["test-jwt"]);
            let batch = UploadBatch::new("d_aaaa1111", vec![one_bucket()], None);
            let err = ingest(&client, "test-jwt", &batch).await.unwrap_err();
            assert_eq!(err, UploadError::RetryAfter { seconds: 42 });
        }

        /// 服务端可控的 `Retry-After` 不得无上限:天文秒数会撑爆
        /// `Utc::now() + Duration::seconds(...)`(持锁期间溢出 panic ⇒
        /// 毒化互斥锁 ⇒ Drop 兜底二次 panic ⇒ 进程 abort);超上限一律
        /// 钳到 [`MAX_RETRY_AFTER_SECS`]。
        #[tokio::test]
        async fn http_429_retry_after_is_clamped_to_one_hour() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(
                    ResponseTemplate::new(429)
                        .insert_header("Retry-After", u64::MAX.to_string())
                        .set_body_json(json!({"code":429,"error":"rate_limited","message":"slow"})),
                )
                .mount(&server)
                .await;
            let (client, _t) = make_client(&server, &["test-jwt"]);
            let batch = UploadBatch::new("d_aaaa1111", vec![one_bucket()], None);
            let err = ingest(&client, "test-jwt", &batch).await.unwrap_err();
            assert_eq!(
                err,
                UploadError::RetryAfter {
                    seconds: MAX_RETRY_AFTER_SECS
                },
                "天文 Retry-After 必须钳到上限"
            );
        }

        /// 云端报天文保留期(超过 u32 的量级)必须钳到本地保留期硬顶 ——
        /// 否则聚合的逐日扫描会被拉成百万次迭代(期间持跨进程锁),
        /// `u64 → u32` 截断还会把超大值绕回小值。
        #[tokio::test]
        async fn http_coverage_retention_days_is_clamped_to_local_keep() {
            let server = MockServer::start().await;
            // `coverage_body` 的形参是 u32,装不下超 u32 的值 ⇒ 手写 body。
            expect_json(
                &server,
                "GET",
                "/user/usage/tokens/coverage",
                json!({
                    "code": 0,
                    "data": {
                        "bucket_size": "hour",
                        "retention_days": 10_000_000_000u64,
                        "server_time": "2026-10-25T08:00:00Z"
                    },
                    "message": "ok"
                }),
            )
            .await;
            let (client, _t) = make_client(&server, &["test-jwt"]);
            let cov = coverage(&client, "test-jwt").await.unwrap();
            assert_eq!(
                cov.retention_days, MAX_RETENTION_DAYS,
                "天文保留期必须钳到本地保留期硬顶"
            );
        }

        /// 被篡改 / 异常部署的 `server_time`(远未来 / 远古)会把聚合窗口
        /// 拉成天文区间(逐日扫描期间持跨进程锁、不观察取消闸)⇒ 一律按
        /// 非法响应拒收。
        #[tokio::test]
        async fn http_coverage_insane_server_time_is_rejected() {
            for bad in ["2100-01-01T00:00:00Z", "2019-01-01T00:00:00Z"] {
                let server = MockServer::start().await;
                expect_json(
                    &server,
                    "GET",
                    "/user/usage/tokens/coverage",
                    coverage_body("hour", 180, bad),
                )
                .await;
                let (client, _t) = make_client(&server, &["test-jwt"]);
                let err = coverage(&client, "test-jwt").await.unwrap_err();
                assert_eq!(
                    err,
                    UploadError::Permanent("invalid_response"),
                    "server_time={bad} 必须被合理性闸拒收"
                );
            }
        }

        #[tokio::test]
        async fn http_500_and_transport_failure_map_to_network() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(
                    ResponseTemplate::new(500).set_body_json(
                        json!({"code":500,"error":"internal_error","message":"boom"}),
                    ),
                )
                .mount(&server)
                .await;
            let (client, _t) = make_client(&server, &["test-jwt"]);
            let batch = UploadBatch::new("d_aaaa1111", vec![one_bucket()], None);
            let err = ingest(&client, "test-jwt", &batch).await.unwrap_err();
            assert_eq!(err, UploadError::Network, "5xx 归 Network(可重试)");

            // 传输层失败(端口无人监听)同样归 Network。
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            drop(listener);
            let provider: Arc<dyn TokenProvider> = Arc::new(FakeTokens::new(&["test-jwt"]));
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let dead = CloudClient::new(&format!("http://127.0.0.1:{port}"), provider).unwrap();
            let err = ingest(&dead, "test-jwt", &batch).await.unwrap_err();
            assert_eq!(err, UploadError::Network, "连接失败归 Network");
        }

        /// 超大错误响应体不得改变状态类别的可重试判定(2026-10-27 第四轮
        /// review):`classify` 必须先按状态分派、后读体 —— 否则 64 KiB 以上
        /// 的错误体会判 `invalid_response`(永久错误)⇒ `auto_paused`,把上游
        /// 瞬时的 429/5xx 变成永久停止上传。
        #[tokio::test]
        async fn http_oversized_error_body_keeps_status_classification() {
            let big = "x".repeat(MAX_RESPONSE_BYTES + 1024);
            let cases: Vec<(u16, Option<&str>, fn(&UploadError) -> bool)> = vec![
                // 503 + 超大错误体 ⇒ Network(可重试)
                (503, None, |e| matches!(e, UploadError::Network)),
                // 429 + 超大错误体 ⇒ RetryAfter(只看头,不读体)
                (429, Some("1"), |e| {
                    matches!(e, UploadError::RetryAfter { .. })
                }),
                // 400 + 超大错误体 ⇒ 永久错误(不是 invalid_response、不是 Network)
                (
                    400,
                    None,
                    |e| matches!(e, UploadError::Permanent(code) if *code == "unexpected_error"),
                ),
            ];
            for (status, retry_after, check) in cases {
                let server = MockServer::start().await;
                let mut resp = ResponseTemplate::new(status).set_body_string(big.clone());
                if let Some(secs) = retry_after {
                    resp = resp.insert_header("retry-after", secs);
                }
                Mock::given(method("POST"))
                    .and(url_path("/user/usage/tokens/batch"))
                    .respond_with(resp)
                    .mount(&server)
                    .await;
                let (client, _t) = make_client(&server, &["test-jwt"]);
                let batch = UploadBatch::new("d_aaaa1111", vec![one_bucket()], None);
                let err = ingest(&client, "test-jwt", &batch).await.unwrap_err();
                assert!(check(&err), "status={status} 的分类不符:{err:?}");
            }
        }

        #[tokio::test]
        async fn http_error_codes_are_classified() {
            let cases: Vec<(u16, &str, UploadError)> = vec![
                (403, "device_revoked", UploadError::DeviceRevoked),
                (400, "bucket_size_mismatch", UploadError::BucketSizeMismatch),
                (400, "too_old", UploadError::TooOld),
                (
                    400,
                    "invalid_bucket",
                    UploadError::Permanent("invalid_bucket"),
                ),
                (
                    400,
                    "invalid_request",
                    UploadError::Permanent("invalid_request"),
                ),
                (
                    400,
                    "unsupported_schema_version",
                    UploadError::Permanent("unsupported_schema_version"),
                ),
                (
                    400,
                    "too_many_buckets",
                    UploadError::Permanent("too_many_buckets"),
                ),
                (
                    400,
                    "duplicate_bucket_key",
                    UploadError::Permanent("duplicate_bucket_key"),
                ),
                (404, "not_found", UploadError::Permanent("not_found")),
            ];
            for (status, symbol, expect) in cases {
                let server = MockServer::start().await;
                Mock::given(method("POST"))
                    .and(url_path("/user/usage/tokens/batch"))
                    .respond_with(
                        ResponseTemplate::new(status).set_body_json(
                            json!({"code": status, "error": symbol, "message": "nope"}),
                        ),
                    )
                    .mount(&server)
                    .await;
                let (client, _t) = make_client(&server, &["test-jwt"]);
                let batch = UploadBatch::new("d_aaaa1111", vec![one_bucket()], None);
                let err = ingest(&client, "test-jwt", &batch).await.unwrap_err();
                assert_eq!(err, expect, "status={status} symbol={symbol}");
            }
        }

        #[tokio::test]
        async fn http_success_envelope_with_nonzero_code_is_not_success() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(
                        json!({"code":400,"error":"invalid_bucket","message":"bad"}),
                    ),
                )
                .mount(&server)
                .await;
            let (client, _t) = make_client(&server, &["test-jwt"]);
            let batch = UploadBatch::new("d_aaaa1111", vec![one_bucket()], None);
            let err = ingest(&client, "test-jwt", &batch).await.unwrap_err();
            assert_eq!(err, UploadError::Permanent("invalid_bucket"));
        }

        #[tokio::test]
        async fn http_invalid_success_response_is_permanent_invalid_response() {
            // data 缺字段。
            let server = MockServer::start().await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                json!({"code":0,"data":{"updated":1},"message":"ok"}),
            )
            .await;
            let (client, _t) = make_client(&server, &["test-jwt"]);
            let batch = UploadBatch::new("d_aaaa1111", vec![one_bucket()], None);
            let err = ingest(&client, "test-jwt", &batch).await.unwrap_err();
            assert_eq!(err, UploadError::Permanent("invalid_response"));

            // body 不是 JSON。
            let server2 = MockServer::start().await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
                .mount(&server2)
                .await;
            let (client2, _t2) = make_client(&server2, &["test-jwt"]);
            let err = ingest(&client2, "test-jwt", &batch).await.unwrap_err();
            assert_eq!(err, UploadError::Permanent("invalid_response"));
        }

        #[tokio::test]
        async fn http_error_body_secret_never_appears_in_error_text() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                    "code": 400,
                    "error": "invalid_bucket",
                    "message": "bucket sk-secret-abcdef123456 rejected",
                    "data": {"authorization": "Bearer sk-topsecret-987654321"}
                })))
                .mount(&server)
                .await;
            let (client, _t) = make_client(&server, &["test-jwt"]);
            let batch = UploadBatch::new("d_aaaa1111", vec![one_bucket()], None);
            let err = ingest(&client, "test-jwt", &batch).await.unwrap_err();
            let text = format!("{err} {}", err.code());
            assert!(!text.contains("sk-secret"), "错误不得回显 body: {text}");
            assert!(!text.contains("sk-topsecret"), "错误不得回显 token: {text}");
            assert!(!text.contains("Bearer"), "错误不得回显鉴权头: {text}");
            assert_eq!(err.code(), "invalid_bucket");
        }

        #[tokio::test]
        async fn http_coverage_invalid_payload_is_permanent_invalid_response() {
            let server = MockServer::start().await;
            expect_json(
                &server,
                "GET",
                "/user/usage/tokens/coverage",
                json!({"code":0,"data":{"bucket_size":"week","retention_days":180,"server_time":"2026-10-22T08:05:00Z"},"message":"ok"}),
            )
            .await;
            let (client, _t) = make_client(&server, &["test-jwt"]);
            let err = coverage(&client, "test-jwt").await.unwrap_err();
            assert_eq!(err, UploadError::Permanent("invalid_response"));
        }
    }

    // ── 一轮同步编排 ─────────────────────────────────────────────────────

    mod sync {
        use super::*;
        use serde_json::json;
        use std::io::Write;

        /// 同步环境:用量目录 / 状态文件 / 锁 / 模型库 / app_log。
        struct SyncEnv {
            _dir: tempfile::TempDir,
            usage_dir: PathBuf,
            state_file: PathBuf,
            lock_file: PathBuf,
            model_file: PathBuf,
            log_dir: PathBuf,
        }

        impl SyncEnv {
            fn new() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let usage_dir = dir.path().join("usage");
                std::fs::create_dir_all(&usage_dir).unwrap();
                let log_dir = dir.path().join("logs");
                std::fs::create_dir_all(&log_dir).unwrap();
                let env = Self {
                    usage_dir,
                    state_file: dir.path().join("upload.json"),
                    lock_file: dir.path().join("upload.lock"),
                    model_file: dir.path().join("model-library.json"),
                    log_dir,
                    _dir: dir,
                };
                env.write_state(&fresh_state("user-a"));
                env.write_model_library(&[]);
                env
            }

            fn write_state(&self, state: &PersistedUploadState) {
                save_state(&self.state_file, state).unwrap();
            }

            fn state(&self) -> PersistedUploadState {
                load_state(&self.state_file).unwrap()
            }

            /// 写模型库(providers 数组;`preset_id` 可省)。
            fn write_model_library(&self, providers: &[(&str, Option<&str>)]) {
                let arr: Vec<serde_json::Value> = providers
                    .iter()
                    .map(|(id, preset)| {
                        let mut o = serde_json::Map::new();
                        o.insert("id".into(), json!(id));
                        o.insert("name".into(), json!("fixture"));
                        if let Some(p) = preset {
                            o.insert("preset_id".into(), json!(p));
                        }
                        serde_json::Value::Object(o)
                    })
                    .collect();
                let mut root = serde_json::Map::new();
                root.insert("version".into(), json!(2));
                root.insert("providers".into(), serde_json::Value::Array(arr));
                std::fs::write(
                    &self.model_file,
                    serde_json::to_vec(&serde_json::Value::Object(root)).unwrap(),
                )
                .unwrap();
            }

            /// 追加一条用量事件(chat 来源)。
            fn write_event(
                &self,
                ts: &str,
                provider: &str,
                model: &str,
                prompt: u32,
                completion: u32,
            ) {
                self.write_raw(
                    &ts[..10],
                    &json!({
                        "ts": ts,
                        "source": "chat",
                        "agent": "chat",
                        "provider_id": provider,
                        "model_id": model,
                        "prompt_tokens": prompt,
                        "completion_tokens": completion
                    })
                    .to_string(),
                );
            }

            /// 追加一行**原始**文本(坏行 / 未来事件 fixture 用)。
            fn write_raw(&self, day: &str, line: &str) {
                let path = self.usage_dir.join(format!("events-{day}.jsonl"));
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .unwrap();
                f.write_all(line.as_bytes()).unwrap();
                f.write_all(b"\n").unwrap();
            }

            fn deps(&self, client: Arc<CloudClient>, session: Arc<dyn SessionSource>) -> SyncDeps {
                SyncDeps {
                    deployment: kaya_core::usage_stats::UsageDeployment::Cn,
                    client,
                    session,
                    state_path: self.state_file.clone(),
                    lock_path: self.lock_file.clone(),
                    legacy_state_path: self.state_file.with_extension("legacy.json"),
                    usage_dir: self.usage_dir.clone(),
                    model_library_path: self.model_file.clone(),
                    log_dir: Some(self.log_dir.clone()),
                    cancel: Arc::new(AtomicBool::new(false)),
                    mutate_attempts: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                }
            }

            /// app_log 全文(断言「日志里没有敏感内容」用)。
            fn log_text(&self) -> String {
                let mut out = String::new();
                if let Ok(rd) = std::fs::read_dir(&self.log_dir) {
                    for e in rd.flatten() {
                        if let Ok(text) = std::fs::read_to_string(e.path()) {
                            out.push_str(&text);
                        }
                    }
                }
                out
            }
        }

        /// 首次同意后的状态(未回填、无游标)。
        fn fresh_state(account: &str) -> PersistedUploadState {
            let mut s = enabled_state(account);
            s.cursor = None;
            s.backfill_done = false;
            s.bucket_size = None;
            s
        }

        fn client_for(server: &MockServer, tokens: &[&str]) -> (Arc<CloudClient>, Arc<FakeTokens>) {
            let ft = Arc::new(FakeTokens::new(tokens));
            let provider: Arc<dyn TokenProvider> = ft.clone();
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let client = CloudClient::new(&server.uri(), provider).unwrap();
            (Arc::new(client), ft)
        }

        /// 只留上传相关的请求(滤掉 coverage / 注册)。
        fn upload_requests(reqs: &[CapturedRequest]) -> Vec<&CapturedRequest> {
            reqs.iter()
                .filter(|r| r.path.starts_with("/user/usage/tokens/") && r.method == "POST")
                .collect()
        }

        #[tokio::test]
        async fn sync_two_rounds_first_backfill_then_batch() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:00:00Z",
                )))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T09:00:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            env.write_event("2026-10-25T07:30:00Z", "builtin", "default", 10, 5);
            env.write_event("2026-10-25T08:30:00Z", "builtin", "default", 20, 10);
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            // 第一轮:首次回填。
            let out = sync_once(&deps).await.unwrap();
            assert_eq!(out.batches_sent, 1);
            assert!(out.backfilled);
            assert_eq!(env.state().cursor, Some(dt("2026-10-25T08:00:00Z")));
            assert!(env.state().backfill_done);

            // 第二轮:普通批次(游标续跑)。
            let out2 = sync_once(&deps).await.unwrap();
            assert_eq!(out2.batches_sent, 1);
            assert!(!out2.backfilled);
            assert_eq!(env.state().cursor, Some(dt("2026-10-25T09:00:00Z")));

            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 2);
            assert_eq!(uploads[0].path, "/user/usage/tokens/backfill");
            assert_eq!(uploads[0].body["backfill"], true);
            assert_eq!(uploads[0].body["max_days"], 30);
            assert_eq!(uploads[1].path, "/user/usage/tokens/batch");
            assert!(
                uploads[1].body.get("backfill").is_none(),
                "普通批次不带 backfill"
            );
            assert!(uploads[1].body.get("max_days").is_none());
            // 注册先于首次 ingest。
            let reg_idx = reqs
                .iter()
                .position(|r| r.path == "/user/devices")
                .expect("必须注册设备");
            let first_ingest_idx = reqs
                .iter()
                .position(|r| r.path == "/user/usage/tokens/backfill")
                .expect("必须发送回填");
            assert!(reg_idx < first_ingest_idx, "注册先于首次 ingest");
        }

        #[tokio::test]
        async fn sync_backfill_sends_newest_bucket_first() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:20:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(2, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            env.write_event("2026-10-25T07:30:00Z", "builtin", "default", 10, 5);
            env.write_event("2026-10-25T08:10:00Z", "builtin", "default", 20, 10);
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            let outcome = sync_once(&deps).await.unwrap();
            assert!(outcome.backfilled);
            assert!(outcome.batches_sent > 0);
            assert_eq!(env.state().cursor, Some(dt("2026-10-25T08:00:00Z")));

            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 1);
            let buckets = uploads[0].body["buckets"].as_array().unwrap();
            assert_eq!(buckets.len(), 2);
            assert_eq!(buckets[0]["bucket_start"], "2026-10-25T08:00:00Z");
            assert_eq!(buckets[1]["bucket_start"], "2026-10-25T07:00:00Z");
        }

        #[tokio::test]
        async fn sync_failed_round_keeps_cursor_and_resends_same_buckets() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            // 第一批 500(可重试),之后成功。
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/backfill"))
                .respond_with(
                    ResponseTemplate::new(500).set_body_json(
                        json!({"code":500,"error":"internal_error","message":"boom"}),
                    ),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            env.write_event("2026-10-25T07:30:00Z", "builtin", "default", 10, 5);
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            let err = sync_once(&deps).await.unwrap_err();
            assert_eq!(err, UploadError::Network);
            assert_eq!(env.state().cursor, None, "失败不得推进游标");
            assert!(!env.state().backfill_done, "失败不得标记回填完成");

            // 第二轮:同一累计桶重发(幂等覆盖)。
            let out = sync_once(&deps).await.unwrap();
            assert_eq!(out.batches_sent, 1);
            assert_eq!(env.state().cursor, Some(dt("2026-10-25T08:00:00Z")));

            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 2, "失败后必须完整重发");
            assert_eq!(
                uploads[0].body["buckets"], uploads[1].body["buckets"],
                "重发的累计桶值必须相同"
            );
            assert_eq!(uploads[0].body["buckets"].as_array().unwrap().len(), 1);
        }

        #[tokio::test]
        async fn sync_many_buckets_split_into_batches_and_cursor_advances_after_all() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(500, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            // 504 个逐小时桶(> 500 ⇒ 拆成 2 批)。
            let start = dt("2026-09-25T08:00:00Z");
            for i in 0..504i64 {
                let ts = start + chrono::Duration::hours(i);
                env.write_event(
                    &ts.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    "builtin",
                    "default",
                    10,
                    5,
                );
            }
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            let out = sync_once(&deps).await.unwrap();
            assert_eq!(out.batches_sent, 2);
            assert_eq!(out.buckets_sent, 504);
            assert_eq!(env.state().cursor, Some(dt("2026-10-25T08:00:00Z")));

            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 2);
            assert_eq!(uploads[0].body["buckets"].as_array().unwrap().len(), 500);
            assert_eq!(uploads[1].body["buckets"].as_array().unwrap().len(), 4);
        }

        #[tokio::test]
        async fn sync_second_batch_failure_keeps_cursor() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            // 新到旧回填时,第二批只含最老 4 桶;让这一批失败。
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/backfill"))
                .and(wiremock::matchers::body_string_contains(
                    "2026-09-25T08:00:00Z",
                ))
                .respond_with(
                    ResponseTemplate::new(500).set_body_json(
                        json!({"code":500,"error":"internal_error","message":"boom"}),
                    ),
                )
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(500, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            let start = dt("2026-09-25T08:00:00Z");
            for i in 0..504i64 {
                let ts = start + chrono::Duration::hours(i);
                env.write_event(
                    &ts.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    "builtin",
                    "default",
                    10,
                    5,
                );
            }
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            let err = sync_once(&deps).await.unwrap_err();
            assert_eq!(err, UploadError::Network);
            assert_eq!(env.state().cursor, None, "任一批失败都不得推进游标");
            let reqs = captured(&server).await;
            assert_eq!(upload_requests(&reqs).len(), 2, "两批都发了(第二批失败)");
        }

        #[tokio::test]
        async fn sync_no_events_still_advances_cursor_without_ingest() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&server)
                .await;

            let env = SyncEnv::new();
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            let out = sync_once(&deps).await.unwrap();
            assert_eq!(out.batches_sent, 0);
            assert_eq!(out.buckets_sent, 0);
            assert_eq!(
                env.state().cursor,
                Some(dt("2026-10-25T08:00:00Z")),
                "没有事件也推进游标(避免每轮全扫)"
            );
            let reqs = captured(&server).await;
            assert_eq!(upload_requests(&reqs).len(), 0, "空桶不得调用 ingest");
            assert!(
                !reqs.iter().any(|r| r.path == "/user/devices"),
                "没有桶时不注册设备"
            );
        }

        #[tokio::test]
        async fn minor_uploaded_bucket_survives_same_account_reopen() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            expect_json(
                &server,
                "GET",
                "/user/usage/tokens/coverage",
                coverage_body("hour", 90, "2026-10-25T08:40:00Z"),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.bucket_size = Some(UploadBucketSize::Hour);
            state.cursor = Some(dt("2026-10-25T08:00:00Z"));
            env.write_state(&state);
            env.write_event("2026-10-25T08:10:00Z", "builtin", "default", 10, 5);
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps = env.deps(client, Arc::new(FakeSession::single("user-a")));
            sync_once(&deps).await.unwrap();
            let mut state = env.state();
            let device = state.device_id.clone();
            disable_toggle(
                &mut state,
                dt("2026-10-25T08:15:00Z"),
                UploadBucketSize::Hour,
            );
            env.write_state(&state);
            env.write_event("2026-10-25T08:20:00Z", "builtin", "default", 20, 10);
            enable_after_consent(
                &mut state,
                "user-a",
                dt("2026-10-25T08:25:00Z"),
                UploadBucketSize::Hour,
            );
            env.write_state(&state);
            sync_once(&deps).await.unwrap();
            // 重试相同完整累计桶仍为45，不能只传重开后的尾段。
            sync_once(&deps).await.unwrap();
            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 3);
            let totals: Vec<u64> = uploads
                .iter()
                .map(|r| r.body["buckets"][0]["total_tokens"].as_u64().unwrap())
                .collect();
            assert_eq!(totals, vec![15, 45, 45]);
            assert_eq!(env.state().device_id, device);
        }

        #[tokio::test]
        async fn sync_delayed_boundary_coverage_preserves_authorized_complete_buckets() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            expect_json(
                &server,
                "GET",
                "/user/usage/tokens/coverage",
                coverage_body("hour", 90, "2026-10-25T12:30:00Z"),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(3, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let mut state = fresh_state("user-b");
            state.backfill_done = true;
            state.cursor = Some(dt("2026-10-25T08:00:00Z"));
            state.bucket_size = Some(UploadBucketSize::Hour);
            disable_for_account_change(
                &mut state,
                "user-a",
                dt("2026-10-25T08:10:00Z"),
                UploadBucketSize::Hour,
            );
            enable_after_consent_with_coverage(
                &mut state,
                "user-a",
                dt("2026-10-25T08:20:00Z"),
                UploadBucketSize::Hour,
                Some(coverage_fixture(
                    UploadBucketSize::Hour,
                    90,
                    "2026-10-25T08:20:00Z",
                )),
                &BTreeMap::new(),
            );
            assert!(!state.device_boundary_pending);
            env.write_state(&state);
            for ts in [
                "2026-10-25T09:10:00Z",
                "2026-10-25T10:10:00Z",
                "2026-10-25T12:20:00Z",
            ] {
                env.write_event(ts, "builtin", "default", 10, 5);
            }
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps = env.deps(client, Arc::new(FakeSession::single("user-a")));

            sync_once(&deps).await.unwrap();

            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 1);
            let buckets = uploads[0].body["buckets"].as_array().unwrap();
            assert_eq!(buckets.len(), 3, "延迟 coverage 不得裁掉中间完整桶");
            assert_eq!(
                buckets
                    .iter()
                    .map(|b| b["total_tokens"].as_u64().unwrap())
                    .sum::<u64>(),
                45
            );
            assert_eq!(buckets[0]["bucket_start"], "2026-10-25T09:00:00Z");
            assert_eq!(buckets[1]["bucket_start"], "2026-10-25T10:00:00Z");
            assert_eq!(buckets[2]["bucket_start"], "2026-10-25T12:00:00Z");
            assert_eq!(env.state().cursor, Some(dt("2026-10-25T12:00:00Z")));
        }

        #[tokio::test]
        async fn sync_identity_toggle_preserves_unsynced_authorized_bucket() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            expect_json(
                &server,
                "GET",
                "/user/usage/tokens/coverage",
                coverage_body("hour", 90, "2026-10-25T12:30:00Z"),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            state.events_not_before = Some(dt("2026-10-25T08:20:00Z"));
            state.cursor = Some(dt("2026-10-25T09:00:00Z"));
            state.bucket_size = Some(UploadBucketSize::Hour);
            state.device_boundary_pending = false;
            env.write_state(&state);
            env.write_event("2026-10-25T09:10:00Z", "builtin", "default", 10, 5);
            disable_toggle(
                &mut state,
                dt("2026-10-25T09:20:00Z"),
                UploadBucketSize::Hour,
            );
            enable_after_consent(
                &mut state,
                "user-a",
                dt("2026-10-25T09:25:00Z"),
                UploadBucketSize::Hour,
            );
            env.write_state(&state);
            assert_eq!(state.cursor, Some(dt("2026-10-25T09:00:00Z")));
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps = env.deps(client, Arc::new(FakeSession::single("user-a")));

            sync_once(&deps).await.unwrap();
            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 1);
            assert_eq!(
                uploads[0].body["buckets"][0]["bucket_start"],
                "2026-10-25T09:00:00Z"
            );
            assert_eq!(uploads[0].body["buckets"][0]["total_tokens"], 15);
        }

        #[tokio::test]
        async fn sync_behind_clock_event_keeps_first_bucket_across_three_rounds() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            for now in [
                "2026-10-21T01:10:00Z",
                "2026-10-21T02:10:00Z",
                "2026-10-21T03:10:00Z",
                "2026-10-21T03:20:00Z",
            ] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body("hour", 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            env.write_event("2026-10-20T23:50:00Z", "builtin", "default", 10, 5);
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            state.events_not_before = Some(dt("2026-10-21T00:10:00Z"));
            state.event_exclusions_captured = true;
            state.cursor = Some(dt("2026-10-21T01:00:00Z"));
            state.bucket_size = Some(UploadBucketSize::Hour);
            env.write_state(&state);
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps = env.deps(client, Arc::new(FakeSession::single("user-a")));

            for _ in 0..3 {
                sync_once(&deps).await.unwrap();
            }

            let saved = env.state();
            assert_eq!(saved.cursor, Some(dt("2026-10-21T03:00:00Z")));
            assert_eq!(
                saved.event_clock_corrections["events-2026-10-20.jsonl"].len(),
                1,
                "首次归正必须随成功同步持久化"
            );
            let requests = captured(&server).await;
            let uploads = upload_requests(&requests);
            assert_eq!(uploads.len(), 2, "第三轮不得把旧事件复制到下一桶");
            for upload in uploads {
                assert_eq!(
                    upload.body["buckets"][0]["bucket_start"],
                    "2026-10-21T01:00:00Z"
                );
                assert_eq!(upload.body["buckets"][0]["total_tokens"], 15);
            }

            let engine = Arc::new(UploadEngine::with_emitter(deps.clone(), None));
            let scope = engine.status().history_scope.unwrap();
            engine.backfill_history(&scope).await.unwrap();
            sync_once(&deps).await.unwrap();

            let history_state = env.state();
            assert!(!history_state.event_exclusions_captured);
            assert_eq!(
                history_state.event_clock_corrections["events-2026-10-20.jsonl"].len(),
                1,
                "显式历史授权必须保留已上传事件的固定桶"
            );
            let requests = captured(&server).await;
            let backfill = requests
                .iter()
                .find(|request| request.path == "/user/usage/tokens/backfill")
                .unwrap();
            let buckets = backfill.body["buckets"].as_array().unwrap();
            assert_eq!(buckets.len(), 1, "同一事件不得再按原始落后时间进入第二桶");
            assert_eq!(buckets[0]["bucket_start"], "2026-10-21T01:00:00Z");
            assert_eq!(buckets[0]["total_tokens"], 15);
        }

        #[tokio::test]
        async fn sync_revoked_nonaligned_correction_survives_same_bucket_upload() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            for now in ["2026-10-21T00:30:00Z", "2026-10-21T00:40:00Z"] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body("hour", 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let mut state = fresh_state("user-a");
            disable_for_revoke(&mut state);
            let existing = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            reenable_after_revoke_with_coverage(
                &mut state,
                dt("2026-10-21T00:10:00Z"),
                UploadBucketSize::Hour,
                Some(coverage_fixture(
                    UploadBucketSize::Hour,
                    90,
                    "2026-10-21T00:10:00Z",
                )),
                &existing,
            );
            env.write_state(&state);
            env.write_event("2026-10-21T00:05:00Z", "builtin", "default", 10, 5);
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps = env.deps(client, Arc::new(FakeSession::single("user-a")));

            sync_once(&deps).await.unwrap();
            env.write_event("2026-10-21T00:20:00Z", "builtin", "default", 10, 5);
            sync_once(&deps).await.unwrap();

            let requests = captured(&server).await;
            let uploads = upload_requests(&requests);
            assert_eq!(uploads.len(), 2);
            assert_eq!(uploads[0].body["buckets"][0]["total_tokens"], 15);
            assert_eq!(
                uploads[1].body["buckets"][0]["total_tokens"], 30,
                "同一非对齐桶重发必须保留首轮落后事件"
            );
            for upload in uploads {
                assert_eq!(
                    upload.body["buckets"][0]["bucket_start"],
                    "2026-10-21T00:00:00Z"
                );
            }
        }

        #[tokio::test]
        async fn sync_base_reconsented_revoke_state_captures_permanent_exclusions_once() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            for now in [
                "2026-10-21T01:00:00Z",
                "2026-10-21T01:10:00Z",
                "2026-10-21T01:20:00Z",
            ] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body("hour", 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(
                    ResponseTemplate::new(500).set_body_json(
                        json!({"code":500,"error":"internal_error","message":"boom"}),
                    ),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            env.write_event("2026-10-21T00:05:00Z", "builtin", "default", 10, 5);
            // E 在升级前已作为当前 device 的 00:00 累计桶上传（云端值 15）。
            env.write_event("2026-10-21T00:45:00Z", "builtin", "default", 10, 5);
            env.write_event("2026-10-21T01:10:00Z", "builtin", "default", 20, 5);

            // 模拟 base 已经落盘的「撤销→重新同意」状态，而不是仅手工
            // 构造当前 struct：新增排除、捕获和高水位字段在 JSON 中确实缺席。
            let mut base = enabled_state("user-a");
            base.cursor = Some(dt("2026-10-21T00:00:00Z"));
            base.events_not_before = Some(dt("2026-10-21T00:40:00Z"));
            base.revocation_floor = Some(dt("2026-10-21T00:40:00Z"));
            base.backfill_suppressed = true;
            base.backfill_suppression_reason = Some(BackfillSuppressionReason::Revoked);
            base.device_boundary_pending = false;
            let mut base_json = serde_json::to_value(&base).unwrap();
            let object = base_json.as_object_mut().unwrap();
            for key in [
                "event_exclusions",
                "revocation_event_exclusions",
                "revocation_event_exclusions_captured",
                "event_exclusions_captured",
                "event_clock_corrections",
                "event_scan_watermarks",
                "disabled_event_offsets",
            ] {
                object.remove(key);
            }
            std::fs::write(&env.state_file, serde_json::to_vec(&base_json).unwrap()).unwrap();
            let decoded = env.state();
            assert!(consent_is_current(&decoded));
            assert_eq!(decoded.revocation_floor, base.revocation_floor);
            assert!(!decoded.revocation_event_exclusions_captured);
            assert!(decoded.event_scan_watermarks.is_none());

            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps = env.deps(client, Arc::new(FakeSession::single("user-a")));
            sync_once(&deps).await.unwrap();
            let captured_state = env.state();
            assert!(captured_state.revocation_event_exclusions_captured);
            assert!(!captured_state.revocation_event_exclusions.is_empty());
            assert!(captured_state.event_scan_watermarks.is_some());
            assert!(captured_state.event_clock_corrections.is_empty());
            assert!(
                upload_requests(&captured(&server).await).is_empty(),
                "升级首轮不得归正上传撤销前落后事件"
            );

            // 快照之后新增的授权内落后事件仍可传；失败重试不得重拍快照。
            env.write_event("2026-10-21T00:59:00Z", "builtin", "default", 7, 3);
            let permanent = captured_state.revocation_event_exclusions.clone();
            let baseline = captured_state.event_scan_watermarks.clone();
            assert_eq!(sync_once(&deps).await.unwrap_err(), UploadError::Network);
            let failed = env.state();
            assert_eq!(failed.revocation_event_exclusions, permanent);
            assert_eq!(failed.event_scan_watermarks, baseline);
            assert!(failed.event_clock_corrections.is_empty());
            sync_once(&deps).await.unwrap();

            let requests = captured(&server).await;
            let uploads = upload_requests(&requests);
            assert_eq!(uploads.len(), 2, "500 与成功重试发送同一新事件桶");
            let mut cloud_current_bucket = 15;
            for upload in &uploads {
                let buckets = upload.body["buckets"].as_array().unwrap();
                assert_eq!(buckets.len(), 1, "撤销前未来时间戳事件也不得回流");
                if buckets[0]["bucket_start"] == "2026-10-21T00:00:00Z" {
                    cloud_current_bucket = buckets[0]["total_tokens"].as_u64().unwrap();
                }
                assert_eq!(buckets[0]["bucket_start"], "2026-10-21T01:00:00Z");
                assert_eq!(buckets[0]["total_tokens"], 10);
            }
            assert_eq!(cloud_current_bucket, 15, "已上传的 E 不得被较小值覆盖");
            let saved = env.state();
            assert_eq!(
                saved.revocation_event_exclusions, permanent,
                "永久快照只能迁移一次，不能把快照后新事件纳入排除"
            );
            assert_eq!(
                saved.event_clock_corrections["events-2026-10-21.jsonl"].len(),
                1
            );
        }

        #[tokio::test]
        async fn sync_upgrade_revoked_open_bucket_never_overwrites_uploaded_prefix() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            for now in [
                "2026-10-21T00:55:00Z",
                "2026-10-21T01:05:00Z",
                "2026-10-21T02:05:00Z",
                "2026-10-21T03:05:00Z",
            ] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body("hour", 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            env.write_event("2026-10-21T00:05:00Z", "builtin", "default", 10, 5);
            // E 已在升级前上传到当前 device 的 00:00 桶。
            env.write_event("2026-10-21T00:45:00Z", "builtin", "default", 10, 5);
            let mut base = enabled_state("user-a");
            base.cursor = Some(dt("2026-10-21T00:00:00Z"));
            base.events_not_before = Some(dt("2026-10-21T00:40:00Z"));
            base.revocation_floor = Some(dt("2026-10-21T00:40:00Z"));
            base.backfill_suppressed = true;
            base.backfill_suppression_reason = Some(BackfillSuppressionReason::Revoked);
            base.device_boundary_pending = false;
            let mut base_json = serde_json::to_value(&base).unwrap();
            let object = base_json.as_object_mut().unwrap();
            for key in [
                "event_exclusions",
                "revocation_event_exclusions",
                "revocation_event_exclusions_captured",
                "event_exclusions_captured",
                "event_clock_corrections",
                "event_scan_watermarks",
                "disabled_event_offsets",
            ] {
                object.remove(key);
            }
            std::fs::write(&env.state_file, serde_json::to_vec(&base_json).unwrap()).unwrap();
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps = env.deps(client, Arc::new(FakeSession::single("user-a")));

            let first = sync_once(&deps).await.unwrap();
            assert_eq!(first.skipped, Some(CURSOR_AHEAD_SKIP));
            let boundary = env.state();
            assert_eq!(boundary.cursor, Some(dt("2026-10-21T01:00:00Z")));
            assert_eq!(boundary.events_not_before, boundary.cursor);
            assert_eq!(boundary.revocation_floor, boundary.cursor);
            assert!(boundary.revocation_event_exclusions_captured);
            assert!(upload_requests(&captured(&server).await).is_empty());

            // F 是快照后的新物理字节；只有云端进入下一桶后才可归属到 01:00。
            env.write_event("2026-10-21T00:50:00Z", "builtin", "default", 7, 3);
            sync_once(&deps).await.unwrap();
            sync_once(&deps).await.unwrap();
            sync_once(&deps).await.unwrap();

            let requests = captured(&server).await;
            let uploads = upload_requests(&requests);
            assert_eq!(uploads.len(), 2, "同桶累计可重发，进入后续桶后不得重复");
            let mut cloud = BTreeMap::from([("2026-10-21T00:00:00Z", 15u64)]);
            for upload in uploads {
                let buckets = upload.body["buckets"].as_array().unwrap();
                assert_eq!(buckets.len(), 1);
                assert_eq!(buckets[0]["bucket_start"], "2026-10-21T01:00:00Z");
                assert_eq!(buckets[0]["total_tokens"], 10);
                cloud.insert(
                    buckets[0]["bucket_start"].as_str().unwrap(),
                    buckets[0]["total_tokens"].as_u64().unwrap(),
                );
            }
            assert_eq!(
                cloud,
                BTreeMap::from([("2026-10-21T00:00:00Z", 15), ("2026-10-21T01:00:00Z", 10),]),
                "E 不被抹掉，F 只进入新的合法桶"
            );
            assert_eq!(
                env.state().event_clock_corrections["events-2026-10-21.jsonl"].len(),
                1
            );
        }

        #[tokio::test]
        async fn sync_upgrade_floor_survives_aba_and_explicit_history_without_bucket_regression() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            for now in [
                "2026-10-21T00:55:00Z",
                "2026-10-21T01:05:00Z",
                "2026-10-21T02:05:00Z",
                "2026-10-21T03:05:00Z",
            ] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body("hour", 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            env.write_event("2026-10-21T00:05:00Z", "builtin", "default", 10, 5);
            env.write_event("2026-10-21T00:45:00Z", "builtin", "default", 10, 5);
            let mut base = enabled_state("user-a");
            base.cursor = Some(dt("2026-10-21T00:00:00Z"));
            base.events_not_before = Some(dt("2026-10-21T00:40:00Z"));
            base.revocation_floor = Some(dt("2026-10-21T00:40:00Z"));
            base.backfill_suppressed = true;
            base.backfill_suppression_reason = Some(BackfillSuppressionReason::Revoked);
            base.device_boundary_pending = false;
            let mut base_json = serde_json::to_value(&base).unwrap();
            let object = base_json.as_object_mut().unwrap();
            for key in [
                "event_exclusions",
                "revocation_event_exclusions",
                "revocation_event_exclusions_captured",
                "event_exclusions_captured",
                "event_clock_corrections",
                "event_scan_watermarks",
                "disabled_event_offsets",
            ] {
                object.remove(key);
            }
            std::fs::write(&env.state_file, serde_json::to_vec(&base_json).unwrap()).unwrap();
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps = env.deps(client, Arc::new(FakeSession::single("user-a")));

            sync_once(&deps).await.unwrap();
            let upgrade_floor = dt("2026-10-21T01:00:00Z");
            assert_eq!(env.state().revocation_floor, Some(upgrade_floor));
            // F 在升级快照后追加，但在 ABA 与显式历史前从未同步。
            env.write_event("2026-10-21T00:50:00Z", "builtin", "default", 7, 3);
            let mut state = env.state();
            for (account, now) in [
                ("user-b", "2026-10-21T00:57:00Z"),
                ("user-a", "2026-10-21T00:58:00Z"),
            ] {
                disable_for_account_change(&mut state, account, dt(now), UploadBucketSize::Hour);
                let offsets = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
                enable_after_consent_with_coverage(
                    &mut state,
                    account,
                    dt(now),
                    UploadBucketSize::Hour,
                    Some(coverage_fixture(UploadBucketSize::Hour, 90, now)),
                    &offsets,
                );
            }
            env.write_state(&state);
            let engine = UploadEngine::with_emitter(deps.clone(), None);
            let scope = engine.status().history_scope.unwrap();
            engine.backfill_history(&scope).await.unwrap();
            let history = env.state();
            assert_eq!(history.events_not_before, None);
            assert_eq!(history.revocation_floor, Some(upgrade_floor));

            sync_once(&deps).await.unwrap();
            assert_eq!(env.state().revocation_floor, Some(upgrade_floor));
            sync_once(&deps).await.unwrap();
            sync_once(&deps).await.unwrap();

            let requests = captured(&server).await;
            let uploads = upload_requests(&requests);
            assert_eq!(uploads.len(), 2);
            assert_eq!(uploads[0].path, "/user/usage/tokens/backfill");
            assert_eq!(uploads[1].path, "/user/usage/tokens/batch");
            let mut cloud = BTreeMap::from([("2026-10-21T00:00:00Z", 15u64)]);
            for upload in uploads {
                let buckets = upload.body["buckets"].as_array().unwrap();
                assert_eq!(buckets.len(), 1);
                assert_eq!(buckets[0]["bucket_start"], "2026-10-21T01:00:00Z");
                assert_eq!(buckets[0]["total_tokens"], 10);
                cloud.insert(
                    buckets[0]["bucket_start"].as_str().unwrap(),
                    buckets[0]["total_tokens"].as_u64().unwrap(),
                );
            }
            assert_eq!(
                cloud,
                BTreeMap::from([("2026-10-21T00:00:00Z", 15), ("2026-10-21T01:00:00Z", 10),]),
                "ABA+显式历史不得用仅 F 的较小值覆盖 E"
            );
            assert_eq!(env.state().revocation_floor, Some(upgrade_floor));
        }

        #[tokio::test]
        async fn sync_revoked_bytes_stay_excluded_after_account_change_and_history() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            for now in ["2026-10-21T00:30:00Z", "2026-10-21T01:30:00Z"] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body("hour", 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            // 一条撤销前已归正事件，以及一条物理上同样在撤销前落盘、
            // 但原始时间戳落在未来窗口的事件。
            env.write_event("2026-10-21T00:05:00Z", "builtin", "default", 10, 5);
            env.write_event("2026-10-21T01:10:00Z", "builtin", "default", 20, 5);
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            state.events_not_before = Some(dt("2026-10-21T00:10:00Z"));
            state.event_exclusions_captured = true;
            state.cursor = Some(dt("2026-10-21T00:00:00Z"));
            state.bucket_size = Some(UploadBucketSize::Hour);
            env.write_state(&state);
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps_a = env.deps(client.clone(), Arc::new(FakeSession::single("user-a")));
            sync_once(&deps_a).await.unwrap();
            assert_eq!(
                env.state().event_clock_corrections["events-2026-10-21.jsonl"].len(),
                1,
                "先建立真实的撤销前归正记录"
            );

            let mut state = env.state();
            disable_for_revoke(&mut state);
            let revoked_at = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            reenable_after_revoke_with_coverage(
                &mut state,
                dt("2026-10-21T00:40:00Z"),
                UploadBucketSize::Hour,
                Some(coverage_fixture(
                    UploadBucketSize::Hour,
                    90,
                    "2026-10-21T00:40:00Z",
                )),
                &revoked_at,
            );
            env.write_state(&state);
            // 撤销后、换账号前的授权历史，显式历史确认后仍应上传。
            env.write_event("2026-10-21T00:45:00Z", "builtin", "default", 15, 5);
            let mut state = env.state();
            disable_for_account_change(
                &mut state,
                "user-b",
                dt("2026-10-21T00:50:00Z"),
                UploadBucketSize::Hour,
            );
            let account_at = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            enable_after_consent_with_coverage(
                &mut state,
                "user-b",
                dt("2026-10-21T01:00:00Z"),
                UploadBucketSize::Hour,
                Some(coverage_fixture(
                    UploadBucketSize::Hour,
                    90,
                    "2026-10-21T01:00:00Z",
                )),
                &account_at,
            );
            env.write_state(&state);
            let deps_b = env.deps(client, Arc::new(FakeSession::single("user-b")));
            let engine = UploadEngine::with_emitter(deps_b.clone(), None);
            let scope = engine.status().history_scope.unwrap();
            engine.backfill_history(&scope).await.unwrap();
            sync_once(&deps_b).await.unwrap();

            let requests = captured(&server).await;
            let backfills: Vec<_> = requests
                .iter()
                .filter(|request| request.path == "/user/usage/tokens/backfill")
                .collect();
            assert_eq!(backfills.len(), 1);
            let buckets = backfills[0].body["buckets"].as_array().unwrap();
            assert_eq!(buckets.len(), 1, "撤销前归正与未来时间戳事件都不得出桶");
            assert_eq!(buckets[0]["bucket_start"], "2026-10-21T00:00:00Z");
            assert_eq!(buckets[0]["total_tokens"], 20);
            assert_eq!(buckets[0]["requests"], 1);
            let saved = env.state();
            assert!(!saved.revocation_event_exclusions["events-2026-10-21.jsonl"].is_empty());
            assert!(
                saved.event_exclusions.is_empty(),
                "普通账号隔离已由显式历史解除"
            );
        }

        async fn verify_new_behind_event_survives_failure(with_authorization_floor: bool) {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            for now in [
                "2026-10-21T10:00:00Z",
                "2026-10-21T10:05:00Z",
                "2026-10-21T10:10:00Z",
                "2026-10-21T10:20:00Z",
                "2026-10-21T11:10:00Z",
                "2026-10-21T12:10:00Z",
            ] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body("hour", 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(ResponseTemplate::new(200).set_body_json(ingest_body(1, json!([]))))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(
                    ResponseTemplate::new(500).set_body_json(
                        json!({"code":500,"error":"internal_error","message":"boom"}),
                    ),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let mut state = if with_authorization_floor {
                fresh_state("user-a")
            } else {
                enabled_state("user-a")
            };
            if with_authorization_floor {
                state.backfill_suppressed = true;
                state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
                enable_after_consent_with_coverage(
                    &mut state,
                    "user-a",
                    dt("2026-10-21T08:00:00Z"),
                    UploadBucketSize::Hour,
                    Some(coverage_fixture(
                        UploadBucketSize::Hour,
                        90,
                        "2026-10-21T08:00:00Z",
                    )),
                    &BTreeMap::new(),
                );
            } else {
                state.cursor = Some(dt("2026-10-21T08:00:00Z"));
            }
            env.write_state(&state);
            env.write_event("2026-10-21T09:00:00Z", "builtin", "default", 10, 5);
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps = env.deps(client, Arc::new(FakeSession::single("user-a")));

            sync_once(&deps).await.unwrap();
            let uploaded = env.state();
            assert_eq!(uploaded.cursor, Some(dt("2026-10-21T10:00:00Z")));
            assert!(uploaded.event_scan_watermarks.is_some());
            if !with_authorization_floor {
                assert_eq!(uploaded.events_not_before, None);
                assert_eq!(uploaded.revocation_floor, None);
                assert!(!uploaded.event_exclusions_captured);
            }
            env.write_event("2026-10-21T09:59:00Z", "builtin", "default", 10, 5);

            assert_eq!(sync_once(&deps).await.unwrap_err(), UploadError::Network);
            let failed = env.state();
            assert!(
                failed.event_clock_corrections.is_empty(),
                "失败不得持久化归正"
            );
            assert_eq!(
                failed.event_scan_watermarks, uploaded.event_scan_watermarks,
                "失败不得推进物理高水位"
            );

            sync_once(&deps).await.unwrap();
            env.write_event("2026-10-21T10:10:00Z", "builtin", "default", 4, 2);
            sync_once(&deps).await.unwrap();
            sync_once(&deps).await.unwrap();
            sync_once(&deps).await.unwrap();

            let requests = captured(&server).await;
            let uploads = upload_requests(&requests);
            let summary: Vec<(&str, u64)> = uploads
                .iter()
                .map(|request| {
                    (
                        request.body["buckets"][0]["bucket_start"].as_str().unwrap(),
                        request.body["buckets"][0]["total_tokens"].as_u64().unwrap(),
                    )
                })
                .collect();
            assert_eq!(
                summary,
                vec![
                    ("2026-10-21T09:00:00Z", 15),
                    // 失败请求与成功重试是同一固定归正桶。
                    ("2026-10-21T10:00:00Z", 15),
                    ("2026-10-21T10:00:00Z", 15),
                    ("2026-10-21T10:00:00Z", 21),
                    // 游标仍停在 10 点桶时重发完整累计值；进入 11 点后不再上传。
                    ("2026-10-21T10:00:00Z", 21),
                ],
                "旧 09:00 事件不得双计；同桶重试须包含新累计事件"
            );
            assert_eq!(
                env.state().event_clock_corrections["events-2026-10-21.jsonl"].len(),
                1
            );
        }

        #[tokio::test]
        async fn sync_new_behind_event_survives_failure_and_never_recorrects_old_prefix() {
            verify_new_behind_event_survives_failure(true).await;
        }

        #[tokio::test]
        async fn sync_new_behind_event_without_floor_uses_physical_baseline() {
            verify_new_behind_event_survives_failure(false).await;
        }

        #[tokio::test]
        async fn sync_retires_exclusions_for_deleted_event_files() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            expect_json(
                &server,
                "GET",
                "/user/usage/tokens/coverage",
                coverage_body("hour", 90, "2026-10-25T09:30:00Z"),
            )
            .await;
            let env = SyncEnv::new();
            env.write_event("2026-10-25T09:10:00Z", "builtin", "default", 10, 5);
            let existing = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            state.events_not_before = Some(dt("2026-10-25T08:20:00Z"));
            state.event_exclusions_captured = false;
            state.event_exclusions = exclusions_from_offsets(&existing);
            state.event_exclusions.insert(
                "events-2026-10-24.jsonl".into(),
                vec![kaya_core::usage_stats::EventByteRange {
                    start: 0,
                    end: 100,
                    file_id: Some("deleted".into()),
                }],
            );
            state.cursor = Some(dt("2026-10-25T09:00:00Z"));
            state.bucket_size = Some(UploadBucketSize::Hour);
            env.write_state(&state);
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps = env.deps(client, Arc::new(FakeSession::single("user-a")));

            sync_once(&deps).await.unwrap();

            let saved = env.state();
            assert!(!saved
                .event_exclusions
                .contains_key("events-2026-10-24.jsonl"));
            assert!(saved
                .event_exclusions
                .contains_key("events-2026-10-25.jsonl"));
            assert!(
                !saved
                    .event_bucket_exclusions
                    .contains_key("events-2026-10-24.jsonl"),
                "元数据清空后不会再被扫描的旧天文件不登记桶隔离(只占用状态): {:?}",
                saved.event_bucket_exclusions
            );
        }

        /// **文件被观测到缺失**后重建同名天文件:归正记录的**固定桶**(B1)与
        /// 当轮开放桶(B2)都不能被更小的累计值覆盖(同设备累计值不得缩小)。
        ///
        /// 数据流:
        /// - ① 09:00 桶累计 100 token 并上传,同时建立扫描高水位;
        /// - ② 追加一条**落后时钟**事件(08:40)⇒ 归正记录把它固定到
        ///   `floor(from)` = **B1 = 09:00**,该桶累计 115 已上传;
        /// - ③ 再追加窗口内事件(10:05)⇒ **B2 = 10:00** 累计 100 已上传;
        /// - ④ 文件被删掉,期间跑一轮同步 ⇒ 缺失清理必须在**删归正记录之前**
        ///   按归正记录的固定桶登记 B1,并登记当轮开放桶 B2;
        /// - ④b 文件仍缺失、再过一轮(新桶 11:00)⇒ 标记**不得**增长(元数据
        ///   已清空,这一轮不是在退休元数据;否则标记随同步轮次线性增长);
        /// - ⑤ 同账号关→开重新获得回填资格 ⇒ 30 天窗口让**历史桶 B1 重新
        ///   进入聚合范围**(否则 B1 只靠 `from = cursor` 永远够不到,登记只是
        ///   防御);
        /// - ⑥ 重建同名文件,事件落在 B1 与 B2 ⇒ 两个桶都不得出桶:若只登记
        ///   B2,重建文件在 B1 的 15 token 会把云端 115 覆盖成 15;
        /// - ⑦ 更后面的桶(12:00)照常恢复上传(隔离不扩散)。
        #[tokio::test]
        async fn minor_missing_file_correction_buckets_must_not_shrink() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            for now in [
                "2026-10-25T09:20:00Z",
                "2026-10-25T09:30:00Z",
                "2026-10-25T10:10:00Z",
                "2026-10-25T10:30:00Z",
                "2026-10-25T11:10:00Z",
                "2026-10-25T11:20:00Z",
                "2026-10-25T12:20:00Z",
            ] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body("hour", 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let name = "events-2026-10-25.jsonl";
            // ① 09:00 桶先累计 100 token 并上传。
            env.write_event("2026-10-25T09:10:00Z", "builtin", "default", 90, 10);
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.cursor = Some(dt("2026-10-25T09:00:00Z"));
            state.bucket_size = Some(UploadBucketSize::Hour);
            env.write_state(&state);
            // 本用例已持代理运行守卫(不可重入)⇒ 直接构造 client,
            // 不能再走 `client_for`(它自己会再取一次守卫)。
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);
            sync_once(&deps).await.unwrap();
            assert!(
                env.state()
                    .event_scan_watermarks
                    .as_ref()
                    .is_some_and(|watermarks| watermarks.contains_key(name)),
                "首轮必须建立该文件的扫描高水位"
            );

            // ② 落后时钟事件 ⇒ 归正记录固定到 B1 = 09:00(该桶累计 115)。
            env.write_event("2026-10-25T08:40:00Z", "builtin", "default", 10, 5);
            sync_once(&deps).await.unwrap();
            let corrected = env.state();
            let corrections = corrected
                .event_clock_corrections
                .get(name)
                .expect("落后事件必须为旧 file_id 产生归正记录");
            assert_eq!(corrections.len(), 1, "落后事件归正成一条记录");
            assert_eq!(corrections[0].bucket_start, dt("2026-10-25T09:00:00Z"));
            let requests = captured(&server).await;
            let b1 = upload_requests(&requests)
                .iter()
                .flat_map(|request| request.body["buckets"].as_array().unwrap())
                .filter(|bucket| bucket["bucket_start"] == "2026-10-25T09:00:00Z")
                .next_back()
                .expect("归正桶必须先上传");
            assert_eq!(b1["total_tokens"], 115, "归正桶累计 100 + 15");

            // ③ 窗口内事件 ⇒ 开放桶 B2 = 10:00 累计 100 并上传。
            env.write_event("2026-10-25T10:05:00Z", "builtin", "default", 90, 10);
            sync_once(&deps).await.unwrap();
            let requests = captured(&server).await;
            let b2 = upload_requests(&requests)
                .iter()
                .flat_map(|request| request.body["buckets"].as_array().unwrap())
                .filter(|bucket| bucket["bucket_start"] == "2026-10-25T10:00:00Z")
                .next_back()
                .expect("开放桶必须先上传");
            assert_eq!(b2["total_tokens"], 100, "开放桶累计 100");

            // ④ 文件被删掉,期间跑一轮同步 ⇒ 缺失清理登记 B1 + B2 后删元数据。
            std::fs::remove_file(env.usage_dir.join(name)).unwrap();
            sync_once(&deps).await.unwrap();
            let cleaned = env.state();
            assert!(
                !cleaned.event_clock_corrections.contains_key(name),
                "缺失清理必须删掉该文件的归正记录: {:?}",
                cleaned.event_clock_corrections
            );
            let markers = cleaned
                .event_bucket_exclusions
                .get(name)
                .expect("缺失清理必须按固定桶登记隔离(B1 与 B2 都缺 ⇒ 没登记)");
            for bucket in ["2026-10-25T09:00:00Z", "2026-10-25T10:00:00Z"] {
                let marker = markers
                    .iter()
                    .find(|marker| marker.bucket_start == dt(bucket))
                    .unwrap_or_else(|| {
                        panic!("固定桶 {bucket} 必须登记隔离: {markers:?}");
                    });
                assert_eq!(
                    marker.bucket_end,
                    dt(bucket) + chrono::Duration::hours(1),
                    "桶终点按当前部署粒度取一桶"
                );
            }
            assert!(
                markers
                    .iter()
                    .all(|marker| marker.bucket_start >= dt("2026-10-25T09:00:00Z")),
                "只登记归正固定桶与当轮开放桶,不扩散到更早的桶: {markers:?}"
            );
            let mut markers_sorted = markers.clone();
            markers_sorted.sort_by_key(|marker| marker.bucket_start);

            // ④b 文件仍然缺失,再过一轮(新桶 11:00):标记**不得**再增长 ——
            //     元数据已被清空,这一轮不是在退休元数据;否则标记会随同步轮次
            //     线性增长(每轮一个「当时开放桶」)。
            sync_once(&deps).await.unwrap();
            let still_missing = env.state();
            let mut after = still_missing
                .event_bucket_exclusions
                .get(name)
                .cloned()
                .unwrap_or_default();
            after.sort_by_key(|marker| marker.bucket_start);
            assert_eq!(
                after, markers_sorted,
                "元数据已清空的缺失文件不得每轮再登记新标记(有界性)"
            );

            // ⑤ 同账号关→开:重新获得回填资格 ⇒ 30 天窗口让历史桶 B1 重新进入
            //    聚合范围(否则 `from = cursor = B2` 让 B1 永远够不到)。
            let mut state = env.state();
            disable_toggle(
                &mut state,
                dt("2026-10-25T11:15:00Z"),
                UploadBucketSize::Hour,
            );
            let offsets = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            enable_after_consent_with_coverage(
                &mut state,
                "user-a",
                dt("2026-10-25T11:15:00Z"),
                UploadBucketSize::Hour,
                Some(coverage_fixture(
                    UploadBucketSize::Hour,
                    90,
                    "2026-10-25T11:15:00Z",
                )),
                &offsets,
            );
            env.write_state(&state);
            assert!(
                !state.backfill_done,
                "同账号关→开必须重新获得回填资格(否则本用例够不到历史桶 B1)"
            );
            assert!(
                state.event_bucket_exclusions.contains_key(name),
                "关→开不得清掉缺失清理登记的桶隔离: {:?}",
                state.event_bucket_exclusions
            );

            // ⑥ 重建同名文件:B1(09:00)与 B2(10:00)都只剩 15 token。
            env.write_event("2026-10-25T09:15:00Z", "builtin", "default", 10, 5);
            env.write_event("2026-10-25T10:15:00Z", "builtin", "default", 10, 5);
            let before = captured(&server).await.len();
            sync_once(&deps).await.unwrap();
            let requests = captured(&server).await;
            for request in upload_requests(&requests[before..]) {
                let buckets = request.body["buckets"].as_array().unwrap();
                for protected in ["2026-10-25T09:00:00Z", "2026-10-25T10:00:00Z"] {
                    assert!(
                        buckets
                            .iter()
                            .all(|bucket| bucket["bucket_start"] != protected),
                        "{protected} 云端已有更大累计值:重建后不得用更小累计值覆盖(同设备累计值不得缩小): {buckets:?}"
                    );
                }
            }

            // ⑦ 更后面的桶照常上传(隔离不扩散)。
            env.write_event("2026-10-25T12:05:00Z", "builtin", "default", 10, 5);
            sync_once(&deps).await.unwrap();
            let requests = captured(&server).await;
            let recovered = upload_requests(&requests)
                .iter()
                .flat_map(|request| request.body["buckets"].as_array().unwrap())
                .filter(|bucket| bucket["bucket_start"] == "2026-10-25T12:00:00Z")
                .next_back()
                .expect("缺失隔离之后的新增事件必须恢复上传");
            assert_eq!(recovered["total_tokens"], 15);
        }

        /// 同一「缺失 → 重建」链路的**粒度边界**端到端兄弟场景:归正记录产生
        /// 于 **Day** 粒度,缺失那轮的 coverage 已是 **Hour**。
        ///
        /// 纯函数单测只能锁 helper 本身;这里走真实同步路径,若把
        /// `pre_sync_bucket_size` 误接成 `cov.bucket_size`,历史 Day 归正桶只会
        /// 登记 1 小时跨度 ⇒ 重建文件当天更晚的事件(Hour 桶)不会被隔离,会用
        /// 更小累计值覆盖云端已计数的区间。
        #[tokio::test]
        async fn minor_missing_file_historical_day_bucket_keeps_full_day_span() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            // ① Day 粒度的一轮;② 缺失决定轮(Hour,粒度切换);③ 仍缺失的下一桶
            // (有界性);④ 重建轮;⑤ 次日的恢复轮。逐轮一次,顺序敏感。
            for (size, now) in [
                ("day", "2026-10-25T08:00:00Z"),
                ("hour", "2026-10-25T09:20:00Z"),
                ("hour", "2026-10-25T10:10:00Z"),
                ("hour", "2026-10-25T10:40:00Z"),
                ("hour", "2026-10-26T01:20:00Z"),
            ] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body(size, 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let name = "events-2026-10-25.jsonl";
            // ① Day 粒度:窗口内事件建立基线,随后追加一条**落后时钟**事件
            //    (写进同一个天文件,ts 落在前一天)⇒ 归正固定到 Day 桶 00:00。
            env.write_event("2026-10-25T05:00:00Z", "builtin", "default", 90, 10);
            let baseline = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.bucket_size = Some(UploadBucketSize::Day);
            state.cursor = Some(dt("2026-10-25T00:00:00Z"));
            state.event_scan_watermarks = Some(baseline);
            env.write_state(&state);
            env.write_raw(
                "2026-10-25",
                &json!({
                    "ts": "2026-10-24T23:30:00Z",
                    "source": "chat",
                    "agent": "chat",
                    "provider_id": "builtin",
                    "model_id": "default",
                    "prompt_tokens": 10,
                    "completion_tokens": 5
                })
                .to_string(),
            );
            // 本用例已持代理运行守卫(不可重入)⇒ 直接构造 client,
            // 不能再走 `client_for`(它自己会再取一次守卫)。
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);
            sync_once(&deps).await.unwrap();
            let day_state = env.state();
            assert_eq!(
                day_state.bucket_size,
                Some(UploadBucketSize::Day),
                "Day 粒度必须落盘(缺失那轮据此取历史跨度)"
            );
            let corrections = day_state
                .event_clock_corrections
                .get(name)
                .expect("落后事件必须在 Day 粒度下产生归正记录");
            assert_eq!(
                corrections[0].bucket_start,
                dt("2026-10-25T00:00:00Z"),
                "Day 粒度的归正桶锚在当天零点"
            );
            let requests = captured(&server).await;
            let day_bucket = upload_requests(&requests)
                .iter()
                .flat_map(|request| request.body["buckets"].as_array().unwrap())
                .filter(|bucket| bucket["bucket_start"] == "2026-10-25T00:00:00Z")
                .next_back()
                .expect("Day 桶必须先上传");
            assert_eq!(day_bucket["total_tokens"], 115, "Day 桶累计 100 + 15");

            // ② 文件被删掉,缺失决定轮的 coverage 已是 **Hour**(Day→Hour)。
            std::fs::remove_file(env.usage_dir.join(name)).unwrap();
            sync_once(&deps).await.unwrap();
            let cleaned = env.state();
            assert!(
                !cleaned.event_clock_corrections.contains_key(name),
                "缺失清理必须删掉该文件的归正记录: {:?}",
                cleaned.event_clock_corrections
            );
            let mut markers = cleaned
                .event_bucket_exclusions
                .get(name)
                .cloned()
                .expect("缺失清理必须登记桶隔离");
            markers.sort_by_key(|marker| marker.bucket_start);
            assert_eq!(
                markers.len(),
                2,
                "只登记历史固定桶 + 当轮开放桶: {markers:?}"
            );
            // 历史 Day 归正桶 ⇒ 跨度取**清理前状态**的 Day 粒度(完整一天)。
            assert_eq!(markers[0].bucket_start, dt("2026-10-25T00:00:00Z"));
            assert_eq!(
                markers[0].bucket_end,
                dt("2026-10-26T00:00:00Z"),
                "历史 Day 归正桶必须覆盖完整一天(按当前 Hour 粒度会只剩 1 小时)"
            );
            // 当轮开放桶 ⇒ 跨度取当前 coverage 的 Hour 粒度。
            assert_eq!(markers[1].bucket_start, dt("2026-10-25T09:00:00Z"));
            assert_eq!(
                markers[1].bucket_end,
                dt("2026-10-25T10:00:00Z"),
                "当轮开放桶按当前 Hour 粒度取跨度"
            );

            // ③ 文件仍缺失,再过一轮(新桶 10:00):标记**不得**增长。
            sync_once(&deps).await.unwrap();
            let mut after = env
                .state()
                .event_bucket_exclusions
                .get(name)
                .cloned()
                .unwrap_or_default();
            after.sort_by_key(|marker| marker.bucket_start);
            assert_eq!(
                after, markers,
                "元数据已清空的缺失文件不得每轮再登记新标记(有界性)"
            );

            // ④ 重建同名文件:10:15 落在 Day 隔离区间内、开放桶隔离区间外 ⇒
            //    必须被 Day 跨度挡住(Hour 跨度只覆盖 00:00-01:00,挡不住它)。
            env.write_event("2026-10-25T10:15:00Z", "builtin", "default", 10, 5);
            let before = captured(&server).await.len();
            sync_once(&deps).await.unwrap();
            let requests = captured(&server).await;
            for request in upload_requests(&requests[before..]) {
                let buckets = request.body["buckets"].as_array().unwrap();
                assert!(
                    buckets
                        .iter()
                        .all(|bucket| bucket["bucket_start"] != "2026-10-25T10:00:00Z"),
                    "10:15 落在已计数的 Day 区间内:不得出桶(更小累计值覆盖): {buckets:?}"
                );
            }

            // ⑤ 次日的桶不受该 Day 跨度影响,照常恢复上传。
            env.write_event("2026-10-26T00:30:00Z", "builtin", "default", 10, 5);
            sync_once(&deps).await.unwrap();
            let requests = captured(&server).await;
            let recovered = upload_requests(&requests)
                .iter()
                .flat_map(|request| request.body["buckets"].as_array().unwrap())
                .filter(|bucket| bucket["bucket_start"] == "2026-10-26T00:00:00Z")
                .next_back()
                .expect("Day 隔离区间之外的新增事件必须恢复上传");
            assert_eq!(recovered["total_tokens"], 15);
        }

        /// 同一链路再加一层**失败轮**:历史归正桶的跨度不能取「本轮边界轮
        /// 刚落盘的粒度」,只能取**上一次真正成功同步**的粒度。
        ///
        /// `confirm_upload_boundary`(身份隔离下的粒度切换 / 离线授权边界)在
        /// 轮首就把新 `bucket_size` 写盘 —— 那一轮随后**失败**时并没有任何
        /// 桶被成功上传,但盘上粒度已经是新值;下一轮的缺失清理若按它取跨度,
        /// Day 建立的历史归正桶只会保护 1 小时,重建文件当天更晚的事件能用
        /// 更小累计值覆盖云端。这里逐轮锁住:failure → 锚不前进 → 缺失轮
        /// 仍按 Day 跨度保护 → 重建轮的更小累计值不出桶。
        ///
        /// `legacy_anchor = true` 时模拟「字段引入前的旧盘」:成功那一轮的落盘
        /// 状态**没有** `last_success_bucket_size`(其余逐字保留,`last_sync_at`
        /// 就是既有成功证据)⇒ 边界轮必须在改写 `bucket_size` 之前把 **Day** 锚
        /// 补落盘,否则兼容窗口里原 bug 仍可达(下一轮把未成功的 Hour 当锚)。
        async fn verify_failed_boundary_round_keeps_last_success_granularity(legacy_anchor: bool) {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            // ① Day 成功;② Hour 边界落盘后本轮失败;③ Hour 缺失决定轮;④ Hour 重建轮。
            for (size, now) in [
                ("day", "2026-10-25T08:00:00Z"),
                ("hour", "2026-10-25T09:20:00Z"),
                ("hour", "2026-10-25T09:30:00Z"),
                ("hour", "2026-10-25T10:40:00Z"),
            ] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body(size, 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let name = "events-2026-10-25.jsonl";
            env.write_event("2026-10-25T05:00:00Z", "builtin", "default", 90, 10);
            let baseline = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.bucket_size = Some(UploadBucketSize::Day);
            state.cursor = Some(dt("2026-10-25T00:00:00Z"));
            state.event_scan_watermarks = Some(baseline);
            env.write_state(&state);
            // 落后时钟事件(写进同一个天文件,ts 落在前一天)⇒ Day 归正桶 00:00。
            env.write_raw(
                "2026-10-25",
                &json!({
                    "ts": "2026-10-24T23:30:00Z",
                    "source": "chat",
                    "agent": "chat",
                    "provider_id": "builtin",
                    "model_id": "default",
                    "prompt_tokens": 10,
                    "completion_tokens": 5
                })
                .to_string(),
            );
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            // ① Day 粒度成功同步:归正记录与 Day 桶都在这一次真正上传成功。
            sync_once(&deps).await.unwrap();
            let day_state = env.state();
            assert_eq!(day_state.bucket_size, Some(UploadBucketSize::Day));
            assert_eq!(
                day_state.last_success_bucket_size,
                Some(UploadBucketSize::Day),
                "成功同步必须把锚前进到本次粒度"
            );
            let corrections = day_state
                .event_clock_corrections
                .get(name)
                .expect("落后事件必须在 Day 粒度下产生归正记录");
            assert_eq!(corrections[0].bucket_start, dt("2026-10-25T00:00:00Z"));
            if legacy_anchor {
                // 剥掉锚字段 = 字段引入前旧盘的落盘形状(归正记录 / 游标 /
                // `last_sync_at` 都是那次成功同步写的,逐字保留)。
                let raw = std::fs::read_to_string(&env.state_file).unwrap();
                let mut value: serde_json::Value = serde_json::from_str(&raw).unwrap();
                assert!(
                    value.get("last_success_bucket_size").is_some(),
                    "旧盘模拟的前提:新代码已把锚落盘"
                );
                value
                    .as_object_mut()
                    .unwrap()
                    .remove("last_success_bucket_size");
                std::fs::write(&env.state_file, serde_json::to_vec(&value).unwrap()).unwrap();
                let legacy = env.state();
                assert_eq!(legacy.last_success_bucket_size, None, "旧盘没有锚字段");
                assert!(
                    legacy.last_sync_at.is_some(),
                    "旧盘的成功同步写了 last_sync_at ⇒ 边界轮据此补锚"
                );
            }

            // ② 身份隔离状态下的粒度切换:边界轮把 Hour 落盘,但本轮失败。
            let mut state = env.state();
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            state.event_exclusions_captured = true;
            state.events_not_before = Some(dt("2026-10-20T00:00:00Z"));
            env.write_state(&state);
            // 模型库不可读 ⇒ 边界落盘之后、任何桶上传之前整轮失败(零游标推进)。
            std::fs::write(&env.model_file, b"{\"version\":99}").unwrap();
            assert!(
                sync_once(&deps).await.is_err(),
                "模型库不可读必须让本轮整轮失败"
            );
            let failed = env.state();
            assert_eq!(
                failed.bucket_size,
                Some(UploadBucketSize::Hour),
                "边界轮在本轮成功之前就把新粒度落盘(这正是危险点)"
            );
            assert_eq!(
                failed.cursor,
                Some(dt("2026-10-25T00:00:00Z")),
                "失败轮不得推进游标"
            );
            assert_eq!(
                failed.last_success_bucket_size,
                Some(UploadBucketSize::Day),
                "失败轮不得把锚推进到边界轮落盘的 Hour(只有真正成功才算)"
            );
            env.write_model_library(&[]);

            // ③ 缺失决定轮(仍 Hour):归正记录来自 ① 那次 **Day** 成功同步。
            std::fs::remove_file(env.usage_dir.join(name)).unwrap();
            sync_once(&deps).await.unwrap();
            let cleaned = env.state();
            assert!(
                !cleaned.event_clock_corrections.contains_key(name),
                "缺失清理必须删掉该文件的归正记录: {:?}",
                cleaned.event_clock_corrections
            );
            let mut markers = cleaned
                .event_bucket_exclusions
                .get(name)
                .cloned()
                .expect("缺失清理必须登记桶隔离");
            markers.sort_by_key(|marker| marker.bucket_start);
            assert_eq!(markers[0].bucket_start, dt("2026-10-25T00:00:00Z"));
            assert_eq!(
                markers[0].bucket_end,
                dt("2026-10-26T00:00:00Z"),
                "历史 Day 归正桶跨度必须取上一次成功同步的 Day 粒度(边界轮落盘的 Hour 不算成功): {markers:?}"
            );
            assert_eq!(markers[1].bucket_start, dt("2026-10-25T09:00:00Z"));
            assert_eq!(
                markers[1].bucket_end,
                dt("2026-10-25T10:00:00Z"),
                "当轮开放桶仍按当前 Hour 粒度取跨度: {markers:?}"
            );
            assert_eq!(
                cleaned.last_success_bucket_size,
                Some(UploadBucketSize::Hour),
                "成功一轮之后锚前进到 Hour(后续缺失轮据此取跨度)"
            );

            // ④ 重建同名文件:10:15 落在 Day 隔离区间内 ⇒ 更小累计值不得出桶。
            env.write_event("2026-10-25T10:15:00Z", "builtin", "default", 10, 5);
            let before = captured(&server).await.len();
            sync_once(&deps).await.unwrap();
            let requests = captured(&server).await;
            for request in upload_requests(&requests[before..]) {
                let buckets = request.body["buckets"].as_array().unwrap();
                assert!(
                    buckets
                        .iter()
                        .all(|bucket| bucket["bucket_start"] != "2026-10-25T10:00:00Z"),
                    "10:15 落在已计数的 Day 区间内:不得出桶(更小累计值覆盖): {buckets:?}"
                );
            }
        }

        #[tokio::test]
        async fn minor_failed_boundary_round_keeps_last_success_granularity() {
            verify_failed_boundary_round_keeps_last_success_granularity(false).await;
        }

        /// 旧盘(字段引入前,**没有** `last_success_bucket_size`)的同一链路:
        /// 边界轮必须先用 `last_sync_at` 证据把 Day 锚补落盘,再改 `bucket_size`
        /// —— 于是这一轮失败也留下正确锚,下一轮的缺失清理仍按 Day 跨度保护。
        /// 兼容回退(`.or(bucket_size)`)若接管这一轮,下一轮就会把未成功的 Hour
        /// 当历史锚(原 bug 在兼容窗口内仍可达)。
        #[tokio::test]
        async fn minor_legacy_disk_failed_boundary_round_seeds_day_anchor() {
            verify_failed_boundary_round_keeps_last_success_granularity(true).await;
        }

        /// 从未成功同步(`last_sync_at = None`)的状态**不得**凭失败的边界轮伪造
        /// 锚:`bucket_size` 那时可能来自授权路径(部署已切粒度),没有任何桶按
        /// 它上传过,补出来的跨度会把未上传区间误当已计数。
        #[tokio::test]
        async fn minor_never_succeeded_state_does_not_fabricate_anchor() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            for (size, now) in [
                ("hour", "2026-10-25T09:20:00Z"),
                ("hour", "2026-10-25T09:40:00Z"),
            ] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body(size, 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            env.write_event("2026-10-25T09:05:00Z", "builtin", "default", 10, 5);
            let baseline = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            // 旧盘形状:没有锚字段(`None` 不序列化),且**从未成功同步过**。
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.bucket_size = Some(UploadBucketSize::Day);
            state.last_success_bucket_size = None;
            state.last_sync_at = None;
            state.cursor = Some(dt("2026-10-25T00:00:00Z"));
            state.event_scan_watermarks = Some(baseline);
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            state.event_exclusions_captured = true;
            state.events_not_before = Some(dt("2026-10-20T00:00:00Z"));
            env.write_state(&state);
            let raw = std::fs::read_to_string(&env.state_file).unwrap();
            assert!(
                !raw.contains("last_success_bucket_size"),
                "旧盘形状:锚字段不落盘: {raw}"
            );
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            // 边界轮:新粒度已落盘,但本轮失败(模型库不可读)。
            std::fs::write(&env.model_file, b"{\"version\":99}").unwrap();
            assert!(
                sync_once(&deps).await.is_err(),
                "模型库不可读必须让本轮整轮失败"
            );
            let failed = env.state();
            assert_eq!(failed.bucket_size, Some(UploadBucketSize::Hour));
            assert_eq!(
                failed.last_success_bucket_size, None,
                "从未成功同步 ⇒ 不得凭失败的边界轮伪造锚"
            );
            assert_eq!(failed.last_sync_at, None);

            // 下一轮成功后才建立锚;在此之前回退值仍是盘上的 bucket_size
            // (与字段引入前一致),不会凭空造出 Day 跨度。
            env.write_model_library(&[]);
            sync_once(&deps).await.unwrap();
            let synced = env.state();
            assert_eq!(
                synced.last_success_bucket_size,
                Some(UploadBucketSize::Hour),
                "真正成功的一轮才建立锚"
            );
            assert!(synced.last_sync_at.is_some());
        }

        async fn verify_replaced_event_file_resumes_new_events(revocation: bool) {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            for now in [
                "2026-10-25T09:10:00Z",
                "2026-10-25T09:30:00Z",
                "2026-10-25T09:50:00Z",
                "2026-10-25T09:55:00Z",
                "2026-10-25T09:59:00Z",
                "2026-10-25T10:30:00Z",
            ] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body("hour", 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let name = "events-2026-10-25.jsonl";
            env.write_event("2026-10-25T09:10:00Z", "builtin", "default", 10, 5);
            let existing = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(if revocation {
                BackfillSuppressionReason::Revoked
            } else {
                BackfillSuppressionReason::AccountChange
            });
            state.events_not_before = Some(dt("2026-10-25T08:20:00Z"));
            state.event_exclusions_captured = true;
            state.event_exclusions = exclusions_from_offsets(&existing);
            if revocation {
                state.revocation_floor = Some(dt("2026-10-25T08:20:00Z"));
                state.revocation_event_exclusions = state.event_exclusions.clone();
                state.revocation_event_exclusions_captured = true;
            }
            state.cursor = Some(dt("2026-10-25T09:00:00Z"));
            state.bucket_size = Some(UploadBucketSize::Hour);
            env.write_state(&state);
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps = env.deps(client, Arc::new(FakeSession::single("user-a")));

            env.write_event("2026-10-25T09:05:00Z", "builtin", "default", 95, 5);
            sync_once(&deps).await.unwrap();
            let initial_requests = captured(&server).await;
            let initial_uploads = upload_requests(&initial_requests);
            assert_eq!(initial_uploads.len(), 1);
            assert_eq!(initial_uploads[0].body["buckets"][0]["total_tokens"], 100);

            let path = env.usage_dir.join(name);
            std::fs::remove_file(&path).unwrap();
            env.write_event("2026-10-25T09:20:00Z", "builtin", "default", 10, 5);
            let replacement = std::fs::File::open(&path).unwrap();
            let replacement_id = kaya_core::usage_stats::event_file_id(&replacement).unwrap();
            let replacement_len = replacement.metadata().unwrap().len();
            assert_ne!(replacement_id, existing[name].file_id);
            sync_once(&deps).await.unwrap();
            assert_eq!(
                upload_requests(&captured(&server).await).len(),
                1,
                "替换首轮必须隔离无法归属的完整前缀"
            );

            env.write_event("2026-10-25T09:40:00Z", "builtin", "default", 5, 5);
            sync_once(&deps).await.unwrap();
            assert_eq!(
                upload_requests(&captured(&server).await).len(),
                1,
                "替换时仍开放的桶不得用缺少旧文件前缀的累计值覆盖云端"
            );
            let saved = env.state();
            let ranges = &saved.event_exclusions[name];
            assert_eq!(ranges.len(), 1);
            assert_eq!(ranges[0].start, 0);
            assert_eq!(ranges[0].end, replacement_len);
            assert_eq!(ranges[0].file_id.as_deref(), Some(replacement_id.as_str()));
            if revocation {
                let permanent = &saved.revocation_event_exclusions[name];
                assert_eq!(permanent.len(), 1);
                assert_eq!(permanent[0].start, 0);
                assert_eq!(permanent[0].end, replacement_len);
                assert_eq!(
                    permanent[0].file_id.as_deref(),
                    Some(replacement_id.as_str())
                );
            }

            drop(replacement);
            std::fs::remove_file(&path).unwrap();
            sync_once(&deps).await.unwrap();
            assert_eq!(upload_requests(&captured(&server).await).len(), 1);
            env.write_event("2026-10-25T09:58:00Z", "builtin", "default", 5, 5);
            sync_once(&deps).await.unwrap();
            assert_eq!(
                upload_requests(&captured(&server).await).len(),
                1,
                "删除退休其它元数据后，同桶重建仍不得覆盖云端既有累计值"
            );

            env.write_event("2026-10-25T10:15:00Z", "builtin", "default", 10, 5);
            sync_once(&deps).await.unwrap();

            let requests = captured(&server).await;
            let uploads = upload_requests(&requests);
            assert_eq!(uploads.len(), 2, "新身份在后续桶的追加不得被永久排除");
            assert_eq!(uploads[1].body["buckets"].as_array().unwrap().len(), 1);
            assert_eq!(
                uploads[1].body["buckets"][0]["bucket_start"],
                "2026-10-25T10:00:00Z"
            );
            assert_eq!(uploads[1].body["buckets"][0]["total_tokens"], 15);
        }

        #[tokio::test]
        async fn sync_replaced_event_file_resumes_new_events_after_account_boundary() {
            verify_replaced_event_file_resumes_new_events(false).await;
        }

        #[tokio::test]
        async fn sync_replaced_event_file_resumes_new_events_after_revocation_boundary() {
            verify_replaced_event_file_resumes_new_events(true).await;
        }

        /// 删除重建后的**死归正**不得在授权边界被提前退休。
        ///
        /// 归正记录按**字节区间 + 文件身份**绑定:文件删除重建后,旧
        /// `file_id` 的记录**永远命不中**任何字节区间 —— 但它仍是「同名
        /// 替换」的持续证据:聚合侧据此把整个文件判成「被替换」⇒ 重建
        /// 文件的既有内容**按已计数处理、不重新归属**(不会用更小的累计
        /// 值覆盖云端既有值)。
        ///
        /// 授权边界**不退休**死归正、**不**登记新的桶级隔离:退休会抹掉
        /// 「被替换」证据 ⇒ 重建文件的既有内容被重新聚合 ⇒ 归正所在桶
        /// 之外的其它桶 / 当前开放桶都可能用**更小的累计值**覆盖云端。
        /// 恢复只走 §11 既有流程:整轮同步成功后按当前身份重绑前缀、登记
        /// 替换时仍开放的桶、清旧归正;之后新增事件按既有规则恢复。
        #[tokio::test]
        async fn minor_recreated_file_resumes_after_new_authorization() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            for now in [
                "2026-10-21T01:10:00Z",
                "2026-10-21T02:10:00Z",
                "2026-10-21T03:10:00Z",
                "2026-10-21T04:40:00Z",
            ] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body("hour", 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let name = "events-2026-10-21.jsonl";
            // ① 窗口内事件 ⇒ 建立扫描基线(物理高水位)。
            env.write_event("2026-10-21T00:30:00Z", "builtin", "default", 10, 5);
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.cursor = Some(dt("2026-10-21T00:00:00Z"));
            state.bucket_size = Some(UploadBucketSize::Hour);
            env.write_state(&state);
            // 本用例已持代理运行守卫(不可重入)⇒ 直接构造 client,
            // 不能再走 `client_for`(它自己会再取一次守卫)。
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);
            sync_once(&deps).await.unwrap();

            // ② 追加一条落后时钟事件 ⇒ 产生归正记录(旧 file_id)。
            // 落后事件与上一条落在**同一个**日文件(否则它所在的日文件不在
            // 聚合窗口的候选日里 ⇒ 不会被扫描 ⇒ 不会产生归正记录)。
            env.write_event("2026-10-21T00:45:00Z", "builtin", "default", 10, 5);
            sync_once(&deps).await.unwrap();
            let after_behind = env.state();
            assert_eq!(
                after_behind
                    .event_clock_corrections
                    .get(name)
                    .expect("落后事件必须为旧 file_id 产生归正记录")
                    .len(),
                1,
                "落后事件必须先产生归正记录: {:?}",
                after_behind.event_clock_corrections
            );

            // ③ 删除重建同一日文件(新 file_id);新内容比旧文件更长。
            let path = env.usage_dir.join(name);
            std::fs::remove_file(&path).unwrap();
            for minute in [50, 51, 52] {
                env.write_event(
                    &format!("2026-10-21T00:{minute}:00Z"),
                    "builtin",
                    "default",
                    10,
                    5,
                );
            }
            let replacement = std::fs::File::open(&path).unwrap();
            let replacement_id = kaya_core::usage_stats::event_file_id(&replacement).unwrap();
            let replacement_len = replacement.metadata().unwrap().len();
            drop(replacement);

            // ④ 新授权(同账号关闭 → 重开):不得提前退休死归正,也不得在
            //    边界登记桶级隔离(归正所在桶之外的其它桶 / 当前开放桶
            //    都不受保护 ⇒ 可能用更小的累计值覆盖云端)。
            let mut state = env.state();
            disable_toggle(
                &mut state,
                dt("2026-10-21T02:30:00Z"),
                UploadBucketSize::Hour,
            );
            let offsets = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            enable_after_consent_with_coverage(
                &mut state,
                "user-a",
                dt("2026-10-21T02:30:00Z"),
                UploadBucketSize::Hour,
                Some(coverage_fixture(
                    UploadBucketSize::Hour,
                    90,
                    "2026-10-21T02:30:00Z",
                )),
                &offsets,
            );
            env.write_state(&state);
            assert_eq!(
                state
                    .event_clock_corrections
                    .get(name)
                    .map_or(0, |list| list.len()),
                1,
                "授权边界不得提前退休死归正(它仍是「同名替换」的证据): {:?}",
                state.event_clock_corrections
            );
            assert!(
                !state.event_bucket_exclusions.contains_key(name),
                "授权边界不得登记桶级隔离: {:?}",
                state.event_bucket_exclusions
            );

            // ⑤ 替换轮:重建文件的既有内容按已计数处理,不得重新归属上传。
            let before = captured(&server).await.len();
            sync_once(&deps).await.unwrap();
            let requests = captured(&server).await;
            for request in upload_requests(&requests[before..]) {
                for bucket in request.body["buckets"].as_array().unwrap() {
                    assert_ne!(
                        bucket["bucket_start"], "2026-10-21T00:00:00Z",
                        "重建文件的既有内容不得重新归属上传: {}",
                        request.body
                    );
                }
            }
            // 成功同步后由 §11 重绑流程收口:清旧归正、按当前身份绑定前缀、
            // 登记替换时仍开放的桶。
            let saved = env.state();
            assert!(
                !saved.event_clock_corrections.contains_key(name),
                "成功同步后旧归正由 §11 重绑流程清掉: {:?}",
                saved.event_clock_corrections
            );
            let ranges = saved
                .event_exclusions
                .get(name)
                .expect("同名替换重绑必须按当前身份写入前缀排除区间(缺失 ⇒ 重绑没生效)");
            assert_eq!(ranges.len(), 1);
            assert_eq!(ranges[0].start, 0);
            assert_eq!(ranges[0].end, replacement_len);
            assert_eq!(ranges[0].file_id.as_deref(), Some(replacement_id.as_str()));
            let markers = saved
                .event_bucket_exclusions
                .get(name)
                .expect("同名替换重绑必须登记「替换时仍开放的桶」(缺失 ⇒ 开放桶没登记)");
            assert!(
                markers
                    .iter()
                    .any(|marker| marker.bucket_start == dt("2026-10-21T03:00:00Z")),
                "替换时仍开放的桶必须登记隔离: {:?}",
                saved.event_bucket_exclusions
            );

            // ⑥ 重绑之后新增的事件按既有规则恢复上传。
            env.write_event("2026-10-21T04:30:00Z", "builtin", "default", 10, 5);
            sync_once(&deps).await.unwrap();
            let requests = captured(&server).await;
            let recovered = upload_requests(&requests)
                .iter()
                .flat_map(|request| request.body["buckets"].as_array().unwrap())
                .find(|bucket| bucket["bucket_start"] == "2026-10-21T04:00:00Z")
                .expect("重绑之后的新增事件必须恢复上传");
            assert_eq!(recovered["total_tokens"], 15);
        }

        /// 同上,但边界是**显式历史授权**:显式历史只清普通排除区间,
        /// 归正记录**不得**被提前退休 —— 它仍是「同名替换」的证据,退休
        /// 会让重建文件的既有内容被重新聚合并可能用更小的累计值覆盖
        /// 云端。恢复只走 §11 既有流程(成功同步后重绑 + 清归正),之后
        /// 新增事件按既有规则恢复。
        #[tokio::test]
        async fn minor_recreated_file_resumes_after_explicit_history() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            for now in [
                "2026-10-21T01:10:00Z",
                "2026-10-21T02:10:00Z",
                "2026-10-21T03:40:00Z",
            ] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body("hour", 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let name = "events-2026-10-21.jsonl";
            // ① 落后事件 ⇒ 归正记录(旧 file_id)。
            env.write_event("2026-10-21T00:30:00Z", "builtin", "default", 10, 5);
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            state.events_not_before = Some(dt("2026-10-21T00:50:00Z"));
            state.event_exclusions_captured = true;
            state.cursor = Some(dt("2026-10-21T01:00:00Z"));
            state.bucket_size = Some(UploadBucketSize::Hour);
            env.write_state(&state);
            // 本用例已持代理运行守卫(不可重入)⇒ 直接构造 client,
            // 不能再走 `client_for`(它自己会再取一次守卫)。
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);
            sync_once(&deps).await.unwrap();
            let after_behind = env.state();
            assert_eq!(
                after_behind
                    .event_clock_corrections
                    .get(name)
                    .expect("落后事件必须为旧 file_id 产生归正记录")
                    .len(),
                1,
                "落后事件必须先产生归正记录: {:?}",
                after_behind.event_clock_corrections
            );

            // ② 删除重建同一日文件(新 file_id);新内容比旧文件更长。
            let path = env.usage_dir.join(name);
            std::fs::remove_file(&path).unwrap();
            for minute in [55, 56, 57] {
                env.write_event(
                    &format!("2026-10-21T00:{minute}:00Z"),
                    "builtin",
                    "default",
                    10,
                    5,
                );
            }
            let replacement = std::fs::File::open(&path).unwrap();
            let replacement_id = kaya_core::usage_stats::event_file_id(&replacement).unwrap();
            let replacement_len = replacement.metadata().unwrap().len();
            drop(replacement);

            // ③ 显式历史授权:不得提前退休死归正,也不得登记桶级隔离。
            let engine = Arc::new(UploadEngine::with_emitter(deps.clone(), None));
            let scope = engine.status().history_scope.unwrap();
            engine.backfill_history(&scope).await.unwrap();
            let history = env.state();
            assert_eq!(
                history
                    .event_clock_corrections
                    .get(name)
                    .map_or(0, |list| list.len()),
                1,
                "显式历史不得提前退休死归正: {:?}",
                history.event_clock_corrections
            );
            assert!(
                !history.event_bucket_exclusions.contains_key(name),
                "显式历史不得登记桶级隔离: {:?}",
                history.event_bucket_exclusions
            );

            // ④ 替换轮:重建文件的既有内容按已计数处理,不得重新归属上传。
            let before = captured(&server).await.len();
            sync_once(&deps).await.unwrap();
            let requests = captured(&server).await;
            for request in upload_requests(&requests[before..]) {
                for bucket in request.body["buckets"].as_array().unwrap() {
                    assert_ne!(
                        bucket["bucket_start"], "2026-10-21T00:00:00Z",
                        "重建文件的既有内容不得重新归属上传: {}",
                        request.body
                    );
                }
            }
            // 成功同步后由 §11 重绑流程收口:清旧归正、按当前身份绑定前缀、
            // 登记替换时仍开放的桶。
            let saved = env.state();
            assert!(
                !saved.event_clock_corrections.contains_key(name),
                "成功同步后旧归正由 §11 重绑流程清掉: {:?}",
                saved.event_clock_corrections
            );
            let ranges = saved
                .event_exclusions
                .get(name)
                .expect("同名替换重绑必须按当前身份写入前缀排除区间(缺失 ⇒ 重绑没生效)");
            assert_eq!(ranges.len(), 1);
            assert_eq!(ranges[0].start, 0);
            assert_eq!(ranges[0].end, replacement_len);
            assert_eq!(ranges[0].file_id.as_deref(), Some(replacement_id.as_str()));

            // ⑤ 重绑之后新增的事件按既有规则恢复上传。
            env.write_event("2026-10-21T03:30:00Z", "builtin", "default", 10, 5);
            sync_once(&deps).await.unwrap();
            let requests = captured(&server).await;
            let recovered = upload_requests(&requests)
                .iter()
                .flat_map(|request| request.body["buckets"].as_array().unwrap())
                .find(|bucket| bucket["bucket_start"] == "2026-10-21T03:00:00Z")
                .expect("重绑之后的新增事件必须恢复上传");
            assert_eq!(recovered["total_tokens"], 15);
        }

        /// 删除重建 + **显式历史**:重建文件的既有内容按已计数处理,**不得**
        /// 用更小的累计值覆盖云端已有桶(同设备累计值不得缩小),且**后续
        /// 新增**必须照常恢复上传。
        ///
        /// 根因链(2026-11-11 I-1 复核):
        /// - 旧文件里两条落后时钟事件被归正到桶 `01:00`(窗口下界),
        ///   连同一条窗口内事件,该桶累计 45 token 已上传;
        /// - 旧文件里另有三条事件落在桶 `02:00`,该桶累计 45 token 已上传;
        /// - 文件被外部删除重建(新 file_id、**字节更长**、同桶事件更少);
        /// - 旧归正记录变成「死归正」(永远命不中);
        /// - 若在显式历史边界**提前退休**死归正,聚合侧再也认不出「同名
        ///   替换」⇒ 重建文件的现存字节被**重新聚合**;
        /// - 归正所在桶(被单独隔离)之外的**其它桶**(这里是 `02:00`)只剩
        ///   15 token ⇒ 发出 `02:00 = 15` ⇒ 云端按覆盖语义把已有的 45
        ///   改成 15 ⇒ **同设备累计值变小**(少计 30 token)。
        ///
        /// 契约口径(docs/api/usage-stats.md §11「同名替换」):替换发生时
        /// 「仍开放的桶」后续事件继续隔离,避免缺少旧文件前缀的累计值覆盖
        /// 云端既有值;**后续桶可正常参与聚合**。死归正本身就是持续的替换
        /// 证据 ⇒ 边界**不提前退休**它,恢复只走 §11 既有重绑流程(成功
        /// 同步后按当前身份绑定前缀、登记替换时仍开放的桶、清旧归正),
        /// 之后新增事件按既有规则恢复。
        ///
        /// `with_scan_watermark` 覆盖两种可达状态:
        /// - `true`:状态里有**扫描高水位**(`event_scan_watermarks`)——
        ///   任何成功上传过归正桶的同步都会写它(聚合侧 `observed_event_
        ///   watermarks` ⇒ 成功同步持久化);
        /// - `false`:高水位为 `None` —— **可达**:`start_stable_event_boundary`
        ///   会 `event_scan_watermarks = None` 而**不动**归正记录(身份隔离
        ///   边界的 `starts_boundary` 分支),随后 `backfill_history` 又清空
        ///   普通排除区间 ⇒ 「有归正、无高水位、无排除区间」三无状态成立。
        ///   修复**不得**依赖高水位证据。
        async fn recreated_file_explicit_history_must_not_shrink(with_scan_watermark: bool) {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            for now in [
                "2026-10-21T03:00:00Z",
                "2026-10-21T03:30:00Z",
                "2026-10-21T04:40:00Z",
            ] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body("hour", 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let name = "events-2026-10-21.jsonl";
            // ① 旧文件:两条落后事件(00:30 / 00:45 ⇒ 归正到 01:00)+
            //    一条窗口内事件(01:30)+ 桶 02:00 的三条事件(02:10~02:30)。
            env.write_event("2026-10-21T00:30:00Z", "builtin", "default", 10, 5);
            env.write_event("2026-10-21T00:45:00Z", "builtin", "default", 10, 5);
            env.write_event("2026-10-21T01:30:00Z", "builtin", "default", 10, 5);
            for minute in [10, 20, 30] {
                env.write_event(
                    &format!("2026-10-21T02:{minute}:00Z"),
                    "builtin",
                    "default",
                    10,
                    5,
                );
            }
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            state.events_not_before = Some(dt("2026-10-21T00:50:00Z"));
            state.event_exclusions_captured = true;
            state.cursor = Some(dt("2026-10-21T01:00:00Z"));
            state.bucket_size = Some(UploadBucketSize::Hour);
            env.write_state(&state);
            // 本用例已持代理运行守卫(不可重入)⇒ 直接构造 client。
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);
            sync_once(&deps).await.unwrap();
            let after_first = env.state();
            assert_eq!(
                after_first.event_clock_corrections[name].len(),
                1,
                "两条相邻落后事件必须归正成一条记录"
            );
            let requests = captured(&server).await;
            let first_upload = upload_requests(&requests)
                .into_iter()
                .find(|request| request.path == "/user/usage/tokens/batch")
                .expect("首轮必须上传");
            let first_buckets = first_upload.body["buckets"].as_array().unwrap();
            let first_0100 = first_buckets
                .iter()
                .find(|bucket| bucket["bucket_start"] == "2026-10-21T01:00:00Z")
                .expect("首轮必须上传 01:00 桶");
            assert_eq!(first_0100["total_tokens"], 45, "01:00 桶首轮累计 45");
            let first_0200 = first_buckets
                .iter()
                .find(|bucket| bucket["bucket_start"] == "2026-10-21T02:00:00Z")
                .expect("首轮必须上传 02:00 桶");
            assert_eq!(first_0200["total_tokens"], 45, "02:00 桶首轮累计 45");

            // ② 删除重建同一日文件(新 file_id):字节更长、同桶事件更少。
            //    01:45 落在**已上传的 01:00 桶**(旧值 45,新值只有 15);
            //    02:45 落在**另一个已上传的非空桶 02:00**(旧值 45,新值
            //    只有 15);03:05~03:25 落在后续桶 03:00。
            let path = env.usage_dir.join(name);
            std::fs::remove_file(&path).unwrap();
            env.write_event("2026-10-21T01:45:00Z", "builtin", "default", 10, 5);
            env.write_event("2026-10-21T02:45:00Z", "builtin", "default", 10, 5);
            for minute in [5, 10, 15, 20, 25] {
                env.write_event(
                    &format!("2026-10-21T03:{minute:02}:00Z"),
                    "builtin",
                    "default",
                    10,
                    5,
                );
            }

            // ③ 显式历史授权:只清普通排除区间;死归正**不得**提前退休。
            if !with_scan_watermark {
                // 模拟 `start_stable_event_boundary` 的可达分支:高水位被清空
                // 而归正记录保留 ⇒ 没有高水位时仍须凭归正身份识别同名替换。
                let mut without_watermark = env.state();
                without_watermark.event_scan_watermarks = None;
                env.write_state(&without_watermark);
            }
            let engine = Arc::new(UploadEngine::with_emitter(deps.clone(), None));
            let scope = engine.status().history_scope.unwrap();
            engine.backfill_history(&scope).await.unwrap();

            // ④ 下一轮:不得用更小累计值覆盖已上传的桶;重建文件的既有内容
            //    按已计数处理(不重新归属)。
            let before = captured(&server).await.len();
            sync_once(&deps).await.unwrap();
            let requests = captured(&server).await;
            for request in upload_requests(&requests[before..]) {
                let buckets = request.body["buckets"].as_array().unwrap();
                assert!(
                    buckets
                        .iter()
                        .all(|bucket| bucket["bucket_start"] != "2026-10-21T02:00:00Z"),
                    "02:00 桶已上传 45 token:重建后不得用更小累计值覆盖(同设备累计值不得缩小): {buckets:?}"
                );
            }

            // ⑤ 重绑之后新增的事件按既有规则恢复上传。
            env.write_event("2026-10-21T04:30:00Z", "builtin", "default", 10, 5);
            sync_once(&deps).await.unwrap();
            let requests = captured(&server).await;
            let recovered = upload_requests(&requests)
                .iter()
                .flat_map(|request| request.body["buckets"].as_array().unwrap())
                .find(|bucket| bucket["bucket_start"] == "2026-10-21T04:00:00Z")
                .expect("重绑之后的新增事件必须恢复上传");
            assert_eq!(recovered["total_tokens"], 15);
        }

        /// 有扫描高水位时的同名替换 + 显式历史:不得用更小累计值覆盖。
        #[tokio::test]
        async fn minor_explicit_history_after_recreated_file_must_not_shrink_bucket() {
            recreated_file_explicit_history_must_not_shrink(true).await;
        }

        /// **无**扫描高水位(`event_scan_watermarks = None`,可达分支)时的
        /// 同名替换 + 显式历史:同样不得用更小累计值覆盖 ⇒ 修复不得依赖
        /// 高水位证据。
        #[tokio::test]
        async fn minor_explicit_history_without_scan_watermark_must_not_shrink_bucket() {
            recreated_file_explicit_history_must_not_shrink(false).await;
        }

        /// 新授权后的普通同步轮:当前**开放桶**(与死归正所在桶不同)在
        /// 文件重建后不得用更小的累计值覆盖云端既有值。
        ///
        /// 开放桶在 §11 重绑流程里被登记为隔离(替换时仍开放的桶,后续
        /// 事件继续隔离)⇒ 它本来就受保护;若边界提前退休死归正,「同名
        /// 替换」的证据消失 ⇒ 重建文件被重新聚合 ⇒ 开放桶只剩更小的
        /// 累计值 ⇒ 云端按覆盖语义写小 ⇒ 少计。
        #[tokio::test]
        async fn minor_recreated_file_open_bucket_must_not_shrink() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            for now in [
                "2026-10-21T01:10:00Z",
                "2026-10-21T02:10:00Z",
                "2026-10-21T03:30:00Z",
                "2026-10-21T03:50:00Z",
                "2026-10-21T04:40:00Z",
            ] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body("hour", 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let name = "events-2026-10-21.jsonl";
            // ① 窗口内事件 ⇒ 建立扫描基线(物理高水位)。
            env.write_event("2026-10-21T00:30:00Z", "builtin", "default", 10, 5);
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.cursor = Some(dt("2026-10-21T00:00:00Z"));
            state.bucket_size = Some(UploadBucketSize::Hour);
            env.write_state(&state);
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);
            sync_once(&deps).await.unwrap();

            // ② 追加一条落后时钟事件 ⇒ 产生归正记录(旧 file_id,桶 01:00)。
            env.write_event("2026-10-21T00:45:00Z", "builtin", "default", 10, 5);
            sync_once(&deps).await.unwrap();
            assert_eq!(
                env.state().event_clock_corrections[name].len(),
                1,
                "落后事件必须先产生归正记录"
            );

            // ③ 开放桶(coverage 03:30 ⇒ 桶 03:00)累计 45 token 已上传。
            for minute in [5, 10, 15] {
                env.write_event(
                    &format!("2026-10-21T03:{minute:02}:00Z"),
                    "builtin",
                    "default",
                    10,
                    5,
                );
            }
            sync_once(&deps).await.unwrap();
            let requests = captured(&server).await;
            let open_bucket = upload_requests(&requests)
                .iter()
                .flat_map(|request| request.body["buckets"].as_array().unwrap())
                .find(|bucket| bucket["bucket_start"] == "2026-10-21T03:00:00Z")
                .expect("开放桶必须先上传");
            assert_eq!(open_bucket["total_tokens"], 45, "开放桶首轮累计 45");

            // ④ 删除重建同一日文件(新 file_id、字节更长):开放桶里只剩
            //    一条事件(15 token),归正所在桶(01:00)与另一个桶(02:00)
            //    也各有少量事件。
            let path = env.usage_dir.join(name);
            std::fs::remove_file(&path).unwrap();
            for minute in [45, 50, 55] {
                env.write_event(
                    &format!("2026-10-21T01:{minute}:00Z"),
                    "builtin",
                    "default",
                    10,
                    5,
                );
            }
            for minute in [0, 5] {
                env.write_event(
                    &format!("2026-10-21T02:{minute:02}:00Z"),
                    "builtin",
                    "default",
                    10,
                    5,
                );
            }
            env.write_event("2026-10-21T03:20:00Z", "builtin", "default", 10, 5);

            // ⑤ 新授权(同账号关闭 → 重开)。
            let mut state = env.state();
            disable_toggle(
                &mut state,
                dt("2026-10-21T03:40:00Z"),
                UploadBucketSize::Hour,
            );
            let offsets = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            enable_after_consent_with_coverage(
                &mut state,
                "user-a",
                dt("2026-10-21T03:40:00Z"),
                UploadBucketSize::Hour,
                Some(coverage_fixture(
                    UploadBucketSize::Hour,
                    90,
                    "2026-10-21T03:40:00Z",
                )),
                &offsets,
            );
            env.write_state(&state);

            // ⑥ 授权后的普通同步轮:开放桶(03:00)云端已有 45 token,重建后
            //    不得用更小的累计值覆盖(同设备累计值不得缩小)。
            let before = captured(&server).await.len();
            sync_once(&deps).await.unwrap();
            let requests = captured(&server).await;
            for request in upload_requests(&requests[before..]) {
                let buckets = request.body["buckets"].as_array().unwrap();
                assert!(
                    buckets
                        .iter()
                        .all(|bucket| bucket["bucket_start"] != "2026-10-21T03:00:00Z"),
                    "开放桶已上传 45 token:重建后不得用更小累计值覆盖(同设备累计值不得缩小): {buckets:?}"
                );
            }

            // ⑦ 重绑之后新增的事件按既有规则恢复上传。
            env.write_event("2026-10-21T04:30:00Z", "builtin", "default", 10, 5);
            sync_once(&deps).await.unwrap();
            let requests = captured(&server).await;
            let recovered = upload_requests(&requests)
                .iter()
                .flat_map(|request| request.body["buckets"].as_array().unwrap())
                .find(|bucket| bucket["bucket_start"] == "2026-10-21T04:00:00Z")
                .expect("重绑之后的新增事件必须恢复上传");
            assert_eq!(recovered["total_tokens"], 15);
        }

        /// 大量**连续**归正事件:落盘状态必须保持有界(相邻同桶归正合并成
        /// 一条 span),且聚合结果与逐条归正等价。
        ///
        /// 断言只看**条数与序列化体积**(不做墙钟性能断言)。
        #[tokio::test]
        async fn minor_many_consecutive_corrections_keep_state_bounded() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            expect_json(
                &server,
                "GET",
                "/user/usage/tokens/coverage",
                coverage_body("hour", 90, "2026-10-21T01:10:00Z"),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            state.events_not_before = Some(dt("2026-10-21T00:10:00Z"));
            state.event_exclusions_captured = true;
            state.cursor = Some(dt("2026-10-21T01:00:00Z"));
            state.bucket_size = Some(UploadBucketSize::Hour);
            env.write_state(&state);
            const EVENTS: usize = 2000;
            for _ in 0..EVENTS {
                env.write_event("2026-10-20T23:50:00Z", "builtin", "default", 10, 5);
            }
            // 本用例已持代理运行守卫(不可重入)⇒ 直接构造 client,
            // 不能再走 `client_for`(它自己会再取一次守卫)。
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);
            sync_once(&deps).await.unwrap();

            // 聚合结果:全部落后事件归入同一个固定桶。
            let requests = captured(&server).await;
            let uploads = upload_requests(&requests);
            assert_eq!(uploads.len(), 1);
            let buckets = uploads[0].body["buckets"].as_array().unwrap();
            assert_eq!(buckets.len(), 1);
            assert_eq!(buckets[0]["bucket_start"], "2026-10-21T01:00:00Z");
            assert_eq!(buckets[0]["total_tokens"], (EVENTS * 15) as u64);
            assert_eq!(buckets[0]["requests"], EVENTS as u64);

            // 落盘状态:相邻同桶归正合并成一条 span ⇒ 条数与体积有界。
            let saved = env.state();
            let corrections = &saved.event_clock_corrections["events-2026-10-20.jsonl"];
            assert_eq!(
                corrections.len(),
                1,
                "连续同桶归正必须合并成一条 span: {}",
                corrections.len()
            );
            assert_eq!(corrections[0].bucket_start, dt("2026-10-21T01:00:00Z"));
            let state_bytes = std::fs::read(&env.state_file).unwrap();
            assert!(
                state_bytes.len() < 8 * 1024,
                "状态文件体积必须有界: {} 字节",
                state_bytes.len()
            );
        }

        #[tokio::test]
        async fn sync_identity_toggle_excludes_disabled_interval_without_losing_neighbors() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            expect_json(
                &server,
                "GET",
                "/user/usage/tokens/coverage",
                coverage_body("hour", 90, "2026-10-25T11:30:00Z"),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(2, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            state.events_not_before = Some(dt("2026-10-25T08:20:00Z"));
            state.event_exclusions_captured = true;
            state.cursor = Some(dt("2026-10-25T09:00:00Z"));
            state.bucket_size = Some(UploadBucketSize::Hour);
            env.write_state(&state);
            env.write_event("2026-10-25T09:10:00Z", "builtin", "default", 10, 5);

            let disabled_at = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            disable_toggle_with_offsets(
                &mut state,
                dt("2026-10-25T09:20:00Z"),
                UploadBucketSize::Hour,
                Some(disabled_at),
            );
            env.write_state(&state);
            env.write_event("2026-10-25T10:15:00Z", "builtin", "default", 10, 5);
            let reopened_at = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            enable_after_consent_with_coverage(
                &mut state,
                "user-a",
                dt("2026-10-25T11:05:00Z"),
                UploadBucketSize::Hour,
                Some(coverage_fixture(
                    UploadBucketSize::Hour,
                    90,
                    "2026-10-25T11:05:00Z",
                )),
                &reopened_at,
            );
            env.write_state(&state);
            env.write_event("2026-10-25T11:10:00Z", "builtin", "default", 10, 5);
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps = env.deps(client, Arc::new(FakeSession::single("user-a")));

            sync_once(&deps).await.unwrap();
            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 1);
            let buckets = uploads[0].body["buckets"].as_array().unwrap();
            let starts: Vec<&str> = buckets
                .iter()
                .map(|bucket| bucket["bucket_start"].as_str().unwrap())
                .collect();
            assert_eq!(starts, vec!["2026-10-25T09:00:00Z", "2026-10-25T11:00:00Z"]);
            assert_eq!(
                buckets
                    .iter()
                    .map(|bucket| bucket["total_tokens"].as_u64().unwrap())
                    .sum::<u64>(),
                30
            );
        }

        #[tokio::test]
        async fn sync_suppressed_bucket_change_waits_for_complete_server_bucket() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "day",
                    90,
                    "2026-10-25T09:20:00Z",
                )))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "day",
                    90,
                    "2026-10-26T00:30:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            state.events_not_before = Some(dt("2026-10-25T08:20:00Z"));
            state.cursor = Some(dt("2026-10-25T09:00:00Z"));
            state.bucket_size = Some(UploadBucketSize::Hour);
            env.write_state(&state);
            env.write_event("2026-10-25T09:10:00Z", "builtin", "default", 10, 5);
            env.write_event("2026-10-26T00:10:00Z", "builtin", "default", 10, 5);
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps = env.deps(client, Arc::new(FakeSession::single("user-a")));

            sync_once(&deps).await.unwrap();
            let boundary = env.state();
            assert_eq!(boundary.cursor, Some(dt("2026-10-26T00:00:00Z")));
            assert_eq!(boundary.bucket_size, Some(UploadBucketSize::Day));
            assert!(upload_requests(&captured(&server).await).is_empty());

            sync_once(&deps).await.unwrap();
            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 1);
            let buckets = uploads[0].body["buckets"].as_array().unwrap();
            assert_eq!(buckets.len(), 1);
            assert_eq!(buckets[0]["bucket_start"], "2026-10-26T00:00:00Z");
            assert_eq!(buckets[0]["total_tokens"], 15);
        }

        #[tokio::test]
        async fn minor_uploaded_bucket_survives_real_v1_conversion_stable_device() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            expect_json(
                &server,
                "GET",
                "/user/usage/tokens/coverage",
                coverage_body("hour", 90, "2026-10-25T12:30:00Z"),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;
            let env = SyncEnv::new();
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.bucket_size = Some(UploadBucketSize::Hour);
            state.cursor = Some(dt("2026-10-25T08:00:00Z"));
            env.write_state(&state);
            env.write_event("2026-10-25T08:10:00Z", "builtin", "default", 10, 5);
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps = env.deps(client, Arc::new(FakeSession::single("user-a")));
            sync_once(&deps).await.unwrap();
            let old_device = env.state().device_id;
            // 真正写入旧schema，再由生产load_or_migrate转换；此前mock云已收到15。
            let mut legacy = serde_json::to_value(env.state()).unwrap();
            legacy["version"] = json!(1);
            legacy.as_object_mut().unwrap().remove("evidence_epoch");
            std::fs::write(&env.state_file, serde_json::to_vec(&legacy).unwrap()).unwrap();
            sync_once(&deps).await.unwrap();
            assert_eq!(
                upload_requests(&captured(&server).await).len(),
                1,
                "未重新同意零摄入"
            );
            let mut state = env.state();
            assert_eq!(state.version, STATE_VERSION);
            assert!(state.device_boundary_pending);
            assert_eq!(state.device_id, old_device);
            // 本机从旧游标 08:00 回拨到 07:25；即使首个云端 coverage 延迟到
            // 12:30，也必须按云端边界重定基，不能重传旧 08:10 事件。
            enable_after_consent(
                &mut state,
                "user-a",
                dt("2026-10-25T07:25:00Z"),
                UploadBucketSize::Hour,
            );
            assert_eq!(state.device_id, old_device, "legacy 迁移不换设备 id");
            assert_eq!(state.last_sync_at, None, "legacy 新授权不得沿用旧成功时间");
            env.write_state(&state);
            env.write_event("2026-10-25T08:30:00Z", "builtin", "default", 20, 10);
            sync_once(&deps).await.unwrap();
            let boundary = env.state();
            assert_eq!(
                boundary.cursor,
                Some(dt("2026-10-25T13:00:00Z")),
                "沿用旧游标的授权必须由首个云端 coverage 重定基"
            );
            assert!(!boundary.device_boundary_pending);
            assert_eq!(
                upload_requests(&captured(&server).await).len(),
                1,
                "新-only 授权不上传边界桶的半截累计值"
            );

            // 用户随后明确授权完整历史：同一 device_id 重发完整累计桶，
            // 云端 upsert 覆盖旧值，不产生另一台设备的重复历史。
            let mut history = boundary;
            history.backfill_suppressed = false;
            history.backfill_suppression_reason = None;
            history.backfill_done = false;
            history.events_not_before = None;
            history.event_exclusions.clear();
            history.event_exclusions_captured = false;
            history.event_clock_corrections.clear();
            env.write_state(&history);
            sync_once(&deps).await.unwrap();
            // 回填成功后游标回到云端当前桶；下一轮没有新事件则不重发旧桶。
            sync_once(&deps).await.unwrap();
            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 2);
            let totals: Vec<u64> = uploads
                .iter()
                .map(|r| r.body["buckets"][0]["total_tokens"].as_u64().unwrap())
                .collect();
            assert_eq!(totals, vec![15, 45]);
            assert_eq!(uploads[0].body["device_id"], old_device);
            assert_eq!(uploads[1].body["device_id"], old_device);
            let mut cloud_totals = std::collections::BTreeMap::new();
            for req in uploads {
                cloud_totals.insert(
                    req.body["device_id"].as_str().unwrap(),
                    req.body["buckets"][0]["total_tokens"].as_u64().unwrap(),
                );
            }
            assert_eq!(
                cloud_totals.values().sum::<u64>(),
                45,
                "同一 device 覆盖为完整累计值，不留下另一份历史"
            );
            assert_eq!(env.state().device_id, old_device);
        }

        #[tokio::test]
        async fn minor_aggregate_local_uses_injected_deployment() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let env = SyncEnv::new();
            for tag in [
                None,
                Some("cn"),
                Some("intl"),
                Some("local"),
                Some("unknown"),
            ] {
                let mut event = json!({"ts":"2026-10-25T08:10:00Z", "source":"chat", "agent":"chat", "provider_id":"builtin", "model_id":"default", "total_tokens":15});
                if let Some(tag) = tag {
                    event["deployment"] = json!(tag);
                }
                env.write_raw("2026-10-25", &event.to_string());
            }
            let client = Arc::new(
                CloudClient::new(
                    "http://127.0.0.1:1",
                    Arc::new(FakeTokens::new(&["test-jwt"])),
                )
                .unwrap(),
            );
            let mut deps = env.deps(client, Arc::new(FakeSession::single("user-a")));
            deps.deployment = kaya_core::usage_stats::UsageDeployment::Intl;
            let state = env.state();
            let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:20:00Z");
            let window = next_window(&state, &cov, cov.server_time);
            let aggregate = aggregate_local(&deps, &state, &window, &cov).await.unwrap();
            assert_eq!(
                aggregate
                    .buckets
                    .iter()
                    .map(|b| b.total_tokens)
                    .sum::<u64>(),
                30
            );
        }

        #[tokio::test]
        async fn minor_zero_retention_has_no_future_clock_wait() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    0,
                    "2026-10-25T08:20:00Z",
                )))
                .mount(&server)
                .await;
            let env = SyncEnv::new();
            env.write_event("2026-10-25T08:10:00Z", "builtin", "default", 10, 5);
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let deps = env.deps(client, Arc::new(FakeSession::single("user-a")));
            let before = env.state();
            let out = sync_once(&deps).await.unwrap();
            assert_eq!(out.waiting_until, None);
            assert_eq!(out.skipped, None);
            assert_eq!(out.batches_sent, 0);
            assert_eq!(env.state(), before);
            assert_eq!(captured(&server).await.len(), 1);
        }

        /// 游标**领先**云端时间(关开关 / 换账号 / 撤销后重新同意留下的
        /// 未来水位)⇒ 窗口为空 ⇒ 本轮**跳过**。
        ///
        /// 跳过时:不得注册设备、不得 ingest、不得推进游标(游标**单调
        /// 不减**,不得被拉回云端时间 —— 拉回会把关闭期间的事件补传)。
        #[tokio::test]
        async fn sync_cursor_ahead_of_server_time_is_skipped_without_register_or_ingest() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&server)
                .await;

            let env = SyncEnv::new();
            let mut st = fresh_state("user-a");
            // 游标领先云端时间 1 小时(关开关 / 换账号后的未来水位)。
            st.cursor = Some(dt("2026-10-25T09:00:00Z"));
            st.backfill_done = true;
            st.bucket_size = Some(UploadBucketSize::Hour); // 粒度一致 ⇒ 不走回填
            env.write_state(&st);
            env.write_event("2026-10-25T08:30:00Z", "builtin", "default", 10, 5);

            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            let out = sync_once(&deps).await.unwrap();
            assert_eq!(out.skipped, Some("cursor_ahead"), "游标领先 ⇒ 本轮跳过");
            assert_eq!(out.batches_sent, 0, "跳过不得发批");
            assert_eq!(out.buckets_sent, 0, "跳过不得发桶");

            let reqs = captured(&server).await;
            assert!(
                !reqs.iter().any(|r| r.path == "/user/devices"),
                "跳过时不得注册设备"
            );
            assert_eq!(upload_requests(&reqs).len(), 0, "跳过时不得 ingest");

            assert_eq!(
                env.state().cursor,
                Some(dt("2026-10-25T09:00:00Z")),
                "跳过时不得推进游标(也不得把游标拉回云端时间)"
            );
        }

        #[tokio::test]
        async fn sync_discarded_buckets_are_not_a_failure() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(0, json!([{"index":0,"reason":"cleared"}])),
            )
            .await;

            let env = SyncEnv::new();
            env.write_event("2026-10-25T07:30:00Z", "builtin", "default", 10, 5);
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            let out = sync_once(&deps).await.unwrap();
            assert_eq!(out.batches_sent, 1);
            assert_eq!(out.discarded, 1);
            assert_eq!(
                env.state().cursor,
                Some(dt("2026-10-25T08:00:00Z")),
                "discarded 不算失败,游标照常推进"
            );
        }

        #[tokio::test]
        async fn sync_account_switch_aborts_and_does_not_write_back() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(500, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            let start = dt("2026-09-25T08:00:00Z");
            for i in 0..504i64 {
                let ts = start + chrono::Duration::hours(i);
                env.write_event(
                    &ts.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    "builtin",
                    "default",
                    10,
                    5,
                );
            }
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            // 账号序列:开始 → 取 token 后 → 注册前 → 第一批前 = user-a;
            // 第二批前 = user-b(中途换账号)。
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::new(&[
                Some("user-a"),
                Some("user-a"),
                Some("user-a"),
                Some("user-a"),
                Some("user-b"),
            ]));
            let deps = env.deps(client, session);

            let err = sync_once(&deps).await.unwrap_err();
            assert_eq!(err, UploadError::Permanent(GEN_ACCOUNT_CHANGED));
            assert_eq!(env.state().cursor, None, "换账号后旧结果不得写回新状态");
            let reqs = captured(&server).await;
            assert_eq!(upload_requests(&reqs).len(), 1, "账号已变必须零后续批");
        }

        /// I1:账号在「聚合后 / 注册前」变化 ⇒ **设备注册**与摄入都必须
        /// 零发送(注册也是云端写操作,会把旧设备状态注册到新账号)。
        #[tokio::test]
        async fn sync_account_change_before_register_sends_no_registration_and_no_ingest() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            env.write_event("2026-10-25T07:30:00Z", "builtin", "default", 10, 5);
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            // 账号序列:开始 → 取 token 后 = user-a;注册前 = user-b。
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::new(&[
                Some("user-a"),
                Some("user-a"),
                Some("user-b"),
            ]));
            let deps = env.deps(client, session);

            let err = sync_once(&deps).await.unwrap_err();
            assert_eq!(err, UploadError::Permanent(GEN_ACCOUNT_CHANGED));
            let reqs = captured(&server).await;
            assert_eq!(upload_requests(&reqs).len(), 0, "账号已变 ⇒ 零摄入");
            assert!(
                !reqs.iter().any(|r| r.path == "/user/devices"),
                "账号已变 ⇒ 设备注册也必须零发送: {:?}",
                reqs.iter().map(|r| r.path.clone()).collect::<Vec<_>>()
            );
            assert_eq!(env.state().cursor, None, "换账号后旧结果不得写回新状态");
        }

        // ── 取消闸的窄窗口(第三轮 review 修复)────────────────────────────
        //
        // 「关闭上传」的取消闸此前只在**大边界**观察(取 token 前 /
        // coverage 后 / 聚合后 / 最终写回前)。两个窄窗口漏了:
        // - **代际复核(await)期间**用户点了关闭 ⇒ 复核通过后仍会继续
        //   **注册设备**(一次云端写操作);
        // - **最终写回前**的复核期间用户点了关闭 ⇒ 游标照样被推进
        //   (取消不是成功同步 ⇒ 不得推进游标)。
        //
        // seam:云端应答前递增「阶段计数」,会话源在**该阶段之后的下一次
        // 账号复核**(代际复核)时置位取消闸 —— 精确落在上述两个窄窗口里。

        /// 应答前递增「阶段计数」的替身(取消闸 seam)。
        ///
        /// 阶段 1 = coverage 已应答;阶段 2 = 摄入批次已应答。计数在
        /// **应答发出之前**递增 ⇒ 客户端收到响应后必然看得到新阶段。
        struct PhaseResponder {
            phase: Arc<AtomicUsize>,
            value: usize,
            body: serde_json::Value,
        }

        impl wiremock::Respond for PhaseResponder {
            fn respond(&self, _request: &wiremock::Request) -> wiremock::ResponseTemplate {
                self.phase.store(self.value, Ordering::SeqCst);
                wiremock::ResponseTemplate::new(200).set_body_json(self.body.clone())
            }
        }

        /// 会话源:在「云端已应答到某阶段」之后的**下一次**账号复核
        /// (代际复核)时置位进程内取消闸 —— 模拟用户在复核窗口里点了
        /// 「关闭上传」。
        struct CancelFlipSession {
            phase: Arc<AtomicUsize>,
            threshold: usize,
            cancel: Arc<AtomicBool>,
            flipped: AtomicBool,
        }

        impl CancelFlipSession {
            fn new(phase: Arc<AtomicUsize>, threshold: usize, cancel: Arc<AtomicBool>) -> Self {
                Self {
                    phase,
                    threshold,
                    cancel,
                    flipped: AtomicBool::new(false),
                }
            }
        }

        #[async_trait]
        impl SessionSource for CancelFlipSession {
            async fn account_id(&self) -> Option<String> {
                if !self.flipped.load(Ordering::SeqCst)
                    && self.phase.load(Ordering::SeqCst) >= self.threshold
                {
                    self.flipped.store(true, Ordering::SeqCst);
                    self.cancel.store(true, Ordering::SeqCst);
                }
                Some("user-a".to_string())
            }

            fn platform(&self) -> &'static str {
                "macos"
            }

            fn app_version(&self) -> String {
                "3.2.1".to_string()
            }

            fn login_epoch(&self) -> u64 {
                0
            }
        }

        /// 阶段计数 + 取消闸可控的依赖(其余与 [`SyncEnv::deps`] 同款)。
        fn cancel_flip_deps(
            env: &SyncEnv,
            client: Arc<CloudClient>,
            phase: Arc<AtomicUsize>,
            threshold: usize,
            cancel: Arc<AtomicBool>,
        ) -> SyncDeps {
            let session: Arc<dyn SessionSource> =
                Arc::new(CancelFlipSession::new(phase, threshold, cancel.clone()));
            SyncDeps {
                deployment: kaya_core::usage_stats::UsageDeployment::Cn,
                client,
                session,
                state_path: env.state_file.clone(),
                lock_path: env.lock_file.clone(),
                legacy_state_path: env.state_file.with_extension("legacy.json"),
                usage_dir: env.usage_dir.clone(),
                model_library_path: env.model_file.clone(),
                log_dir: Some(env.log_dir.clone()),
                cancel,
                mutate_attempts: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            }
        }

        /// 「注册前」窄窗口:coverage 已应答后的下一次复核(注册前的那次)
        /// 期间用户点了关闭 ⇒ 设备注册与摄入都必须零发送。
        #[tokio::test]
        async fn sync_cancel_before_device_register_sends_no_registration_and_no_ingest() {
            let server = MockServer::start().await;
            let phase = Arc::new(AtomicUsize::new(0));
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(PhaseResponder {
                    phase: phase.clone(),
                    value: 1,
                    body: coverage_body("hour", 180, "2026-10-25T09:00:00Z"),
                })
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            env.write_state(&enabled_state("user-a"));
            env.write_event("2026-10-25T08:30:00Z", "builtin", "default", 10, 5);
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let cancel = Arc::new(AtomicBool::new(false));
            let deps = cancel_flip_deps(&env, client, phase.clone(), 1, cancel.clone());

            let out = sync_once(&deps).await.unwrap();
            assert_eq!(out.skipped, Some(CANCELLED_SKIP), "被取消 ⇒ 跳过收尾");
            assert!(cancel.load(Ordering::SeqCst), "取消闸必须已置位");
            let reqs = captured(&server).await;
            assert!(
                !reqs.iter().any(|r| r.path == "/user/devices"),
                "取消后不得再注册设备: {:?}",
                reqs.iter().map(|r| r.path.clone()).collect::<Vec<_>>()
            );
            assert_eq!(
                upload_requests(&reqs).len(),
                0,
                "取消后不得再摄入: {:?}",
                reqs.iter().map(|r| r.path.clone()).collect::<Vec<_>>()
            );
            assert_eq!(
                env.state().cursor,
                Some(dt("2026-10-25T08:00:00Z")),
                "取消不是成功同步 ⇒ 游标不得推进"
            );
        }

        /// 「写回游标前」窄窗口:摄入已应答后的下一次复核(最终写回前的那
        /// 次)期间用户点了关闭 ⇒ 本轮以跳过收尾,游标**不得**写回。
        #[tokio::test]
        async fn sync_cancel_before_cursor_write_skips_cursor_write() {
            let server = MockServer::start().await;
            let phase = Arc::new(AtomicUsize::new(0));
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(PhaseResponder {
                    phase: phase.clone(),
                    value: 1,
                    body: coverage_body("hour", 180, "2026-10-25T09:00:00Z"),
                })
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(PhaseResponder {
                    phase: phase.clone(),
                    value: 2,
                    body: ingest_body(1, json!([])),
                })
                .mount(&server)
                .await;

            let env = SyncEnv::new();
            env.write_state(&enabled_state("user-a"));
            env.write_event("2026-10-25T08:30:00Z", "builtin", "default", 10, 5);
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let cancel = Arc::new(AtomicBool::new(false));
            let deps = cancel_flip_deps(&env, client, phase.clone(), 2, cancel.clone());

            let out = sync_once(&deps).await.unwrap();
            assert_eq!(out.skipped, Some(CANCELLED_SKIP), "被取消 ⇒ 跳过收尾");
            assert!(cancel.load(Ordering::SeqCst), "取消闸必须已置位");
            let reqs = captured(&server).await;
            assert_eq!(
                upload_requests(&reqs).len(),
                1,
                "取消发生在写入前 ⇒ 摄入已发出(证明窗口位置正确)"
            );
            assert_eq!(
                env.state().cursor,
                Some(dt("2026-10-25T08:00:00Z")),
                "取消不是成功同步 ⇒ 游标不得写回"
            );
            // 本 fixture 用 `builtin`(不产生本地供应商映射)⇒ provider
            // 映射恒为空;本地 `p_` 供应商的首见映射改在首个 ingest **之前**
            // 落盘(与游标推进解耦),取消不影响它 —— 见
            // `sync_provider_mapping_is_persisted_before_first_ingest`。
            assert!(
                env.state().provider_keys.is_empty(),
                "builtin 不产生 provider 映射"
            );
        }

        #[tokio::test]
        async fn sync_provider_mapping_is_cached_and_reused() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:00:00Z",
                )))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T09:00:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            env.write_model_library(&[("p_aaaa1111", Some("deepseek"))]);
            env.write_event("2026-10-25T07:30:00Z", "p_aaaa1111", "m1", 10, 5);
            env.write_event("2026-10-25T08:30:00Z", "p_aaaa1111", "m1", 10, 5);
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            sync_once(&deps).await.unwrap();
            assert_eq!(
                env.state()
                    .provider_keys
                    .get("p_aaaa1111")
                    .map(|s| s.as_str()),
                Some("preset:deepseek"),
                "首次映射随游标落盘"
            );

            // 供应商被删掉 / 改了 preset:同一 p_ id 仍用首次缓存的 provider_key。
            env.write_model_library(&[("p_aaaa1111", Some("other"))]);
            sync_once(&deps).await.unwrap();

            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 2);
            assert_eq!(
                uploads[0].body["buckets"][0]["provider_key"],
                "preset:deepseek"
            );
            assert_eq!(
                uploads[1].body["buckets"][0]["provider_key"], "preset:deepseek",
                "缓存值优先,不得因 preset 变化改维度"
            );
        }

        /// 首见 provider 映射必须在**首个 ingest 之前**落盘(与游标推进
        /// 解耦):部分批次已被服务端接受后失败 / 取消时,映射已在盘上 ——
        /// 之后用户改 preset / 删库再重试,重发同一旧桶也**不得换供应商
        /// 维度**(换维度 = 服务端重复计数)。
        #[tokio::test]
        async fn sync_provider_mapping_is_persisted_before_first_ingest() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:00:00Z",
                )))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T09:00:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            // 第一轮:ingest 失败(500 ⇒ 可重试);第二轮照常成功。
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/backfill"))
                .respond_with(
                    ResponseTemplate::new(500).set_body_json(
                        json!({"code":500,"error":"internal_error","message":"boom"}),
                    ),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            env.write_model_library(&[("p_aaaa1111", Some("deepseek"))]);
            env.write_event("2026-10-25T07:30:00Z", "p_aaaa1111", "m1", 10, 5);
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            // 第一轮失败:游标不推进,但首见映射**已经落盘**。
            let err = sync_once(&deps).await.unwrap_err();
            assert_eq!(err, UploadError::Network);
            assert_eq!(env.state().cursor, None, "失败不得推进游标");
            assert_eq!(
                env.state()
                    .provider_keys
                    .get("p_aaaa1111")
                    .map(|s| s.as_str()),
                Some("preset:deepseek"),
                "首见映射必须在首个 ingest 之前落盘(与游标推进解耦)"
            );

            // 用户随后改了 preset:重发同一旧桶仍用首次缓存的维度。
            env.write_model_library(&[("p_aaaa1111", Some("other"))]);
            sync_once(&deps).await.unwrap();

            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 2, "失败轮 1 批 + 重试轮 1 批");
            assert_eq!(
                uploads[1].body["buckets"][0]["provider_key"], "preset:deepseek",
                "改 preset 后重试不得换供应商维度"
            );
        }

        /// 失败轮不得覆盖锚:边界已落盘新粒度 + 首见映射 RMW 已写盘 + ingest 500,
        /// 盘上锚必须仍是**上一次成功**的 Day(provider 映射的读改写会整份重写
        /// 状态文件,不能顺手把新粒度写成锚)。
        #[tokio::test]
        async fn minor_ingest_failure_after_provider_mapping_keeps_anchor() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let server = MockServer::start().await;
            for now in ["2026-10-25T09:20:00Z", "2026-10-25T09:35:00Z"] {
                Mock::given(method("GET"))
                    .and(url_path("/user/usage/tokens/coverage"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(coverage_body("hour", 90, now)),
                    )
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            // 第一轮 ingest 500(可重试);重试轮成功。
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(
                    ResponseTemplate::new(500).set_body_json(
                        json!({"code":500,"error":"internal_error","message":"boom"}),
                    ),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            env.write_model_library(&[("p_aaaa1111", Some("deepseek"))]);
            env.write_event("2026-10-25T09:05:00Z", "p_aaaa1111", "m1", 10, 5);
            let baseline = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            let mut state = fresh_state("user-a");
            state.backfill_done = true;
            state.bucket_size = Some(UploadBucketSize::Day);
            state.last_success_bucket_size = Some(UploadBucketSize::Day);
            state.last_sync_at = Some(dt("2026-10-25T08:00:00Z"));
            state.cursor = Some(dt("2026-10-25T00:00:00Z"));
            state.event_scan_watermarks = Some(baseline);
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            state.event_exclusions_captured = true;
            state.events_not_before = Some(dt("2026-10-20T00:00:00Z"));
            env.write_state(&state);
            let client = Arc::new(
                CloudClient::new(&server.uri(), Arc::new(FakeTokens::new(&["test-jwt"]))).unwrap(),
            );
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            // ① 边界轮:Hour 落盘 → 首见映射 RMW 落盘 → ingest 500 整轮失败。
            assert_eq!(sync_once(&deps).await.unwrap_err(), UploadError::Network);
            let failed = env.state();
            assert_eq!(
                failed.bucket_size,
                Some(UploadBucketSize::Hour),
                "边界粒度已落盘(这正是危险点)"
            );
            assert_eq!(
                failed.last_success_bucket_size,
                Some(UploadBucketSize::Day),
                "RMW 重写与 ingest 失败都不得把锚改成未成功的 Hour"
            );
            assert_eq!(
                failed.cursor,
                Some(dt("2026-10-25T00:00:00Z")),
                "失败不得推进游标"
            );
            assert_eq!(
                failed
                    .provider_keys
                    .get("p_aaaa1111")
                    .map(|key| key.as_str()),
                Some("preset:deepseek"),
                "首见映射仍按既有语义在首个 ingest 之前落盘"
            );

            // ② 重试轮成功:锚才随成功前进到 Hour。
            sync_once(&deps).await.unwrap();
            let synced = env.state();
            assert_eq!(
                synced.last_success_bucket_size,
                Some(UploadBucketSize::Hour),
                "只有真正成功的一轮才推进锚"
            );
            assert_eq!(synced.cursor, Some(dt("2026-10-25T09:00:00Z")));
        }

        #[tokio::test]
        async fn sync_disabled_or_mismatched_account_does_zero_network() {
            let server = MockServer::start().await;
            let (client, tokens) = client_for(&server, &["test-jwt"]);

            // 未开启(未同意)。
            let env = SyncEnv::new();
            let mut st = fresh_state("user-a");
            st.enabled = false;
            env.write_state(&st);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let out = sync_once(&env.deps(client.clone(), session)).await.unwrap();
            assert_eq!(out.skipped, Some("not_consented"));
            assert_eq!(out.batches_sent, 0);

            // 未登录。
            let env2 = SyncEnv::new();
            let session2: Arc<dyn SessionSource> = Arc::new(FakeSession::new(&[None]));
            let out = sync_once(&env2.deps(client.clone(), session2))
                .await
                .unwrap();
            assert_eq!(out.skipped, Some("not_logged_in"));

            // 账号不匹配。
            let env3 = SyncEnv::new();
            let session3: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-b"));
            let out = sync_once(&env3.deps(client.clone(), session3))
                .await
                .unwrap();
            assert_eq!(out.skipped, Some("account_mismatch"));

            assert!(captured(&server).await.is_empty(), "闸门拦下时零网络");
            assert!(tokens.calls().is_empty(), "闸门拦下时不得取 token");
        }

        #[tokio::test]
        async fn sync_model_library_read_failure_uploads_nothing() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            env.write_event("2026-10-25T07:30:00Z", "builtin", "default", 10, 5);
            // 模型库损坏(providers 不是数组)⇒ 读失败 ⇒ 零上传。
            std::fs::write(
                &env.model_file,
                br#"{"version":2,"providers":"not-an-array"}"#,
            )
            .unwrap();
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let err = sync_once(&env.deps(client, session)).await.unwrap_err();
            assert_eq!(err, UploadError::ModelLibraryUnreadable);
            let reqs = captured(&server).await;
            assert_eq!(upload_requests(&reqs).len(), 0, "读库失败零上传");
            assert_eq!(env.state().cursor, None);
        }

        #[tokio::test]
        async fn sync_failure_log_contains_no_secret() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/backfill"))
                .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                    "code": 400,
                    "error": "invalid_bucket",
                    "message": "bucket sk-topsecret123 rejected"
                })))
                .mount(&server)
                .await;

            let env = SyncEnv::new();
            env.write_event("2026-10-25T07:30:00Z", "builtin", "default", 10, 5);
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let err = sync_once(&env.deps(client, session)).await.unwrap_err();
            assert_eq!(err, UploadError::Permanent("invalid_bucket"));
            let log = env.log_text();
            assert!(!log.contains("sk-topsecret"), "日志不得回显 body: {log}");
            assert!(!log.contains("test-jwt"), "日志不得回显 token: {log}");
        }

        #[tokio::test]
        async fn sync_takes_the_cross_process_lock() {
            let server = MockServer::start().await;
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let env = SyncEnv::new();
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            // 锁被占(另一个 kaya 进程)⇒ 直接 Locked,不碰网络。
            let mut lock = UploadFileLock::open(&deps.lock_path).unwrap();
            let _guard = lock.try_write().unwrap();
            let err = sync_once(&deps).await.unwrap_err();
            assert_eq!(err, UploadError::Locked);
            assert!(captured(&server).await.is_empty(), "拿不到锁时零网络");
        }

        #[test]
        fn sync_future_is_send() {
            fn assert_send<T: Send>(_: T) {}
            let dir = tempfile::tempdir().unwrap();
            let provider: Arc<dyn TokenProvider> = Arc::new(FakeTokens::new(&["t"]));
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let client = Arc::new(CloudClient::new("http://127.0.0.1:1", provider).unwrap());
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = SyncDeps {
                deployment: kaya_core::usage_stats::UsageDeployment::Cn,
                client,
                session,
                state_path: dir.path().join("upload.json"),
                lock_path: dir.path().join("upload.lock"),
                legacy_state_path: dir.path().join("upload-legacy.json"),
                usage_dir: dir.path().join("usage"),
                model_library_path: dir.path().join("model-library.json"),
                log_dir: None,
                cancel: Arc::new(AtomicBool::new(false)),
                mutate_attempts: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            };
            // 编译期断言:一轮同步的 future 是 Send(锁 guard 跨 await 持有
            // 仍可放进 worker task)。
            assert_send(sync_once(&deps));
        }

        #[tokio::test]
        async fn sync_corrupt_state_fails_closed_with_zero_network() {
            let server = MockServer::start().await;
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let env = SyncEnv::new();
            std::fs::write(&env.state_file, b"{not json at all").unwrap();
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let err = sync_once(&env.deps(client, session)).await.unwrap_err();
            assert_eq!(err, UploadError::StateInvalid);
            assert!(
                captured(&server).await.is_empty(),
                "状态损坏时零网络(fail-closed)"
            );
        }

        #[tokio::test]
        async fn sync_revoked_state_does_zero_network() {
            let server = MockServer::start().await;
            let (client, tokens) = client_for(&server, &["test-jwt"]);
            let env = SyncEnv::new();
            let mut st = fresh_state("user-a");
            st.revoked = true;
            st.enabled = false;
            st.consent_version = None;
            env.write_state(&st);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let out = sync_once(&env.deps(client, session)).await.unwrap();
            assert_eq!(out.skipped, Some("not_consented"));
            assert!(captured(&server).await.is_empty(), "撤销后零网络");
            assert!(tokens.calls().is_empty(), "撤销后不得取 token");
        }

        /// I3:日文件**读不动**(路径被目录占住)⇒ 文件级失败 ⇒ 整轮失败:
        /// 零摄入、零游标推进(否则这天的数据会被永久漏掉),并走**可重试**
        /// 路径(不是永久错误)。
        #[tokio::test]
        async fn sync_unreadable_day_file_fails_round_without_ingest_or_cursor_advance() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T09:00:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            // 日文件路径被目录占住 ⇒ 必然的文件级读失败。
            std::fs::create_dir(env.usage_dir.join("events-2026-10-25.jsonl")).unwrap();
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            let err = sync_once(&deps).await.unwrap_err();
            assert_eq!(
                err,
                UploadError::UsageIo,
                "文件读不动必须是明确的本地 I/O 错误(不得伪装永久错误)"
            );
            let reqs = captured(&server).await;
            assert_eq!(upload_requests(&reqs).len(), 0, "读失败零摄入");
            assert!(
                !reqs.iter().any(|r| r.path == "/user/devices"),
                "读失败不得注册设备"
            );
            assert_eq!(env.state().cursor, None, "读失败不得推进游标");
            assert!(!env.state().backfill_done, "读失败不得标记回填完成");
        }

        /// I3:坏行 / 未来事件是**可跳过**项:照常上传其余桶,app_log 记
        /// 固定计数(零内容:不记行内容 / 路径 / 模型清单)。
        #[tokio::test]
        async fn sync_skipped_bad_lines_and_future_events_are_logged_as_counts() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T09:00:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            env.write_event("2026-10-25T07:30:00Z", "builtin", "default", 10, 5);
            // 坏行(解析失败)。
            env.write_raw("2026-10-25", "not json at all");
            // 未来事件(ts 晚于 server_now + 1h)。
            env.write_raw(
                "2026-10-25",
                &json!({
                    "ts": "2026-10-25T12:00:00Z",
                    "source": "chat",
                    "agent": "chat",
                    "provider_id": "builtin",
                    "model_id": "default",
                    "prompt_tokens": 10,
                    "completion_tokens": 5
                })
                .to_string(),
            );
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            let out = sync_once(&deps).await.unwrap();
            assert_eq!(out.skipped_bad_lines, 1, "坏行计数");
            assert_eq!(out.skipped_future_events, 1, "未来事件计数");
            assert_eq!(out.batches_sent, 1, "可跳过项不得挡住其余桶上传");

            let log = env.log_text();
            assert!(
                log.contains("\"skipped_bad_lines\":1"),
                "app_log 必须记跳过计数: {log}"
            );
            assert!(
                log.contains("\"skipped_future_events\":1"),
                "app_log 必须记跳过计数: {log}"
            );
            // 零内容:不得记行内容 / 路径 / 模型清单。
            assert!(!log.contains("not json at all"), "日志不得记行内容: {log}");
            assert!(!log.contains("events-2026-10-25"), "日志不得记路径: {log}");
            assert!(!log.contains("default"), "日志不得记模型清单: {log}");
        }

        /// fix round 1 / I-1:一轮内 coverage 401 强制刷新后,register 与
        /// 后续 ingest **复用刷新后的 token**,不再各吃一次 401 + 刷新。
        #[tokio::test]
        async fn sync_refreshed_token_is_reused_for_later_requests_in_same_round() {
            let server = MockServer::start().await;
            // coverage 第一次 401(强制刷新),之后 200。
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(
                    ResponseTemplate::new(401).set_body_json(
                        json!({"code":401,"error":"unauthorized","message":"expired"}),
                    ),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            env.write_event("2026-10-25T07:30:00Z", "builtin", "default", 10, 5);
            let (client, tokens) = client_for(&server, &["old-jwt", "new-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            let out = sync_once(&deps).await.unwrap();
            assert_eq!(out.batches_sent, 1);

            // 整轮只强制刷新一次(第一次 false,401 后一次 true)。
            assert_eq!(
                tokens.calls(),
                vec![false, true],
                "一轮内只允许一次强制刷新"
            );

            let reqs = captured(&server).await;
            assert_eq!(
                reqs.len(),
                4,
                "coverage(401) + coverage(重放) + 注册 + 上传"
            );
            assert_eq!(reqs[0].path, "/user/usage/tokens/coverage");
            assert_eq!(reqs[0].auth.as_deref(), Some("Bearer old-jwt"));
            assert_eq!(reqs[1].path, "/user/usage/tokens/coverage");
            assert_eq!(reqs[1].auth.as_deref(), Some("Bearer new-jwt"));
            assert_eq!(reqs[2].path, "/user/devices");
            assert_eq!(
                reqs[2].auth.as_deref(),
                Some("Bearer new-jwt"),
                "注册必须复用刷新后的 token"
            );
            assert_eq!(reqs[3].path, "/user/usage/tokens/backfill");
            assert_eq!(
                reqs[3].auth.as_deref(),
                Some("Bearer new-jwt"),
                "上传必须复用刷新后的 token"
            );
        }

        #[derive(Clone, Copy)]
        enum RefreshAction {
            SwitchAccount,
            Cancel,
        }

        struct RefreshTokens {
            action: RefreshAction,
            session: Arc<FakeSession>,
            cancel: Arc<AtomicBool>,
        }

        #[async_trait]
        impl TokenProvider for RefreshTokens {
            async fn token(&self, force: bool) -> Result<String, UploadError> {
                if force {
                    match self.action {
                        RefreshAction::SwitchAccount => {
                            self.session.set_account(Some("user-b"));
                        }
                        RefreshAction::Cancel => self.cancel.store(true, Ordering::SeqCst),
                    }
                    return Ok("fresh-jwt".to_string());
                }
                Ok("test-jwt".to_string())
            }
        }

        async fn mount_401_batch_cloud(server: &MockServer) {
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(server)
                .await;
            expect_json(
                server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(
                    ResponseTemplate::new(401).set_body_json(
                        json!({"code":401,"error":"unauthorized","message":"expired"}),
                    ),
                )
                .up_to_n_times(1)
                .mount(server)
                .await;
            expect_json(
                server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
        }

        fn replay_fixture(
            server: &MockServer,
            action: RefreshAction,
        ) -> (SyncEnv, SyncDeps, Arc<FakeSession>) {
            let env = SyncEnv::new();
            let mut state = enabled_state("user-a");
            state.cursor = Some(dt("2026-10-25T07:00:00Z"));
            env.write_state(&state);
            env.write_event("2026-10-25T07:30:00Z", "builtin", "default", 10, 5);
            let session = Arc::new(FakeSession::single("user-a"));
            let cancel = Arc::new(AtomicBool::new(false));
            let tokens = Arc::new(RefreshTokens {
                action,
                session: session.clone(),
                cancel: cancel.clone(),
            });
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let client = Arc::new(CloudClient::new(&server.uri(), tokens).unwrap());
            let mut deps = env.deps(client, session.clone());
            deps.cancel = cancel;
            (env, deps, session)
        }

        #[tokio::test]
        async fn sync_401_replay_after_account_change_is_not_sent() {
            let server = MockServer::start().await;
            mount_401_batch_cloud(&server).await;
            let (_env, deps, _session) = replay_fixture(&server, RefreshAction::SwitchAccount);

            let err = sync_once(&deps).await.unwrap_err();

            assert_eq!(err, UploadError::Permanent(GEN_ACCOUNT_CHANGED));
            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 1, "账号变化后不得用新 JWT 重放旧桶");
        }

        #[tokio::test]
        async fn sync_401_replay_after_cancellation_is_not_sent() {
            let server = MockServer::start().await;
            mount_401_batch_cloud(&server).await;
            let (_env, deps, _session) = replay_fixture(&server, RefreshAction::Cancel);

            let outcome = sync_once(&deps).await.unwrap();

            assert_eq!(outcome.skipped, Some(CANCELLED_SKIP));
            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 1, "取消后不得再发 401 重放");
        }

        /// fix round 1 / I-1:一轮内第二次 401 时,刷新链必须保持稳定
        /// (后续请求用**最新**那个 token,而不是回到最初那个)。
        #[tokio::test]
        async fn sync_second_refresh_in_same_round_keeps_latest_token() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(
                    ResponseTemplate::new(401).set_body_json(
                        json!({"code":401,"error":"unauthorized","message":"expired"}),
                    ),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    180,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&server)
                .await;
            // 设备注册也 401 一次 ⇒ 本轮第二次强制刷新。
            Mock::given(method("POST"))
                .and(url_path("/user/devices"))
                .respond_with(
                    ResponseTemplate::new(401).set_body_json(
                        json!({"code":401,"error":"unauthorized","message":"expired"}),
                    ),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            env.write_event("2026-10-25T07:30:00Z", "builtin", "default", 10, 5);
            let (client, tokens) = client_for(&server, &["old-jwt", "fresh1", "fresh2"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            let out = sync_once(&deps).await.unwrap();
            assert_eq!(out.batches_sent, 1);
            assert_eq!(tokens.calls(), vec![false, true, true]);

            let reqs = captured(&server).await;
            let auths: Vec<Option<&str>> = reqs.iter().map(|r| r.auth.as_deref()).collect();
            assert_eq!(
                auths,
                vec![
                    Some("Bearer old-jwt"), // coverage 首发
                    Some("Bearer fresh1"),  // coverage 重放
                    Some("Bearer fresh1"),  // 注册首发(复用刷新后的 token)
                    Some("Bearer fresh2"),  // 注册重放(第二次刷新)
                    Some("Bearer fresh2"),  // 上传(最新 token)
                ]
            );
        }

        /// fix round 1 / I-3:分数秒的 server_time 下,首桶不得早于保留
        /// 边界(否则服务端按 `too_old` 整批拒收 ⇒ 永久循环)。
        #[tokio::test]
        async fn sync_fractional_server_time_first_bucket_not_too_old() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    30,
                    "2026-10-25T08:30:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            // 游标很旧 ⇒ 窗口下界由保留边界决定。
            let mut st = fresh_state("user-a");
            st.cursor = Some(dt("2026-01-01T00:00:00Z"));
            st.backfill_done = true;
            st.bucket_size = Some(UploadBucketSize::Hour); // 粒度一致 ⇒ 不走回填
            env.write_state(&st);
            // 边界 = server_now - 30d = 2026-09-25T08:30(不对齐桶边界)。
            env.write_event("2026-09-25T09:30:00Z", "builtin", "default", 10, 5);
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            let out = sync_once(&deps).await.unwrap();
            assert_eq!(out.batches_sent, 1);

            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 1);
            let bucket_start = uploads[0].body["buckets"][0]["bucket_start"]
                .as_str()
                .unwrap()
                .to_string();
            assert_eq!(
                bucket_start, "2026-09-25T09:00:00Z",
                "首桶 = 保留边界的 ceiling"
            );
            assert!(
                bucket_start.as_str() > "2026-09-25T08:30:00Z",
                "首桶必须晚于保留边界本身(否则 too_old): {bucket_start}"
            );
        }

        /// fix round 1 / I-3:对齐点不得额外丢一整个桶。
        #[tokio::test]
        async fn sync_aligned_server_time_keeps_boundary_bucket() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    30,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&server)
                .await;
            expect_json(
                &server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            let env = SyncEnv::new();
            let mut st = fresh_state("user-a");
            st.cursor = Some(dt("2026-01-01T00:00:00Z"));
            st.backfill_done = true;
            st.bucket_size = Some(UploadBucketSize::Hour); // 粒度一致 ⇒ 不走回填
            env.write_state(&st);
            // 边界 = 2026-09-25T08:00(对齐)⇒ 首桶就是边界那一桶。
            env.write_event("2026-09-25T08:30:00Z", "builtin", "default", 10, 5);
            let (client, _tokens) = client_for(&server, &["test-jwt"]);
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single("user-a"));
            let deps = env.deps(client, session);

            sync_once(&deps).await.unwrap();

            let reqs = captured(&server).await;
            let uploads = upload_requests(&reqs);
            assert_eq!(uploads.len(), 1);
            assert_eq!(
                uploads[0].body["buckets"][0]["bucket_start"], "2026-09-25T08:00:00Z",
                "对齐点不得额外丢一整个桶"
            );
        }
    }

    // ── 命令门禁 / worker 调度 ──────────────────────────────────────────

    mod commands {
        use super::*;
        use serde_json::json;
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        use wiremock::matchers::{method, path as url_path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        /// ingest 替身:前 N 次失败,之后成功(状态化应答,避免依赖
        /// wiremock 的 mock 优先级语义)。
        struct FailTimesResponder {
            failures: usize,
            seen: AtomicUsize,
            error: String,
            status: u16,
        }

        impl FailTimesResponder {
            fn new(failures: usize, status: u16, error: &str) -> Self {
                Self {
                    failures,
                    seen: AtomicUsize::new(0),
                    error: error.to_string(),
                    status,
                }
            }
        }

        impl Respond for FailTimesResponder {
            fn respond(&self, _request: &Request) -> ResponseTemplate {
                let n = self.seen.fetch_add(1, Ordering::SeqCst);
                if n < self.failures {
                    ResponseTemplate::new(self.status)
                        .set_body_json(json!({"code": 4001, "error": self.error}))
                } else {
                    ResponseTemplate::new(200).set_body_json(ingest_body(1, json!([])))
                }
            }
        }

        /// 回填端点的**状态化**替身:第 `fail_at` 个请求返回 429(带
        /// `Retry-After`),其余成功。
        ///
        /// 同时记录每个请求的 **body 原文**与**当时的本机游标** ——
        /// 用来断言「重发的是同一批」「前面的批没被重发」「游标只在
        /// 最后推进」。
        struct BackfillResponder {
            /// 已服务的回填请求数(1 起计数)。
            seen: AtomicUsize,
            /// 撞限流的请求序号(1 起计数)。
            fail_at: usize,
            /// 失败模式:**只失败一次**(`false`)还是**从此持续失败**
            /// (`true` —— 模拟服务端持续限流)。
            persistent: bool,
            /// 是否已经撞过一次(只失败一次时用)。
            failed: AtomicBool,
            /// 每个请求的 body(逐字原文)。
            bodies: Mutex<Vec<String>>,
            /// 每个请求发生时的本机游标。
            cursors: Mutex<Vec<Option<DateTime<Utc>>>>,
            /// 状态文件路径(读游标用)。
            state_path: PathBuf,
        }

        impl BackfillResponder {
            /// 第 `fail_at` 个请求撞一次限流,之后成功。
            fn new(fail_at: usize, state_path: PathBuf) -> Self {
                Self {
                    seen: AtomicUsize::new(0),
                    fail_at,
                    persistent: false,
                    failed: AtomicBool::new(false),
                    bodies: Mutex::new(Vec::new()),
                    cursors: Mutex::new(Vec::new()),
                    state_path,
                }
            }

            /// 第 `fail_at` 个请求起**持续**撞限流(服务端一直不给过)。
            fn persistent_from(fail_at: usize, state_path: PathBuf) -> Self {
                Self {
                    seen: AtomicUsize::new(0),
                    fail_at,
                    persistent: true,
                    failed: AtomicBool::new(false),
                    bodies: Mutex::new(Vec::new()),
                    cursors: Mutex::new(Vec::new()),
                    state_path,
                }
            }
        }

        impl Respond for BackfillResponder {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let n = self.seen.fetch_add(1, Ordering::SeqCst) + 1;
                self.bodies
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request.body).to_string());
                let cursor = load_state(&self.state_path).ok().and_then(|s| s.cursor);
                self.cursors.lock().unwrap().push(cursor);
                let hit = if self.persistent {
                    n >= self.fail_at
                } else {
                    n == self.fail_at && !self.failed.swap(true, Ordering::SeqCst)
                };
                if hit {
                    // 限流(契约 §3.6 / §8):回填 10 请求/分钟/用户 ⇒
                    // 批数一多必然撞上;`Retry-After` 给出等待秒数。
                    ResponseTemplate::new(429)
                        .insert_header("retry-after", "60")
                        .set_body_json(
                            json!({"code": 429, "error": "rate_limited", "message": "slow down"}),
                        )
                } else {
                    ResponseTemplate::new(200).set_body_json(ingest_body(0, json!([])))
                }
            }
        }

        /// wiremock 的 `respond_with` 不接受 `Arc<T>`(只接受 `T`)⇒
        /// 这里用一层**本地 newtype** 转发(测试要保留同一个实例的记录;
        /// 孤儿规则不允许直接给 `Arc<..>` 实现外部 trait)。
        struct SharedResponder(Arc<BackfillResponder>);

        impl Respond for SharedResponder {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                (*self.0).respond(request)
            }
        }

        impl StatusEmitter for std::sync::Mutex<Vec<UsageUploadStatus>> {
            fn emit_status(&self, status: &UsageUploadStatus) {
                self.lock().unwrap().push(status.clone());
            }
        }

        /// 命令测试环境:状态文件 / 锁 / 模型库 / 用量目录 + wiremock 云端。
        struct CmdEnv {
            _dir: tempfile::TempDir,
            status_events: Arc<std::sync::Mutex<Vec<UsageUploadStatus>>>,
            usage_dir: PathBuf,
            state_dir: PathBuf,
            state_file: PathBuf,
            lock_file: PathBuf,
            model_file: PathBuf,
            log_dir: PathBuf,
            server: MockServer,
            session: Arc<FakeSession>,
            engine: Arc<UploadEngine>,
        }

        impl CmdEnv {
            async fn new(account: Option<&str>) -> Self {
                Self::new_with_script(account, vec![Ok("tok-a".to_string())]).await
            }

            /// 按脚本给 token(可注入带类别的失败,如网络失败)。
            async fn new_with_script(
                account: Option<&str>,
                steps: Vec<Result<String, UploadError>>,
            ) -> Self {
                Self::build(
                    account,
                    steps,
                    Some(std::time::Duration::from_secs(HTTP_TIMEOUT_SECS)),
                )
                .await
            }

            /// **虚拟时钟**用的环境:客户端**不设请求超时**。
            ///
            /// 虚拟时钟(`#[tokio::test(start_paused = true)]`)下,reqwest
            /// 的请求超时定时器会随虚拟时钟瞬时到期 ⇒ 在途请求必失败
            /// (见 [`CloudClient::with_timeout`])。要跑「等 60s
            /// `Retry-After`」的用例必须用无超时客户端。
            async fn new_paused(account: Option<&str>) -> Self {
                Self::build(account, vec![Ok("tok-a".to_string())], None).await
            }

            async fn build(
                account: Option<&str>,
                steps: Vec<Result<String, UploadError>>,
                timeout: Option<std::time::Duration>,
            ) -> Self {
                let dir = tempfile::tempdir().unwrap();
                let usage_dir = dir.path().join("usage");
                std::fs::create_dir_all(&usage_dir).unwrap();
                // 状态与锁单独放一个子目录(生产里同在 `~/.kaya/usage/`):
                // 测试要把这个目录设成只读来模拟「写盘失败」,而日志目录
                // 必须在别处(否则连诊断日志都写不出来)。
                let state_dir = dir.path().join("state");
                std::fs::create_dir_all(&state_dir).unwrap();
                let state_file = state_dir.join("upload.json");
                let lock_file = state_dir.join("upload.lock");
                let log_dir = dir.path().join("logs");
                std::fs::create_dir_all(&log_dir).unwrap();
                let model_file = dir.path().join("model-library.json");
                std::fs::write(&model_file, br#"{"version":2,"providers":[]}"#).unwrap();
                let server = MockServer::start().await;
                let ft = Arc::new(FakeTokens::scripted(steps));
                let provider: Arc<dyn TokenProvider> = ft.clone();
                let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
                let client =
                    Arc::new(CloudClient::with_timeout(&server.uri(), provider, timeout).unwrap());
                let session = Arc::new(FakeSession::new(&[account]));
                let session_dyn: Arc<dyn SessionSource> = session.clone();
                let deps = SyncDeps {
                    deployment: kaya_core::usage_stats::UsageDeployment::Cn,
                    client,
                    session: session_dyn,
                    state_path: state_file.clone(),
                    lock_path: lock_file.clone(),
                    legacy_state_path: state_file.with_extension("legacy.json"),
                    usage_dir: usage_dir.clone(),
                    model_library_path: model_file.clone(),
                    log_dir: Some(log_dir.clone()),
                    cancel: Arc::new(AtomicBool::new(false)),
                    mutate_attempts: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                };
                let status_events = Arc::new(std::sync::Mutex::new(Vec::new()));
                let engine = Arc::new(UploadEngine::with_emitter(
                    deps,
                    Some(status_events.clone()),
                ));
                Self {
                    _dir: dir,
                    status_events,
                    usage_dir,
                    state_dir,
                    state_file,
                    lock_file,
                    model_file,
                    log_dir,
                    server,
                    session,
                    engine,
                }
            }

            /// 模拟「重启」:同一批路径 + 同一个云端,换一个**新引擎**
            /// (运行期状态归零,持久状态从磁盘读回)。
            fn restart_engine(&self) -> Arc<UploadEngine> {
                let deps = SyncDeps {
                    deployment: kaya_core::usage_stats::UsageDeployment::Cn,
                    client: self.engine.deps.client.clone(),
                    session: self.engine.deps.session.clone(),
                    state_path: self.state_file.clone(),
                    lock_path: self.lock_file.clone(),
                    legacy_state_path: self.state_file.with_extension("legacy.json"),
                    usage_dir: self.usage_dir.clone(),
                    model_library_path: self.model_file.clone(),
                    log_dir: Some(self.log_dir.clone()),
                    cancel: Arc::new(AtomicBool::new(false)),
                    mutate_attempts: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                };
                Arc::new(UploadEngine::with_emitter(deps, None))
            }

            /// app_log 全文(断言「只落固定码」用)。
            fn log_text(&self) -> String {
                let mut out = String::new();
                if let Ok(rd) = std::fs::read_dir(&self.log_dir) {
                    for e in rd.flatten() {
                        if let Ok(text) = std::fs::read_to_string(e.path()) {
                            out.push_str(&text);
                        }
                    }
                }
                out
            }

            /// 让状态**写盘**失败(读仍可用)⇒ 模拟写盘失败。
            ///
            /// 原子写(`write_atomic_0600`)先在同目录建 `<file>.tmp` 再
            /// rename —— 把这个 tmp 路径占成一个**目录** ⇒ 建文件必失败
            /// (EISDIR)⇒ 写盘必失败,而读(`load_state`)照常可用。
            ///
            /// (不能用「目录设只读」: `save_state` 会先
            /// `create_dir_all_0700` 把目录权限修回 0700,写就成功了。)
            fn block_state_writes(&self) {
                let tmp = self.state_dir.join("upload.json.tmp");
                std::fs::create_dir_all(&tmp).unwrap();
            }

            fn write_state(&self, state: &PersistedUploadState) {
                save_state(&self.state_file, state).unwrap();
            }

            fn state(&self) -> PersistedUploadState {
                load_state(&self.state_file).unwrap()
            }

            /// 追加一条用量事件(chat 来源)。
            fn write_event(&self, ts: &str, provider: &str, model: &str) {
                use std::io::Write;
                let day = &ts[..10];
                let path = self.usage_dir.join(format!("events-{day}.jsonl"));
                let line = json!({
                    "ts": ts,
                    "source": "chat",
                    "agent": "chat",
                    "provider_id": provider,
                    "model_id": model,
                    "prompt_tokens": 10,
                    "completion_tokens": 5
                })
                .to_string();
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .unwrap();
                f.write_all(line.as_bytes()).unwrap();
                f.write_all(b"\n").unwrap();
            }

            /// 批量写用量事件(回填大用例:几千条 ⇒ 十几批)。
            ///
            /// `start` 起连续 `hours` 个整点,每个整点写 `models.len()`
            /// 条(不同模型 ⇒ 不同桶)⇒ 桶数 = `hours * models.len()`。
            fn write_events_bulk(
                &self,
                start: DateTime<Utc>,
                hours: i64,
                models: &[&str],
                provider: &str,
            ) {
                use std::io::Write;
                let mut files: BTreeMap<String, std::fs::File> = BTreeMap::new();
                for h in 0..hours {
                    let ts = start + chrono::Duration::hours(h);
                    let stamp = ts.format("%Y-%m-%dT%H:%M:%SZ").to_string();
                    let day = ts.format("%Y-%m-%d").to_string();
                    for model in models {
                        let line = json!({
                            "ts": stamp,
                            "source": "chat",
                            "agent": "chat",
                            "provider_id": provider,
                            "model_id": model,
                            "prompt_tokens": 10,
                            "completion_tokens": 5
                        })
                        .to_string();
                        let file = files.entry(day.clone()).or_insert_with(|| {
                            std::fs::OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(self.usage_dir.join(format!("events-{day}.jsonl")))
                                .unwrap()
                        });
                        file.write_all(line.as_bytes()).unwrap();
                        file.write_all(b"\n").unwrap();
                    }
                }
            }

            async fn requests(&self) -> Vec<CapturedRequest> {
                captured(&self.server).await
            }
        }

        /// **hour-safe 时间锚**:当前整点 + 30min。
        ///
        /// 永远离整点边界 ≥30min ⇒「锚 + N 分钟」落在哪个小时桶是**确定**
        /// 的,不随跑测试时距整点几分钟而翻桶(2026-10-28 reviewer 实测
        /// 17:57 跑挂 / 18:00 跑过的整点边界 flake)。所有 command 级
        /// 用例的 now / coverage server_time / 事件时间都从它推导。
        fn hour_safe_anchor() -> DateTime<Utc> {
            UploadBucketSize::Hour.floor(Utc::now()) + chrono::Duration::minutes(30)
        }

        /// 代理感知上传环境:惰性客户端 + 本地状态目录(不连 wiremock)。
        struct LazyProxyEnv {
            _dir: tempfile::TempDir,
            state_path: PathBuf,
            engine: Arc<UploadEngine>,
        }

        impl LazyProxyEnv {
            fn new(base_url: &str, account: &str) -> Self {
                let dir = tempfile::tempdir().unwrap();
                let usage_dir = dir.path().join("usage");
                std::fs::create_dir_all(&usage_dir).unwrap();
                let log_dir = dir.path().join("logs");
                std::fs::create_dir_all(&log_dir).unwrap();
                let model_file = dir.path().join("model-library.json");
                std::fs::write(&model_file, br#"{"version":2,"providers":[]}"#).unwrap();
                let state_path = usage_dir.join("upload.json");
                let lock_path = usage_dir.join("upload.lock");
                let tokens: Arc<dyn TokenProvider> = Arc::new(FakeTokens::new(&["tok-a"]));
                let client = Arc::new(CloudClient::lazy_with_timeout(base_url, tokens, None));
                let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single(account));
                let deps = SyncDeps {
                    deployment: kaya_core::usage_stats::UsageDeployment::Cn,
                    client,
                    session,
                    state_path: state_path.clone(),
                    lock_path,
                    legacy_state_path: state_path.with_extension("legacy.json"),
                    usage_dir,
                    model_library_path: model_file,
                    log_dir: Some(log_dir),
                    cancel: Arc::new(AtomicBool::new(false)),
                    mutate_attempts: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                };
                Self {
                    _dir: dir,
                    state_path,
                    engine: Arc::new(UploadEngine::with_emitter(deps, None)),
                }
            }

            fn write_state(&self, state: &PersistedUploadState) {
                save_state(&self.state_path, state).unwrap();
            }
        }

        fn proxy_config(port: u16) -> kaya_core::net::proxy::ResolvedProxyConfig {
            kaya_core::net::proxy::ResolvedProxyConfig::new(
                kaya_core::net::proxy::AppProxyConfig {
                    enabled: true,
                    protocol: kaya_core::net::proxy::ProxyProtocol::Http,
                    host: "127.0.0.1".into(),
                    port,
                    auth_enabled: false,
                    username: String::new(),
                    bypass: Vec::new(),
                    direct_scopes: Vec::new(),
                    ..kaya_core::net::proxy::AppProxyConfig::default()
                },
                None,
            )
            .unwrap()
        }

        fn proxy_coverage_body() -> String {
            coverage_body("hour", 90, &Utc::now().to_rfc3339()).to_string()
        }

        /// 等云端出现 coverage 请求(返回是否等到)。
        async fn wait_for_coverage(server: &MockServer, timeout: Duration) -> bool {
            let deadline = tokio::time::Instant::now() + timeout;
            loop {
                let reqs = captured(server).await;
                if reqs.iter().any(|r| r.path.contains("/coverage")) {
                    return true;
                }
                if tokio::time::Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        }

        fn count(reqs: &[CapturedRequest], needle: &str) -> usize {
            reqs.iter().filter(|r| r.path.contains(needle)).count()
        }

        // ── 跨部署隔离(2026-10-30 根因修复)───────────────────────────────
        //
        // CN 与 Intl 是**两套独立的云端与账号**,同一台机器上可以同时装着。
        // 旧版把两者的上传状态写在同一份文件里 ⇒ 账号 id 来回翻转 ⇒
        // 伪「换账号」反复触发(上传被静默关闭 + 每次翻转换新设备 id +
        // 30 天回填被永久抑制)。

        /// 建一个引擎(独立状态文件 + 独立账号 + 共享用量目录)。
        async fn deployment_engine(
            dir: &std::path::Path,
            state_name: &str,
            legacy_name: &str,
            account: &str,
        ) -> Arc<UploadEngine> {
            let usage_dir = dir.join("usage");
            std::fs::create_dir_all(&usage_dir).unwrap();
            let model_file = dir.join("model-library.json");
            std::fs::write(&model_file, br#"{"version":2,"providers":[]}"#).unwrap();
            let log_dir = dir.join("logs");
            std::fs::create_dir_all(&log_dir).unwrap();
            let server = MockServer::start().await;
            let ft = Arc::new(FakeTokens::scripted(vec![Ok("tok-a".to_string())]));
            let provider: Arc<dyn TokenProvider> = ft.clone();
            let client =
                Arc::new(CloudClient::with_timeout(&server.uri(), provider, None).expect("client"));
            let session: Arc<dyn SessionSource> = Arc::new(FakeSession::single(account));
            let deps = SyncDeps {
                deployment: if state_name.contains("intl") {
                    kaya_core::usage_stats::UsageDeployment::Intl
                } else {
                    kaya_core::usage_stats::UsageDeployment::Cn
                },
                client,
                session,
                state_path: dir.join(state_name),
                lock_path: dir.join(state_name).with_extension("lock"),
                legacy_state_path: dir.join(legacy_name),
                usage_dir,
                model_library_path: model_file,
                log_dir: Some(log_dir),
                cancel: Arc::new(AtomicBool::new(false)),
                mutate_attempts: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            };
            Arc::new(UploadEngine::with_emitter(deps, None))
        }

        /// 两个部署各自开启上传 ⇒ **互不干扰**:上传保持开启、设备 id 各自
        /// 稳定、30 天回填照跑。
        ///
        /// 旧版(共用一份状态文件)下:后开启的那个把先开启的顶掉 ⇒ 上传
        /// 被静默关闭 + 设备 id 被换掉 + 回填被抑制。
        #[tokio::test]
        async fn commands_two_deployments_do_not_disable_each_other() {
            let dir = tempfile::tempdir().unwrap();
            let cn =
                deployment_engine(dir.path(), "upload-cn.json", "upload.json", "cn-user").await;
            let intl =
                deployment_engine(dir.path(), "upload-intl.json", "upload.json", "intl-user").await;

            cn.set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            intl.set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let cn_device = cn.status().device_id.clone().unwrap();
            let intl_device = intl.status().device_id.clone().unwrap();
            assert_ne!(cn_device, intl_device, "两个部署的设备身份必须彼此独立");

            // 各自的账号收敛(旧版:第二个收敛会把第一个判成「换账号」)。
            cn.converge().await.unwrap();
            intl.converge().await.unwrap();

            assert!(cn.status().enabled, "CN 上传不得被 Intl 顶掉");
            assert!(intl.status().enabled, "Intl 上传不得被 CN 顶掉");
            assert_eq!(
                cn.status().device_id.as_deref(),
                Some(cn_device.as_str()),
                "CN 设备 id 必须稳定(否则控制台设备数虚增)"
            );
            assert_eq!(
                intl.status().device_id.as_deref(),
                Some(intl_device.as_str()),
                "Intl 设备 id 必须稳定"
            );
            assert!(cn.status().backfill_pending, "CN 的 30 天回填必须仍可跑");
            assert!(
                intl.status().backfill_pending,
                "Intl 的 30 天回填必须仍可跑"
            );
        }

        /// 旧版共享状态文件 ⇒ **只被真正拥有它的部署认领**:CN 迁移它
        /// (恢复被翻转销毁的同意 + 延续设备 id);Intl(另一个账号)不认领,
        /// 自己的状态从零开始(不抢别人的账号 / 设备 / 同意)。
        ///
        /// 迁移**保守保留身份隔离**(盘上无法区分「伪换号」与「真换号」)
        /// ⇒ 30 天回填**不会**自动跑,但界面会明说,并提供**显式回填**
        /// 入口(见下一个用例)。
        #[tokio::test]
        async fn commands_schema2_shared_mapping_does_not_infer_history_ownership() {
            let dir = tempfile::tempdir().unwrap();
            let legacy = dir.path().join("upload.json");
            let mut flipped = enabled_state("cn-user");
            // 跨部署翻转后的形状:上传被关 + 同意作废 + 回填被抑制。
            flipped.enabled = false;
            flipped.consent_version = None;
            flipped.backfill_suppressed = true;
            flipped.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            flipped.backfill_done = true;
            flipped.events_not_before = Some(dt("2026-10-30T01:32:55Z"));
            flipped
                .provider_keys
                .insert("p_0922b922".into(), "preset:kimi-code-plan-cn".into());
            flipped.last_sync_at = Some(dt("2026-10-29T04:30:56Z"));
            let device = flipped.device_id.clone();
            save_state(&legacy, &flipped).unwrap();

            let cn =
                deployment_engine(dir.path(), "upload-cn.json", "upload.json", "cn-user").await;
            let intl =
                deployment_engine(dir.path(), "upload-intl.json", "upload.json", "intl-user").await;
            assert!(cn.migrate_legacy_if_needed().await, "CN 部署应迁移旧状态");
            assert!(intl.migrate_legacy_if_needed().await);

            let cn_status = cn.status();
            // 同意被翻转销毁 ⇒ **不自动恢复**(盘上无法区分「翻转销毁」与
            // 「真正的换账号」)⇒ 但界面必须**明说**为什么停(而不是静默)。
            assert!(
                !cn_status.enabled,
                "同意被销毁时不得自动开启上传(真正的换号场景下新账号没同意过)"
            );
            assert_eq!(
                cn_status.paused_reason.as_deref(),
                Some("account_changed"),
                "界面必须明说上传为什么被暂停(不能静默变灰)"
            );
            assert_eq!(
                cn_status.device_id.as_deref(),
                Some(device.as_str()),
                "设备身份必须延续(控制台设备数不再虚增)"
            );
            assert!(
                !cn_status.backfill_pending,
                "迁移不得擅自解除身份隔离(30 天回填要等用户显式要求)"
            );
            assert_eq!(
                cn_status.backfill_suppression_reason.as_deref(),
                Some("account_change"),
                "抑制原因必须原样保留(界面据此明说「最近 30 天未回填」)"
            );
            assert!(
                !cn_status.backfill_history_available,
                "同意被销毁(上传未开启)时不得给回填入口(先重新同意再说)"
            );

            let intl_status = intl.status();
            assert!(
                !intl_status.enabled,
                "Intl 部署不得凭旧文件自动开启(它没同意过)"
            );
            assert!(intl_status.consent_required);
            assert_eq!(
                intl_status.device_id.as_deref(),
                Some(device.as_str()),
                "跨部署账号不匹配也保留同一安装设备 id"
            );
            let intl_state = load_state(&dir.path().join("upload-intl.json")).unwrap();
            assert!(intl_state.backfill_suppressed);
            assert_eq!(
                intl_state.backfill_suppression_reason,
                Some(BackfillSuppressionReason::AccountChange)
            );
        }

        #[tokio::test]
        async fn commands_legacy_account_switch_ordinary_enable_keeps_history_isolated() {
            let dir = tempfile::tempdir().unwrap();
            save_state(
                &dir.path().join("upload.json"),
                &enabled_state("old-account"),
            )
            .unwrap();
            let engine =
                deployment_engine(dir.path(), "upload-cn.json", "upload.json", "new-account").await;
            engine.converge().await.unwrap();
            let status = engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            assert!(!status.backfill_pending);
            let state = load_state(&engine.deps.state_path).unwrap();
            assert!(state.backfill_suppressed);
            assert_eq!(
                state.backfill_suppression_reason,
                Some(BackfillSuppressionReason::AccountChange)
            );
            assert!(state.events_not_before.is_some());
            let coverage = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-30T02:30:00Z");
            assert!(next_window(&state, &coverage, dt("2026-10-30T02:30:00Z"))
                .backfill
                .is_none());
        }

        #[tokio::test]
        async fn commands_corrupt_legacy_blocks_enable_until_repaired() {
            let dir = tempfile::tempdir().unwrap();
            let legacy = dir.path().join("upload.json");
            std::fs::write(&legacy, b"{").unwrap();
            let engine =
                deployment_engine(dir.path(), "upload-cn.json", "upload.json", "account").await;
            assert_eq!(
                engine.status().last_error.as_deref(),
                Some("usage_upload_state_invalid")
            );
            assert_eq!(
                engine.converge().await.unwrap_err(),
                UploadError::StateInvalid
            );
            assert_eq!(
                engine
                    .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                    .await
                    .unwrap_err(),
                UploadError::StateInvalid
            );
            assert!(!engine.deps.state_path.exists());
            save_state(&legacy, &enabled_state("account")).unwrap();
            assert!(engine.converge().await.is_ok());
            assert!(engine.deps.state_path.exists());
        }

        /// 用户**显式要求**回填历史 ⇒ 解除「换账号」的回填抑制 + 事件下界
        /// ⇒ 30 天回填窗口真的算出来(用户想要的历史能拿到)。
        #[tokio::test]
        async fn minor_shared_source_retires_only_after_both_deployments_commit() {
            let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("upload.json");
            let mut value = serde_json::to_value(enabled_state("user-a")).unwrap();
            value["version"] = json!(1);
            let bytes = serde_json::to_vec(&value).unwrap();
            std::fs::write(&source, &bytes).unwrap();
            let cn = deployment_engine(dir.path(), "upload-cn.json", "upload.json", "user-a").await;
            let intl =
                deployment_engine(dir.path(), "upload-intl.json", "upload.json", "user-b").await;
            assert!(cn.migrate_legacy_if_needed().await);
            assert_eq!(
                std::fs::read(&source).unwrap(),
                bytes,
                "单部署必须保留原源字节"
            );
            assert!(intl.migrate_legacy_if_needed().await);
            let retired: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&source).unwrap()).unwrap();
            assert_eq!(retired, json!({"version":3,"retired_usage_state":true}));
            assert!(!cn.status().enabled);
            assert!(!intl.status().enabled);
        }

        #[tokio::test]
        async fn minor_enable_preview_rejects_login_aba_while_waiting() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            disable_toggle(&mut state, Utc::now(), UploadBucketSize::Hour);
            env.write_state(&state);
            let scope = env.engine.status().consent_scope.unwrap();
            let guard = env.engine.inflight.lock().await;
            let engine = env.engine.clone();
            let pending = tokio::spawn(async move {
                engine
                    .set_enabled_scoped(true, Some(USAGE_UPLOAD_CONSENT_VERSION), Some(&scope))
                    .await
            });
            tokio::task::yield_now().await;
            env.session.set_account(Some("user-b"));
            env.session.set_epoch(1);
            env.session.set_account(Some("user-a"));
            env.session.set_epoch(2);
            drop(guard);
            assert_eq!(
                pending.await.unwrap().unwrap_err().code(),
                "usage_upload_history_scope_changed"
            );
            assert!(!env.state().enabled);
            let reqs = env.requests().await;
            assert!(reqs.is_empty(), "ABA 漂移不得触发任何 coverage 请求");
        }

        #[tokio::test]
        async fn set_enabled_scoped_logged_out_returns_login_required() {
            let env = CmdEnv::new(None).await;
            let err_none = env
                .engine
                .set_enabled_scoped(true, Some(USAGE_UPLOAD_CONSENT_VERSION), None)
                .await
                .unwrap_err();
            assert_eq!(err_none.code(), "usage_upload_login_required");
            let err_some = env
                .engine
                .set_enabled_scoped(true, Some(USAGE_UPLOAD_CONSENT_VERSION), Some("stale"))
                .await
                .unwrap_err();
            assert_eq!(err_some.code(), "usage_upload_login_required");
            assert!(!env.engine.status().enabled);
            assert!(env.requests().await.is_empty());
        }

        #[tokio::test]
        async fn set_enabled_scoped_stale_or_missing_scope_fails_without_coverage_request() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            disable_toggle(&mut state, Utc::now(), UploadBucketSize::Hour);
            env.write_state(&state);
            let initial_scope = env.engine.status().consent_scope.unwrap();

            assert_eq!(
                env.engine
                    .set_enabled_scoped(true, Some(USAGE_UPLOAD_CONSENT_VERSION), None)
                    .await
                    .unwrap_err()
                    .code(),
                "usage_upload_history_scope_changed"
            );
            assert!(env.requests().await.is_empty());

            assert_eq!(
                env.engine
                    .set_enabled_scoped(
                        true,
                        Some(USAGE_UPLOAD_CONSENT_VERSION),
                        Some("stale-scope")
                    )
                    .await
                    .unwrap_err()
                    .code(),
                "usage_upload_history_scope_changed"
            );
            assert!(env.requests().await.is_empty());

            env.session.set_epoch(1);
            assert_eq!(
                env.engine
                    .set_enabled_scoped(
                        true,
                        Some(USAGE_UPLOAD_CONSENT_VERSION),
                        Some(&initial_scope)
                    )
                    .await
                    .unwrap_err()
                    .code(),
                "usage_upload_history_scope_changed"
            );
            assert!(!env.state().enabled);
            assert!(env.requests().await.is_empty());
        }

        #[tokio::test]
        async fn minor_disable_never_requires_a_scope_and_polling_keeps_preview_stable() {
            let env = CmdEnv::new(Some("user-a")).await;
            let initial_scope = env.engine.status().consent_scope;
            env.engine.converge().await.unwrap();
            assert_eq!(env.engine.status().consent_scope, initial_scope);
            env.write_state(&enabled_state("user-a"));
            let scope = env.engine.status().consent_scope;
            assert_eq!(env.engine.status().consent_scope, scope);
            env.engine
                .set_enabled_scoped(false, None, None)
                .await
                .unwrap();
            assert!(!env.state().enabled);
            assert!(env.requests().await.is_empty());
        }

        #[tokio::test]
        async fn minor_history_scope_rejects_login_or_deployment_change() {
            for change in ["login", "deployment"] {
                let env = CmdEnv::new(Some("user-a")).await;
                let mut state = enabled_state("user-a");
                state.backfill_suppressed = true;
                state.backfill_suppression_reason =
                    Some(BackfillSuppressionReason::LegacyUnverified);
                env.write_state(&state);
                let scope = if change == "deployment" {
                    history_scope(&state, kaya_core::usage_stats::UsageDeployment::Intl, 0)
                } else {
                    env.engine.status().history_scope.unwrap()
                };
                if change == "login" {
                    env.session.set_epoch(1);
                }
                assert_eq!(
                    env.engine
                        .backfill_history(&scope)
                        .await
                        .unwrap_err()
                        .code(),
                    "usage_upload_history_scope_changed"
                );
                assert!(env.state().backfill_suppressed);
                assert!(env.requests().await.is_empty());
            }
        }

        #[tokio::test]
        async fn minor_revoke_aba_explicit_history_only_sends_new_authorized_window() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            disable_for_revoke(&mut state);
            // 撤销前及撤销后未授权间隔的物理字节必须在新同意快照前存在。
            env.write_event("2026-10-25T08:00:00Z", "builtin", "default");
            env.write_event("2026-10-25T08:10:00Z", "builtin", "default");
            let revoked_bytes = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            let consent = dt("2026-10-25T08:20:00Z");
            enable_after_consent_with_coverage(
                &mut state,
                "user-a",
                consent,
                UploadBucketSize::Hour,
                None,
                &revoked_bytes,
            );
            for account in ["user-b", "user-a"] {
                disable_for_account_change(
                    &mut state,
                    account,
                    dt("2026-10-25T08:25:00Z"),
                    UploadBucketSize::Hour,
                );
                enable_after_consent(
                    &mut state,
                    account,
                    dt("2026-10-25T08:25:00Z"),
                    UploadBucketSize::Hour,
                );
            }
            env.write_state(&state);
            // 新同意窗口的事件在撤销快照之后追加，显式历史只应发送这一条。
            env.write_event("2026-10-25T08:30:00Z", "builtin", "default");
            expect_json(
                &env.server,
                "GET",
                "/user/usage/tokens/coverage",
                coverage_body("hour", 90, "2026-10-25T08:40:00Z"),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            let scope = env.engine.status().history_scope.unwrap();
            env.engine.backfill_history(&scope).await.unwrap();
            env.engine.sync_now().await.unwrap();
            let mut state = env.state();
            disable_toggle(
                &mut state,
                dt("2026-10-25T08:33:00Z"),
                UploadBucketSize::Hour,
            );
            enable_after_consent(
                &mut state,
                "user-a",
                dt("2026-10-25T08:34:00Z"),
                UploadBucketSize::Hour,
            );
            env.write_state(&state);
            env.engine.sync_now().await.unwrap();
            let reqs = env.requests().await;
            let uploads: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path.contains("/tokens/"))
                .collect();
            assert_eq!(uploads.len(), 2);
            for upload in uploads {
                assert_eq!(upload.body["buckets"][0]["total_tokens"], 15);
            }
            assert_eq!(env.state().revocation_floor, Some(consent));
        }

        #[tokio::test]
        async fn minor_history_confirmation_cannot_cross_account_aba() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            env.write_state(&state);
            let guard = env.engine.inflight.lock().await;
            let engine = env.engine.clone();
            let old_scope = engine.status().history_scope.unwrap();
            let pending = tokio::spawn(async move { engine.backfill_history(&old_scope).await });
            tokio::task::yield_now().await;
            for account in ["user-b", "user-a"] {
                disable_for_account_change(&mut state, account, Utc::now(), UploadBucketSize::Hour);
                enable_after_consent(&mut state, account, Utc::now(), UploadBucketSize::Hour);
            }
            env.write_state(&state);
            drop(guard);
            assert!(pending.await.unwrap().is_err());
            assert!(env.state().backfill_suppressed);
        }

        #[tokio::test]
        async fn commands_explicit_backfill_history_lifts_the_account_change_isolation() {
            let dir = tempfile::tempdir().unwrap();
            let legacy = dir.path().join("upload.json");
            // 已同意 + 在上传 + 回填被「换账号」抑制(事件下界在)。
            let mut suppressed = enabled_state("cn-user");
            suppressed.backfill_suppressed = true;
            suppressed.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            suppressed.backfill_done = true;
            suppressed.events_not_before = Some(dt("2026-10-30T01:32:55Z"));
            save_state(&legacy, &suppressed).unwrap();

            let cn =
                deployment_engine(dir.path(), "upload-cn.json", "upload.json", "cn-user").await;
            assert!(cn.migrate_legacy_if_needed().await);
            let before = cn.status();
            assert!(before.backfill_history_available, "显式回填入口必须可用");

            let after = cn
                .backfill_history(&cn.status().history_scope.unwrap_or_default())
                .await
                .unwrap();
            assert!(
                after.backfill_suppression_reason.is_none(),
                "显式回填后抑制原因必须清掉"
            );
            assert!(
                after.backfill_pending,
                "显式回填后 30 天回填窗口必须真的算出来"
            );
            assert!(
                !after.backfill_history_available,
                "已经回填了就不要再显示同一个入口"
            );

            let state = load_state(&cn.deps.state_path).unwrap();
            assert!(
                state.events_not_before.is_none(),
                "显式回填必须解除事件下界(否则窗口仍被夹住)"
            );
        }

        /// **撤销态不提供**显式回填(撤销是用户的明确动作,不再复活)。
        #[tokio::test]
        async fn commands_explicit_backfill_history_is_refused_for_revoked_state() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            state.revoked = true;
            state.enabled = false;
            state.consent_version = None;
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::Revoked);
            state.events_not_before = Some(dt("2026-10-28T09:00:00Z"));
            env.write_state(&state);

            let engine = env.restart_engine();
            assert!(
                !engine.status().backfill_history_available,
                "撤销态不得提供回填入口"
            );
            let err = engine
                .backfill_history(&engine.status().history_scope.unwrap_or_default())
                .await
                .unwrap_err();
            assert_eq!(
                err.code(),
                "usage_upload_device_revoked",
                "撤销态必须被明确拒绝"
            );
        }

        /// **「撤销后重新同意」那个形状**(`revoked = false` 但原因仍是
        /// `revoked`)⇒ 显式回填**必须**被拒 —— 撤销前的用量永不补传。
        ///
        /// ⚠ 这条闸在**后端**:只靠前端藏按钮不算隔离(命令可被直接调用)。
        #[tokio::test]
        async fn commands_explicit_backfill_history_is_refused_after_revoke() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            // `reenable_after_revoke` 写出的形状:撤销已解除,但隔离原因
            // 与事件下界仍在。
            state.revoked = false;
            state.enabled = true;
            state.consent_version = Some(USAGE_UPLOAD_CONSENT_VERSION.into());
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::Revoked);
            state.backfill_done = true;
            state.events_not_before = Some(dt("2026-10-28T09:00:00Z"));
            env.write_state(&state);

            let engine = env.restart_engine();
            assert!(
                !engine.status().backfill_history_available,
                "撤销原因不得提供回填入口"
            );
            let err = engine
                .backfill_history(&engine.status().history_scope.unwrap_or_default())
                .await
                .unwrap_err();
            assert_eq!(
                err.code(),
                "usage_upload_backfill_not_available",
                "撤销隔离不得被显式回填解除"
            );
            // 盘上状态未被改动(隔离仍在)。
            let after = load_state(&engine.deps.state_path).unwrap();
            assert!(after.backfill_suppressed, "被拒后回填抑制必须仍在");
            assert_eq!(
                after.events_not_before,
                Some(dt("2026-10-28T09:00:00Z")),
                "被拒后事件下界必须仍在"
            );
        }

        /// 状态 DTO 必须**明说**上传为什么被暂停 / 历史为什么没回填
        /// (2026-10-30:此前完全静默 —— 开关自己变灰,用户无感知;
        /// 「已同步 N 个桶」被读成「历史也传了」)。
        #[tokio::test]
        async fn commands_status_reports_pause_reason_and_backfill_suppression() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            state.enabled = false;
            state.consent_version = None;
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            env.write_state(&state);

            let status = env.engine.status();
            assert!(!status.enabled);
            assert_eq!(
                status.paused_reason.as_deref(),
                Some("account_changed"),
                "换号导致的上传暂停必须可区分(不能与「用户主动关闭」混同)"
            );
            assert_eq!(
                status.backfill_suppression_reason.as_deref(),
                Some("account_change"),
                "回填被抑制的原因必须透出"
            );

            // **旧版 v1 开关循环**(`enabled = false + consent = v1 + 无原因`)
            // ⇒ 用户是**主动关闭**的(与 `enable_after_consent` 的
            // `legacy_v1_toggle` 同口径)⇒ 不是「系统暂停」,不该被推着
            // 重新确认。
            let mut legacy_v1_off = enabled_state("user-a");
            legacy_v1_off.enabled = false;
            legacy_v1_off.consent_version = Some(LEGACY_V1_CONSENT_VERSION.to_string());
            legacy_v1_off.backfill_suppressed = true;
            legacy_v1_off.backfill_suppression_reason = None;
            env.write_state(&legacy_v1_off);
            let status = env.engine.status();
            assert!(
                status.paused_reason.is_none(),
                "旧版 v1 主动关闭不算「系统暂停」: got {:?}",
                status.paused_reason
            );

            // 但**开着**的 v1 同意(版本过期)⇒ 上传确实被暂停 ⇒ 必须
            // 明说「同意版本变了,需重新确认」。
            let mut stale_v1 = enabled_state("user-a");
            stale_v1.consent_version = Some(LEGACY_V1_CONSENT_VERSION.to_string());
            env.write_state(&stale_v1);
            let status = env.engine.status();
            assert_eq!(
                status.paused_reason.as_deref(),
                Some("consent_version_changed"),
                "同意版本过期(且仍在上传)必须明说"
            );

            // 用户主动关闭 ⇒ 不是「被暂停」(没有 paused_reason),
            // 但回填抑制原因仍是 toggle_off。
            let mut toggled = enabled_state("user-a");
            disable_toggle(
                &mut toggled,
                dt("2026-10-25T08:20:00Z"),
                UploadBucketSize::Hour,
            );
            env.write_state(&toggled);
            let status = env.engine.status();
            assert!(!status.enabled);
            assert!(
                status.paused_reason.is_none(),
                "用户主动关闭不是「被暂停」: got {:?}",
                status.paused_reason
            );
            assert_eq!(
                status.backfill_suppression_reason.as_deref(),
                Some("toggle_off")
            );
        }

        #[test]
        fn cloud_usage_direct_scope_builds_without_proxy_credentials() {
            let _guard = crate::test_support::ProxyRuntimeTestGuard::direct();
            kaya_core::net::proxy::install_unavailable_with_direct_scopes(
                "proxy credentials unavailable".into(),
                vec![kaya_core::net::proxy::ProxyScope::Usage],
            );
            let client = CloudClient::lazy_with_timeout(
                "http://usage.invalid",
                Arc::new(FakeTokens::new(&["token"])),
                None,
            );
            client
                .http()
                .expect("用量范围显式直连时不应被代理凭据故障阻断");

            kaya_core::net::proxy::install_unavailable("proxy configuration unreadable".into());
            assert_eq!(client.http().unwrap_err(), UploadError::Network);
        }

        #[test]
        fn cloud_blocking_client_cache_wait_rechecks_generation_after_lock() {
            let _guard = crate::test_support::ProxyRuntimeTestGuard::direct();
            let client = Arc::new(CloudClient::lazy_with_timeout(
                "http://usage.invalid",
                Arc::new(FakeTokens::new(&["token"])),
                None,
            ));
            client.http().unwrap();
            let held = client.http.lock().unwrap();
            let worker = client.clone();
            let (started, ready) = std::sync::mpsc::sync_channel(0);
            let task = std::thread::spawn(move || {
                started.send(()).unwrap();
                worker.http()
            });
            ready.recv().unwrap();
            // 无墙钟上界;状态在锁释放前已变更,无论worker调度先后都必须拒绝。
            for _ in 0..100_000 {
                std::thread::yield_now();
            }
            kaya_core::net::proxy::install_unavailable("changed during cache wait".into());
            drop(held);
            assert!(matches!(task.join().unwrap(), Err(UploadError::Network)));
        }

        #[tokio::test]
        async fn cloud_401_replay_refreshes_proxy_after_token_wait() {
            let guard = crate::test_support::ProxyRuntimeTestGuard::direct();
            let a =
                crate::test_support::spawn_recording_http_proxy_with_status("{}".into(), 401).await;
            let b = crate::test_support::spawn_recording_http_proxy(proxy_coverage_body()).await;
            guard.install(proxy_config(a.addr.port()));
            struct SwitchingTokens(u16);
            #[async_trait]
            impl TokenProvider for SwitchingTokens {
                async fn token(&self, force: bool) -> Result<String, UploadError> {
                    if force {
                        kaya_core::net::proxy::install(proxy_config(self.0));
                    }
                    Ok("fresh".into())
                }
            }
            struct ReplayAllowed;
            #[async_trait]
            impl ReplayGuard for ReplayAllowed {
                async fn check(&self) -> Result<(), UploadError> {
                    Ok(())
                }
            }
            let client = CloudClient::lazy_with_timeout(
                "http://usage.invalid",
                Arc::new(SwitchingTokens(b.addr.port())),
                None,
            );
            client.set_replay_guard(Arc::new(ReplayAllowed));
            coverage(&client, "old").await.unwrap();
            assert_eq!(a.hits(), 1);
            assert_eq!(b.hits(), 1, "401刷新等待后重放必须走B");
        }

        // ── 代理代次(2026-10-30 review)────────────────────────────────

        /// 惰性客户端:代理不可用 ⇒ 可重试 Network(不是永久错误);
        /// 代理恢复后代次变化 ⇒ 下一次请求走新代理;A→B 切换立即生效。
        #[tokio::test]
        async fn lazy_cloud_client_retries_after_proxy_unavailable_and_switches() {
            let guard = crate::test_support::ProxyRuntimeTestGuard::unavailable();
            let proxy_a =
                crate::test_support::spawn_recording_http_proxy(proxy_coverage_body()).await;
            let proxy_b =
                crate::test_support::spawn_recording_http_proxy(proxy_coverage_body()).await;
            let tokens: Arc<dyn TokenProvider> = Arc::new(FakeTokens::new(&["tok-a"]));
            let client = CloudClient::lazy_with_timeout("http://usage.invalid", tokens, None);

            assert_eq!(
                coverage(&client, "tok-a").await.unwrap_err(),
                UploadError::Network,
                "代理不可用必须是可重试错误(worker 退避后还能再来)"
            );
            assert_eq!(proxy_a.hits(), 0);

            guard.install(proxy_config(proxy_a.addr.port()));
            coverage(&client, "tok-a").await.unwrap();
            assert_eq!(proxy_a.hits(), 1);
            let request = proxy_a.requests().remove(0);
            assert!(
                request.starts_with("GET http://usage.invalid/user/usage/tokens/coverage"),
                "请求必须走 absolute-form 代理: {request}"
            );

            // 运行期切代理 A → B:代次变化 ⇒ 下一次请求必须打到 B。
            guard.install(proxy_config(proxy_b.addr.port()));
            coverage(&client, "tok-a").await.unwrap();
            assert_eq!(proxy_b.hits(), 1, "切代理后请求必须打到新代理");
            assert_eq!(proxy_a.hits(), 1, "旧代理不得再收到请求");
        }

        /// boot 时代理不可用:worker 仍能启动、失败可恢复;安装代理后代次
        /// 变化,推进退避后下一轮上传请求必须真的到达代理(不是只断言
        /// client 构造成功)。
        #[tokio::test(start_paused = true)]
        async fn worker_survives_unavailable_proxy_at_boot_and_recovers() {
            let guard = crate::test_support::ProxyRuntimeTestGuard::unavailable();
            let proxy =
                crate::test_support::spawn_recording_http_proxy(proxy_coverage_body()).await;
            let env = LazyProxyEnv::new("http://usage.invalid", "user-a");
            env.write_state(&enabled_state("user-a"));
            env.engine.set_usage_debounce(Duration::from_millis(10));
            env.engine.set_usage_max_wait(Duration::from_secs(1));

            let engine = env.engine.clone();
            let worker = tokio::spawn(async move { engine.run_worker().await });

            // 第一轮在 Unavailable 下尝试上传并失败(可重试),worker 不退出。
            let mut saw_retryable_error = false;
            for _ in 0..2_000 {
                if env.engine.status().last_error.as_deref() == Some("usage_upload_network") {
                    saw_retryable_error = true;
                    break;
                }
                tokio::time::advance(Duration::from_millis(1)).await;
                tokio::task::yield_now().await;
            }
            assert!(
                saw_retryable_error,
                "boot 代理不可用应记可重试 network 错误,实际状态: {:?}",
                env.engine.status()
            );
            assert_eq!(proxy.hits(), 0);

            // 代理恢复(代次 +1)。退避墙钟是 `Utc::now()+60s`,虚拟时钟
            // (`tokio::time::advance`)推不动它 ⇒ 测试直接清退避闸,再走
            // 生产同样的 kick 路径唤醒 worker。
            guard.install(proxy_config(proxy.addr.port()));
            {
                let mut rt = env.engine.runtime.lock().unwrap();
                rt.backoff_until = None;
                rt.backoff_step = 0;
            }
            env.engine.kick();
            tokio::time::advance(Duration::from_millis(1)).await;
            let mut uploaded = false;
            for _ in 0..5_000 {
                if proxy.hits() > 0 {
                    uploaded = true;
                    break;
                }
                tokio::time::advance(Duration::from_millis(1)).await;
                tokio::task::yield_now().await;
            }
            assert!(
                uploaded,
                "worker 必须在代理恢复后自行重试并经过代理发出请求"
            );
            // 请求到代理 ≠ 本轮已收尾:等 worker 处理完响应并清掉旧错误。
            let mut recovered = false;
            for _ in 0..5_000 {
                if env.engine.status().last_error.is_none() {
                    recovered = true;
                    break;
                }
                tokio::time::advance(Duration::from_millis(1)).await;
                tokio::task::yield_now().await;
            }
            assert!(
                recovered,
                "成功一轮必须清掉之前的 network 错误,实际状态: {:?}",
                env.engine.status()
            );
            worker.abort();
        }

        // ── 门禁 ──────────────────────────────────────────────────────────

        #[tokio::test]
        async fn commands_default_state_is_disabled_and_needs_consent() {
            let env = CmdEnv::new(Some("user-a")).await;
            let status = env.engine.status();
            assert!(!status.enabled, "缺省必须关闭");
            assert!(status.consent_required, "缺省必须要求同意");
            assert!(!status.revoked);
            assert!(!status.syncing);
            assert!(status.last_error.is_none());
            assert!(status.device_id.is_none(), "未落盘前不暴露设备 id");
        }

        #[tokio::test]
        async fn commands_enable_without_login_returns_login_required() {
            let env = CmdEnv::new(None).await;
            let err = env
                .engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap_err();
            assert_eq!(err.code(), "usage_upload_login_required");
            assert!(!env.engine.status().enabled, "未登录不得开启");
        }

        #[tokio::test]
        async fn commands_enable_with_stale_consent_returns_consent_required() {
            let env = CmdEnv::new(Some("user-a")).await;
            let err = env
                .engine
                .set_enabled(true, Some("kaya-usage-upload-v0"))
                .await
                .unwrap_err();
            assert_eq!(err.code(), "usage_upload_consent_required");
            assert!(!env.engine.status().enabled);
        }

        #[tokio::test]
        async fn commands_enable_with_current_consent_persists_device_and_enables() {
            let env = CmdEnv::new(Some("user-a")).await;
            let status = env
                .engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            assert!(status.enabled);
            assert!(!status.consent_required);
            assert_eq!(status.consent_version, USAGE_UPLOAD_CONSENT_VERSION);
            let state = env.state();
            assert!(state.enabled);
            assert_eq!(state.account_id.as_deref(), Some("user-a"));
            assert!(is_valid_device_id(&state.device_id));
            assert_eq!(status.device_id.as_deref(), Some(state.device_id.as_str()));
        }

        #[tokio::test]
        async fn commands_disable_does_not_call_cloud() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let before = env.requests().await.len();
            let status = env.engine.set_enabled(false, None).await.unwrap();
            assert!(!status.enabled);
            assert!(
                !status.consent_required,
                "关开关不改同意(再打开无需重新点同意)"
            );
            let after = env.requests().await;
            assert_eq!(after.len(), before, "关开关不得有任何云端请求");
            assert!(
                !after.iter().any(|r| r.method == "DELETE"),
                "关开关不得调用云端 DELETE"
            );
            let state = env.state();
            assert!(!state.enabled);
            assert_eq!(
                state.consent_version.as_deref(),
                Some(USAGE_UPLOAD_CONSENT_VERSION)
            );
        }

        // ── 关开关 vs 跨进程锁(第三轮 review 修复)─────────────────────────
        //
        // `Locked`(另一个 kaya 进程占着跨进程锁)是**竞争性失败** ⇒ 关闭
        // 态必须**带界重试**(只重试 `Locked`),否则用户点「关闭上传」时
        // 恰好撞上另一个进程的同步 ⇒ 关闭态没落盘 ⇒ 状态仍是「已开启」
        // (用户以为关了,实际还在传)。

        #[tokio::test]
        async fn commands_disable_retries_while_lock_is_held_then_succeeds() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();

            // 模拟另一个 kaya 进程(或本进程的在途同步)持着跨进程锁。
            let mut lock = UploadFileLock::open(&env.lock_file).unwrap();
            let guard = lock.try_write().unwrap();

            let engine = env.engine.clone();
            let baseline = engine.deps.mutate_attempts.load(Ordering::SeqCst);
            let handle = tokio::spawn(async move { engine.set_enabled(false, None).await });
            // 等第二次尝试开始再释放:计数在 mutate 入口自增,若第一次
            // 计数刚前进就放锁,首次 try_lock 可能还没执行 ⇒ 直接成功,
            // 断言 >= 2 会假性失败(计数 ≠ 已撞锁)。
            for _ in 0..500 {
                if env.engine.deps.mutate_attempts.load(Ordering::SeqCst) > baseline + 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            drop(guard);
            drop(lock);

            let status = handle.await.unwrap().expect("锁释放后关闭必须成功");
            let attempts = env.engine.deps.mutate_attempts.load(Ordering::SeqCst) - baseline;
            assert!(
                attempts >= 2,
                "第一次尝试应当撞锁并重试(尝试次数 >= 2),实际 {attempts}"
            );
            assert!(!status.enabled, "关闭态必须真的落盘");
            let state = env.state();
            assert!(!state.enabled, "状态文件必须已关闭");
            assert!(state.cursor.is_some(), "关开关要把游标推到下一个桶边界");
            assert!(
                !env.engine.deps.cancel.load(Ordering::SeqCst),
                "关闭流程结束后必须复位取消闸"
            );
        }

        #[tokio::test]
        async fn commands_disable_returns_locked_after_bounded_retries() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            // 锁一直被占 ⇒ 每次尝试都 `Locked` ⇒ 有界重试后如实报错。
            let mut lock = UploadFileLock::open(&env.lock_file).unwrap();
            let _guard = lock.try_write().unwrap();
            let baseline = env.engine.deps.mutate_attempts.load(Ordering::SeqCst);
            let err = env.engine.set_enabled(false, None).await.unwrap_err();
            assert_eq!(err.code(), "usage_upload_locked");
            let attempts = env.engine.deps.mutate_attempts.load(Ordering::SeqCst) - baseline;
            assert_eq!(attempts, 3, "Locked 必须有界重试 3 次,实际 {attempts}");
            assert!(
                env.state().enabled,
                "关闭态没落盘 ⇒ 状态仍是已开启(不得谎报已关闭)"
            );
            assert!(
                !env.engine.deps.cancel.load(Ordering::SeqCst),
                "失败也必须复位取消闸(一次失败的关闭不得永久抑制同步)"
            );
        }

        #[tokio::test]
        async fn commands_disable_non_locked_failure_is_not_retried() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            // 写盘必失败(`StateIo`)—— 非竞争性失败 ⇒ 不得重试。
            env.block_state_writes();
            let baseline = env.engine.deps.mutate_attempts.load(Ordering::SeqCst);
            let err = env.engine.set_enabled(false, None).await.unwrap_err();
            assert_eq!(err.code(), "usage_upload_state_io");
            let attempts = env.engine.deps.mutate_attempts.load(Ordering::SeqCst) - baseline;
            assert_eq!(attempts, 1, "非 Locked 失败不得重试,实际尝试 {attempts} 次");
            assert!(
                !env.engine.deps.cancel.load(Ordering::SeqCst),
                "失败也必须复位取消闸"
            );
        }

        #[tokio::test]
        async fn commands_enable_kicks_worker_into_immediate_upload() {
            let env = CmdEnv::new(Some("user-a")).await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code": 0, "data": {}, "message": "ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(0, json!([])),
            )
            .await;

            // worker 先跑一轮(此时未同意 ⇒ 零网络),随后进入 60s 等待。
            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            tokio::time::sleep(Duration::from_millis(120)).await;

            // 同意 ⇒ 立即 kick ⇒ 不等 60s 就该拉一次 coverage。
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            assert!(
                wait_for_coverage(&env.server, Duration::from_secs(15)).await,
                "同意后必须被立即 kick(不能等 60s 轮询)"
            );
        }

        #[tokio::test]
        async fn commands_sync_now_after_revoke_does_zero_network() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            disable_for_revoke(&mut state);
            env.write_state(&state);
            let status = env.engine.sync_now().await.unwrap();
            assert!(status.revoked);
            assert!(!status.enabled);
            assert!(
                env.requests().await.is_empty(),
                "撤销后 sync_now 必须零网络"
            );
        }

        #[tokio::test]
        async fn commands_concurrent_sync_now_is_single_flight() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_delay(Duration::from_millis(400))
                        .set_body_json(coverage_body("hour", 90, "2026-10-25T08:00:00Z")),
                )
                .mount(&env.server)
                .await;
            let engine = env.engine.clone();
            let first = tokio::spawn({
                let e = engine.clone();
                async move { e.sync_now().await.unwrap() }
            });
            // 等第一轮真的进入「同步中」再发第二轮:有界轮询取代固定
            // sleep(慢 runner 上 80ms 可能连第一轮都还没起跑)。
            let mut started = false;
            for _ in 0..500 {
                if engine.status().syncing {
                    started = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(started, "第一轮 sync_now 必须在 5s 内进入「同步中」");
            let second = engine.sync_now().await.unwrap();
            let _ = first.await.unwrap();
            assert!(second.syncing, "并发调用应看到在途同步");
            assert_eq!(second.last_result.as_deref(), Some("already_syncing"));
            let reqs = env.requests().await;
            assert_eq!(
                count(&reqs, "/coverage"),
                1,
                "并发 sync_now 必须单飞(不叠加请求)"
            );
        }

        #[tokio::test]
        async fn commands_sync_result_reports_synced_and_updated_buckets() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            state.cursor = Some(dt("2026-10-25T07:00:00Z"));
            env.write_state(&state);
            env.write_event("2026-10-25T07:30:00Z", "builtin", "default");
            mount_cloud(&env.server, None).await;

            let status = env.engine.sync_now().await.unwrap();
            assert_eq!(status.last_result.as_deref(), Some("synced"));
            assert_eq!(status.last_result_buckets, Some(0));
            assert!(status.last_sync_at.is_some());
        }

        #[tokio::test]
        async fn automatic_no_new_data_preserves_manual_sync_result() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            state.cursor = Some(dt("2026-10-25T07:00:00Z"));
            env.write_state(&state);
            env.write_event("2026-10-25T07:30:00Z", "builtin", "default");
            mount_cloud(&env.server, None).await;
            env.engine.sync_now().await.unwrap();

            env.engine.run_round_auto().await.unwrap();

            let status = env.engine.status();
            assert_eq!(status.last_result.as_deref(), Some("synced"));
            assert_eq!(status.last_result_buckets, Some(0));
        }

        #[tokio::test]
        async fn automatic_non_empty_results_replace_manual_sync_result() {
            let env = CmdEnv::new(Some("user-a")).await;
            let uploaded = || SyncOutcome {
                batches_sent: 1,
                ..Default::default()
            };
            let cases = vec![
                (Err(UploadError::Network), "error", None),
                (
                    Ok(SyncOutcome::skipped("device_revoked")),
                    "skipped",
                    Some("device_revoked"),
                ),
                (
                    Ok(SyncOutcome::skipped("cancelled")),
                    "skipped",
                    Some("cancelled"),
                ),
                (
                    Ok(SyncOutcome::skipped(CURSOR_AHEAD_SKIP)),
                    "waiting_next_bucket",
                    None,
                ),
            ];

            for (result, expected_kind, expected_reason) in cases {
                env.engine.record_result(&Ok(uploaded()), true);
                env.engine.record_result(&result, false);

                let status = env.engine.status();
                assert_eq!(status.last_result.as_deref(), Some(expected_kind));
                assert_eq!(status.last_result_reason.as_deref(), expected_reason);
            }
        }

        #[tokio::test]
        async fn commands_sync_result_no_new_data_and_last_sync_survives_restart() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            mount_cloud(&env.server, None).await;

            let status = env.engine.sync_now().await.unwrap();
            assert_eq!(status.last_result.as_deref(), Some("no_new_data"));
            assert!(status.last_sync_at.is_some());

            let restarted = env.restart_engine();
            assert!(restarted.status().last_sync_at.is_some());
        }

        #[tokio::test]
        async fn commands_sync_result_waiting_next_bucket_includes_cursor() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            state.cursor = Some(dt("2026-10-25T09:00:00Z"));
            env.write_state(&state);
            mount_cloud(&env.server, None).await;

            let status = env.engine.sync_now().await.unwrap();
            assert_eq!(status.last_result.as_deref(), Some("waiting_next_bucket"));
            assert_eq!(
                status.waiting_until.as_deref(),
                Some("2026-10-25T09:00:00+00:00")
            );
        }

        #[tokio::test]
        async fn commands_event_floor_ahead_of_server_time_waits_without_success() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            state.cursor = Some(dt("2026-10-25T08:00:00Z"));
            state.events_not_before = Some(dt("2026-10-25T08:20:00Z"));
            state.last_sync_at = Some(dt("2026-10-25T07:00:00Z"));
            env.write_state(&state);
            mount_cloud(&env.server, None).await;

            let status = env.engine.sync_now().await.unwrap();
            assert_eq!(status.last_result.as_deref(), Some("waiting_next_bucket"));
            assert_eq!(
                status.waiting_until.as_deref(),
                Some("2026-10-25T08:20:00+00:00")
            );
            assert_eq!(
                status.last_sync_at.as_deref(),
                Some("2026-10-25T07:00:00+00:00"),
                "等待不得刷新最近成功同步时间"
            );

            let persisted = env.state();
            assert_eq!(persisted.cursor, Some(dt("2026-10-25T08:00:00Z")));
            assert_eq!(persisted.last_sync_at, Some(dt("2026-10-25T07:00:00Z")));
            let reqs = captured(&env.server).await;
            assert!(!reqs.iter().any(|r| r.path == "/user/devices"));
            assert!(
                !reqs.iter().any(|r| {
                    r.path == "/user/usage/tokens/batch" || r.path == "/user/usage/tokens/backfill"
                }),
                "等待时零摄入"
            );
        }

        #[tokio::test]
        async fn commands_sync_result_error_keeps_fixed_error_code() {
            let env =
                CmdEnv::new_with_script(Some("user-a"), vec![Err(UploadError::Network)]).await;
            env.write_state(&enabled_state("user-a"));

            let status = env.engine.sync_now().await.unwrap();
            assert_eq!(status.last_result.as_deref(), Some("error"));
            assert_eq!(status.last_error.as_deref(), Some("usage_upload_network"));
        }

        #[tokio::test]
        async fn commands_device_revoked_persists_revoked_state_and_stops_uploads() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                    "code": 4003,
                    "error": "device_revoked",
                    "message": "revoked"
                })))
                .mount(&env.server)
                .await;
            let status = env.engine.sync_now().await.unwrap();
            assert!(status.revoked, "撤销必须立刻反映到状态");
            assert!(!status.enabled);
            assert_eq!(
                status.last_error.as_deref(),
                Some("usage_upload_device_revoked")
            );
            let state = env.state();
            assert!(state.revoked && !state.enabled, "撤销必须持久化");
            let before = env.requests().await.len();
            let events_before = env.status_events.lock().unwrap().len();
            let skipped = env.engine.sync_now().await.unwrap();
            assert_eq!(env.requests().await.len(), before, "撤销后不得再有任何请求");
            assert_eq!(skipped.last_result.as_deref(), Some("skipped"));
            assert_eq!(
                skipped.last_result_reason.as_deref(),
                Some("device_revoked"),
                "零发送的跳过必须带原因(前端据此选「没有数据发送到云端」文案)"
            );
            let events = env.status_events.lock().unwrap();
            assert!(events.len() > events_before, "撤销跳过也必须推送状态");
            assert_eq!(
                events.last().and_then(|s| s.last_result_reason.as_deref()),
                Some("device_revoked")
            );
        }

        #[tokio::test]
        async fn commands_account_change_stops_upload_and_requires_new_consent() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.session.set_account(Some("user-b"));
            let changed = env.engine.converge().await.unwrap();
            assert!(changed, "worker 必须实际检测账号变化");
            let state = env.state();
            assert!(!state.enabled, "换账号后必须停上传");
            assert_eq!(state.account_id.as_deref(), Some("user-b"));
            assert!(state.consent_version.is_none(), "换账号后必须重新 consent");
            let status = env.engine.status();
            assert!(status.consent_required);
            assert!(env.requests().await.is_empty(), "账号变化收敛不得触网");
        }

        // ── C1:首次 consent 之前的账号切换(跨账号历史隔离)──────────────

        /// C1:**从未同意过**(上传一直关闭)时切账号 ⇒ 新账号首次同意
        /// **不得**回填旧账号的历史,只传新数据;观察基线必须跨重启保留。
        #[tokio::test]
        async fn c1_disabled_account_switch_before_first_consent_never_backfills_history() {
            let env = CmdEnv::new(Some("user-a")).await;
            assert!(!env.state_file.exists(), "全新安装:状态文件不存在");

            // A 账号期间产生的历史事件(在观察基线之前)。
            let now = Utc::now();
            env.write_event(
                &(now - chrono::Duration::hours(3)).to_rfc3339(),
                "builtin",
                "default",
            );

            // 首次观察(A):只建立账号基线;是否回填由后续 v2 明确同意决定。
            assert!(
                env.engine.converge().await.unwrap(),
                "首次观察必须建立账号基线"
            );
            let s = env.state();
            assert_eq!(s.account_id.as_deref(), Some("user-a"));
            assert!(!s.backfill_suppressed);
            assert!(!s.backfill_done);
            assert!(s.cursor.is_none());

            // 切到 B(仍未同意,上传一直关闭)。
            env.session.set_account(Some("user-b"));
            assert!(
                env.engine.converge().await.unwrap(),
                "关闭态的账号变化也必须被收敛"
            );
            let s = env.state();
            assert_eq!(s.account_id.as_deref(), Some("user-b"));
            assert!(!s.enabled);
            assert!(s.consent_version.is_none());
            assert!(s.backfill_suppressed);
            assert_eq!(
                s.backfill_suppression_reason,
                Some(BackfillSuppressionReason::AccountChange)
            );
            let cursor = s
                .cursor
                .expect("换账号后必须推进游标(尚未重新授权前只从下一桶开始)");

            // 重启:新引擎读同一状态文件(观察基线跨重启保留)。
            let engine = env.restart_engine();
            assert_eq!(
                env.state().account_id.as_deref(),
                Some("user-b"),
                "观察基线必须跨重启持久化"
            );

            // B 首次 consent。
            engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let s = env.state();
            assert_eq!(s.account_id.as_deref(), Some("user-b"));
            assert!(s.backfill_suppressed, "换账号后不得回填旧账号历史");

            // 首次 coverage 只确立下一完整桶；第二轮才上传边界后的新数据。
            let boundary = cursor + chrono::Duration::hours(1);
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &cursor.to_rfc3339(),
                )))
                .up_to_n_times(1)
                .mount(&env.server)
                .await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &(boundary + chrono::Duration::hours(1)).to_rfc3339(),
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;
            // 边界之后的新事件(B 的)。
            env.write_event(
                &(boundary + chrono::Duration::minutes(10)).to_rfc3339(),
                "builtin",
                "default",
            );

            engine.sync_now().await.unwrap();
            engine.sync_now().await.unwrap();

            let reqs = env.requests().await;
            assert_eq!(
                count(&reqs, "/tokens/backfill"),
                0,
                "旧账号历史不得回填给新账号"
            );
            assert_eq!(count(&reqs, "/tokens/batch"), 1, "只传新数据");
            let batch = reqs
                .iter()
                .find(|r| r.path == "/user/usage/tokens/batch")
                .expect("必须有普通批次");
            let buckets = batch.body["buckets"].as_array().unwrap();
            assert_eq!(buckets.len(), 1, "只传游标之后的桶");
            assert_eq!(
                buckets[0]["bucket_start"],
                UploadBucketSize::Hour
                    .floor(boundary + chrono::Duration::minutes(10))
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                "桶起点必须是游标所在桶"
            );
        }

        /// C1 的另一半:**真正的新用户**(首次观察时没有任何历史事件)⇒
        /// 首次 consent 仍然可以回填最近 30 天。
        #[tokio::test]
        async fn c1_empty_first_observation_still_allows_thirty_day_backfill() {
            let env = CmdEnv::new(Some("user-a")).await;
            // 用量目录为空 ⇒ 没有历史事件。
            assert!(
                env.engine.converge().await.unwrap(),
                "首次观察必须建立账号基线"
            );
            let s = env.state();
            assert_eq!(s.account_id.as_deref(), Some("user-a"));
            assert!(
                !s.backfill_suppressed,
                "没有历史事件 ⇒ 不得抑制回填(全新用户仍要能回填 30 天)"
            );
            assert!(!s.backfill_done);
            assert!(s.cursor.is_none(), "没有历史 ⇒ 不推进游标");

            // 首次 consent 仍走 30 天回填。
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let s = env.state();
            assert!(!s.backfill_suppressed);
            let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:20:00Z");
            let w = next_window(&s, &cov, Utc::now());
            assert_eq!(w.backfill, Some(30), "全新安装首次同意仍要回填 30 天");
        }

        /// 接受的窗口(2026-10-27,PR #140 review 拍板,设计文档
        /// `2026-10-27-usage-upload-experience-design.md`「隐私与兼容性
        /// 边界」):**未被观察到的**账号切换 —— ≤v3.2.1 没有上传器、
        /// 不写状态文件,期间 A→B 换了账号再直升本版 —— 与「同账号
        /// 直升且有历史」形状完全不可区分(都是「无状态文件 + 盘上有
        /// 历史 + 首次观察到的就是当前账号」)⇒ 首次观察只建基线、
        /// **不置抑制**,B 的首次 v2 同意照常回填本机最近 30 天(其中
        /// 可能包含 A 的聚合用量)。这条测试锁住「接受窗口」的语义;
        /// 该窗口已在 consent 预览 / 契约 / PRIVACY 中英披露。
        #[tokio::test]
        async fn c1_unobserved_switch_with_unattributable_history_backfills_on_first_consent() {
            let env = CmdEnv::new(Some("user-b")).await;
            assert!(!env.state_file.exists(), "直升形态:没有状态文件");

            // 「A 时代」的历史事件(归属无法证明)。
            let now = Utc::now();
            env.write_event(
                &(now - chrono::Duration::hours(3)).to_rfc3339(),
                "builtin",
                "default",
            );

            // 首次观察到的就是 B:只建基线,不因已有历史置抑制。
            assert!(
                env.engine.converge().await.unwrap(),
                "首次观察必须建立账号基线"
            );
            let s = env.state();
            assert_eq!(s.account_id.as_deref(), Some("user-b"));
            assert!(
                !s.backfill_suppressed,
                "归属不明的历史不再触发抑制(接受的窗口)"
            );
            assert!(s.cursor.is_none(), "首次观察不得推进游标");

            // B 首次 consent ⇒ 回填照常发生(含归属不明的历史)。
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let server_time = now + chrono::Duration::hours(1);
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_time.to_rfc3339(),
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(1, json!([])),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            env.engine.sync_now().await.unwrap();

            let reqs = env.requests().await;
            assert_eq!(
                count(&reqs, "/tokens/backfill"),
                1,
                "首次观察 + 归属不明的历史 ⇒ 首次同意照常回填(接受的窗口)"
            );
        }

        // ── I2:token 失败必须保留错误类别 ─────────────────────────────────

        /// 本机**模型库**读不动 ⇒ 整轮失败(零上传、零游标推进),但
        /// 归**可重试**(退避阶梯)—— 不是永久错误、不是自动暂停。
        ///
        /// 理由:从上传器视角这是本机**瞬时 I/O 故障**(同步盘占用 /
        /// 半写 / 权限临时变化)。归 `Permanent` 会让自动同步永久停
        /// 掉(只等手动),用户看到的也只是「操作失败」。
        #[tokio::test]
        async fn model_library_read_failure_is_retryable_and_fails_closed() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.write_event("2026-10-25T07:30:00Z", "p_aaaa1111", "model-a");
            mount_cloud(&env.server, None).await;
            // 模型库损坏(providers 不是数组)⇒ 读失败。
            std::fs::write(
                &env.model_file,
                br#"{"version":2,"providers":"not-an-array"}"#,
            )
            .unwrap();

            let status = env.engine.sync_now().await.unwrap();
            assert_eq!(
                status.last_error.as_deref(),
                Some("usage_upload_model_library_unreadable"),
                "模型库读不动必须有专属错误码"
            );
            {
                let rt = env.engine.runtime.lock().unwrap();
                assert!(
                    !rt.auto_paused,
                    "模型库读不动不得永久暂停自动同步(本机瞬时 I/O 故障)"
                );
                assert!(
                    rt.backoff_until.is_some(),
                    "模型库读不动必须进退避阶梯(恢复后自动重试)"
                );
            }
            // fail-closed:零摄入、零游标推进。
            assert_eq!(
                count(&env.requests().await, "/backfill"),
                0,
                "读库失败零上传"
            );
            assert_eq!(count(&env.requests().await, "/batch"), 0, "读库失败零上传");
            assert_eq!(env.state().cursor, Some(dt("2026-10-25T08:00:00Z")));
        }

        /// I2:首次取 token **网络失败** ⇒ 进退避阶梯(可重试),网络恢复后
        /// 自动重试 —— 不得当成永久错误把自动同步永久停掉。
        #[tokio::test]
        async fn worker_network_token_failure_backs_off_and_recovers() {
            let env = CmdEnv::new_with_script(
                Some("user-a"),
                vec![Err(UploadError::Network), Ok("tok-a".to_string())],
            )
            .await;
            env.write_state(&enabled_state("user-a"));
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(0, json!([])),
            )
            .await;

            // 第一轮:取 token 网络失败。
            let status = env.engine.sync_now().await.unwrap();
            assert_eq!(
                status.last_error.as_deref(),
                Some("usage_upload_network"),
                "网络失败必须保留网络类别"
            );
            {
                let rt = env.engine.runtime.lock().unwrap();
                assert!(
                    !rt.auto_paused,
                    "网络失败不得永久暂停自动同步(否则网络恢复也不会重试)"
                );
                assert!(rt.backoff_until.is_some(), "网络失败必须进退避阶梯");
            }
            assert!(!env.engine.should_run(Utc::now()), "退避期内不得再跑");

            // 网络恢复:退避到期 ⇒ 自动重试成功。
            {
                let mut rt = env.engine.runtime.lock().unwrap();
                rt.backoff_until = Some(Utc::now() - chrono::Duration::seconds(1));
            }
            assert!(
                env.engine.should_run(Utc::now()),
                "退避到期后必须能自动重试"
            );
            let status = env.engine.sync_now().await.unwrap();
            assert!(
                status.last_error.is_none(),
                "网络恢复后必须成功: {:?}",
                status.last_error
            );
            assert!(
                count(&env.requests().await, "/coverage") >= 1,
                "恢复后必须真的发了请求"
            );
        }

        /// I2:401 强制刷新时**网络失败** ⇒ 同样是可重试的网络错误(不得
        /// 变成永久错误,也不得当成「会话失效」)。
        #[tokio::test]
        async fn worker_force_refresh_network_failure_stays_retryable() {
            let env = CmdEnv::new_with_script(
                Some("user-a"),
                vec![Ok("tok-a".to_string()), Err(UploadError::Network)],
            )
            .await;
            env.write_state(&enabled_state("user-a"));
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(
                    ResponseTemplate::new(401).set_body_json(
                        json!({"code":401,"error":"unauthorized","message":"expired"}),
                    ),
                )
                .up_to_n_times(1)
                .mount(&env.server)
                .await;

            let status = env.engine.sync_now().await.unwrap();
            assert_eq!(
                status.last_error.as_deref(),
                Some("usage_upload_network"),
                "强制刷新时的网络失败必须保留网络类别"
            );
            let rt = env.engine.runtime.lock().unwrap();
            assert!(!rt.auto_paused, "强制刷新网络失败不得永久暂停自动同步");
            assert!(rt.backoff_until.is_some(), "必须进退避阶梯");
            assert!(
                rt.await_login_epoch.is_none(),
                "网络失败不是会话失效(不必等登录代际变化)"
            );
        }

        // ── M1:状态 DTO 的开启 / 回填口径 ─────────────────────────────────

        /// M1:默认(未开启)状态**不得**显示「正在回填」—— 零上传却提示
        /// 回填 30 天会误导用户。
        #[tokio::test]
        async fn commands_default_state_does_not_show_backfill_pending() {
            let env = CmdEnv::new(Some("user-a")).await;
            let status = env.engine.status();
            assert!(!status.enabled);
            assert!(!status.backfill_pending, "未开启时不得显示「正在回填」");
        }

        /// M1:同意版本过期 ⇒ **不得**显示为有效开启,且必须要求重新同意。
        #[tokio::test]
        async fn commands_stale_consent_is_not_enabled_and_requires_new_consent() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            state.consent_version = Some("kaya-usage-upload-v0".into());
            state.backfill_done = false;
            env.write_state(&state);
            let status = env.engine.status();
            assert!(
                !status.enabled,
                "过期同意不得显示为已开启(后端其实会静默跳过)"
            );
            assert!(status.consent_required, "过期同意必须要求重新同意");
            assert!(!status.backfill_pending, "过期同意时不得显示「正在回填」");
        }

        /// M1:真正开启且还没回填 ⇒ 才显示「正在回填」。
        #[tokio::test]
        async fn commands_enabled_state_shows_backfill_pending_before_first_backfill() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            state.backfill_done = false;
            env.write_state(&state);
            let status = env.engine.status();
            assert!(status.enabled);
            assert!(status.backfill_pending, "已开启且未回填 ⇒ 显示回填中");
        }

        #[tokio::test]
        async fn minor_cancelled_preserves_previous_error_and_retry_state() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.engine.handle_error(UploadError::Network).await;
            let before = env.engine.runtime.lock().unwrap().backoff_until;
            env.engine.handle_error(UploadError::Cancelled).await;
            let rt = env.engine.runtime.lock().unwrap();
            assert_eq!(rt.last_error.as_deref(), Some("usage_upload_network"));
            assert_eq!(rt.backoff_until, before);
        }

        #[tokio::test]
        async fn minor_manual_lock_is_zero_send_retry_result() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.engine.record_result(&Err(UploadError::Locked), true);
            let status = env.engine.status();
            assert_eq!(status.last_result.as_deref(), Some("skipped"));
            assert_eq!(status.last_result_reason.as_deref(), Some("locked_manual"));
        }

        // ── 退避 / 错误分类 ───────────────────────────────────────────────

        #[tokio::test]
        async fn worker_network_error_backoff_ladder_is_capped_at_16m() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut waits = Vec::new();
            for _ in 0..6 {
                env.engine.handle_error(UploadError::Network).await;
                let now = Utc::now();
                let until = env.engine.runtime.lock().unwrap().backoff_until.unwrap();
                waits.push((until - now).num_seconds());
            }
            for (got, want) in waits.iter().zip([60i64, 120, 240, 480, 960, 960]) {
                assert!(
                    (*got - want).abs() <= 3,
                    "退避阶梯应为 1m→2m→4m→8m→16m→16m,实际 {got}s(期望 {want}s)"
                );
            }
        }

        #[tokio::test]
        async fn worker_retry_after_takes_priority_over_ladder() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.engine
                .handle_error(UploadError::RetryAfter { seconds: 900 })
                .await;
            let until = env.engine.runtime.lock().unwrap().backoff_until.unwrap();
            assert!(
                (until - Utc::now()).num_seconds() >= 895,
                "429 必须优先用 Retry-After"
            );
        }

        /// 429 的 `Retry-After` 是服务端可控输入:天文秒数必须被钳制 ——
        /// `Utc::now() + Duration::seconds(u64::MAX as i64)` 溢出 panic 会
        /// 毒化 runtime 互斥锁,`SyncingReset` 的 Drop 兜底再 panic 一次
        /// 就是进程 abort。
        #[tokio::test]
        async fn worker_retry_after_clamps_astronomical_values() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.engine
                .handle_error(UploadError::RetryAfter { seconds: u64::MAX })
                .await;
            let until = env.engine.runtime.lock().unwrap().backoff_until.unwrap();
            let delta = (until - Utc::now()).num_seconds();
            assert!(
                delta > 0 && delta <= MAX_RETRY_AFTER_SECS as i64,
                "天文 Retry-After 必须钳到 {MAX_RETRY_AFTER_SECS}s 以内,实际 {delta}s"
            );
        }

        #[tokio::test]
        async fn worker_permanent_error_pauses_auto_retry_but_manual_can_retry() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.engine
                .handle_error(UploadError::Permanent("invalid_bucket"))
                .await;
            assert!(env.engine.runtime.lock().unwrap().auto_paused);
            assert!(!env.engine.should_run(Utc::now()), "永久错误后停自动重试");
        }

        #[tokio::test]
        async fn worker_waits_for_login_change_after_unauthorized() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.handle_error(UploadError::Unauthorized).await;
            assert!(
                !env.engine.should_run(Utc::now()),
                "401 之后必须等下一次登录态变化"
            );
            env.session.set_epoch(1);
            assert!(
                env.engine.should_run(Utc::now()),
                "登录态变化后恢复自动重试"
            );
        }

        /// 调度闸按**最新错误的类别**重建(2026-10-26 发版 review 修复):
        /// 永久错误之后的网络错误必须恢复可重试(解除 auto_paused、进退避
        /// 阶梯)—— 旧闸不得把后续可恢复的错误永久挡在自动同步之外。
        #[tokio::test]
        async fn worker_permanent_then_network_error_restores_retry() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine
                .handle_error(UploadError::Permanent("invalid_bucket"))
                .await;
            assert!(env.engine.runtime.lock().unwrap().auto_paused);
            assert!(!env.engine.should_run(Utc::now()));

            env.engine.handle_error(UploadError::Network).await;
            {
                let rt = env.engine.runtime.lock().unwrap();
                assert!(!rt.auto_paused, "可重试错误必须解除自动暂停");
                assert!(rt.backoff_until.is_some(), "网络错误必须进退避阶梯");
            }
            // 退避到期 ⇒ 自动重试恢复。
            {
                let mut rt = env.engine.runtime.lock().unwrap();
                rt.backoff_until = Some(Utc::now() - chrono::Duration::seconds(1));
            }
            assert!(
                env.engine.should_run(Utc::now()),
                "永久错误之后的网络错误,退避到期必须恢复自动重试"
            );
        }

        /// 401 之后的网络错误 / 429 必须解除「等登录代际」闸 —— 否则一次
        /// 401 之后,后续可恢复的错误会被旧闸永久挡住。
        #[tokio::test]
        async fn worker_unauthorized_then_retryable_error_clears_login_wait() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.handle_error(UploadError::Unauthorized).await;
            assert!(env
                .engine
                .runtime
                .lock()
                .unwrap()
                .await_login_epoch
                .is_some());

            env.engine.handle_error(UploadError::Network).await;
            {
                let rt = env.engine.runtime.lock().unwrap();
                assert!(rt.await_login_epoch.is_none(), "网络错误必须解除等登录闸");
                assert!(rt.backoff_until.is_some(), "网络错误必须进退避阶梯");
            }

            // 401 → 429 同理。
            env.engine.handle_error(UploadError::Unauthorized).await;
            assert!(env
                .engine
                .runtime
                .lock()
                .unwrap()
                .await_login_epoch
                .is_some());
            env.engine
                .handle_error(UploadError::RetryAfter { seconds: 30 })
                .await;
            let rt = env.engine.runtime.lock().unwrap();
            assert!(rt.await_login_epoch.is_none(), "429 必须解除等登录闸");
            assert!(rt.backoff_until.is_some(), "429 必须按 Retry-After 等待");
        }

        /// `syncing` 旗标:同步 future 被 drop(任务 abort)时必须复位,
        /// 否则状态会永久显示「同步中」。
        #[tokio::test]
        async fn syncing_flag_resets_when_round_future_is_aborted() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            // coverage 长延迟 ⇒ 同步卡在 await 上。
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_delay(std::time::Duration::from_secs(300))
                        .set_body_json(coverage_body("hour", 90, "2026-10-25T08:00:00Z")),
                )
                .mount(&env.server)
                .await;
            let engine = env.engine.clone();
            let handle = tokio::spawn(async move { engine.run_round().await });
            // 等到 syncing 置位(等条件,不靠固定墙钟)。
            let mut observed = false;
            for _ in 0..500 {
                if env.engine.status().syncing {
                    observed = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(observed, "在途同步必须把 syncing 置位");
            handle.abort();
            let _ = handle.await;
            assert!(
                !env.engine.status().syncing,
                "future 被 abort 后 syncing 必须复位(RAII 守卫)"
            );
        }

        // ── 一次性 coverage 重算恢复 ──────────────────────────────────────

        #[tokio::test]
        async fn commands_bucket_mismatch_recomputes_once_with_fresh_coverage() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.write_event("2026-10-25T08:30:00Z", "builtin", "default");
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    "2026-10-25T09:00:00Z",
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code": 0, "data": {}, "message": "ok"}),
            )
            .await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(FailTimesResponder::new(1, 400, "bucket_size_mismatch"))
                .mount(&env.server)
                .await;

            let status = env.engine.sync_now().await.unwrap();
            assert!(
                status.last_error.is_none(),
                "一次 fresh coverage 重算后应成功: {:?}",
                status.last_error
            );
            let reqs = env.requests().await;
            assert_eq!(count(&reqs, "/coverage"), 2, "重算必须重新拉一次 coverage");
            assert_eq!(count(&reqs, "/tokens/batch"), 2, "只允许一次重算重发");
        }

        #[tokio::test]
        async fn commands_bucket_mismatch_never_loops_forever() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.write_event("2026-10-25T08:30:00Z", "builtin", "default");
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    "2026-10-25T09:00:00Z",
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code": 0, "data": {}, "message": "ok"}),
            )
            .await;
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/batch"))
                .respond_with(FailTimesResponder::new(99, 400, "bucket_size_mismatch"))
                .mount(&env.server)
                .await;

            env.engine.sync_now().await.unwrap();
            let reqs = env.requests().await;
            assert_eq!(
                count(&reqs, "/tokens/batch"),
                2,
                "只允许一次 fresh coverage 重算(不得 tight loop)"
            );
            assert!(
                env.engine.runtime.lock().unwrap().auto_paused,
                "重算仍失败 ⇒ 停自动重试(手动可试)"
            );
        }

        // ── 直接 set_enabled 切账号(review fix round 1 Critical-1)──────

        /// 命令里切账号(worker 的 60s 收敛还没跑到)⇒ 必须自己完成
        /// 「换账号」转换:推进游标到下一桶边界 + 置回填抑制闩(身份
        /// 隔离)+ 作废旧同意;设备 id 保持稳定，重新授权从下一完整桶开始。
        ///
        /// `backfill_done` 两种取值都覆盖:true(同步过)与 false(从没同步
        /// 过 ⇒ 首轮本来会回填)。
        #[tokio::test]
        async fn commands_enable_with_different_account_cuts_history() {
            for backfill_done in [true, false] {
                let env = CmdEnv::new(Some("user-b")).await;
                let mut state = enabled_state("user-a");
                state.backfill_done = backfill_done;
                state.cursor = None;
                env.write_state(&state);

                let before = Utc::now();
                let status = env
                    .engine
                    .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                    .await
                    .unwrap();
                let after = Utc::now();
                assert!(status.enabled, "同意后应开启");
                assert!(!status.consent_required);

                let s = env.state();
                assert_eq!(s.account_id.as_deref(), Some("user-b"), "绑定新账号");
                assert!(s.enabled);
                assert_eq!(
                    s.consent_version.as_deref(),
                    Some(USAGE_UPLOAD_CONSENT_VERSION)
                );
                assert!(
                    s.backfill_suppressed,
                    "换账号必须置回填抑制闩(backfill_done={backfill_done})"
                );
                assert!(s.backfill_done);
                // 游标 = 下一完整桶边界；事件下界仍记授权当下，首个
                // coverage 还会按云端时间复核，避免本机时钟落后导致缩桶。
                let size = UploadBucketSize::Hour;
                let cursor = s.cursor.expect("换账号必须推进到下一桶");
                assert!(cursor >= size.ceil(before), "游标={cursor:?}");
                assert!(cursor <= size.ceil(after), "游标={cursor:?}");
                assert_eq!(cursor, size.floor(cursor), "游标必须落在桶边界");
                assert_eq!(s.device_id, "d_aaaa1111", "换账号不改变设备 id");
                let floor_at = s.events_not_before.expect("换账号重新同意必须记下事件下界");
                assert!(
                    floor_at >= before && floor_at <= after,
                    "事件下界={floor_at:?}"
                );

                // 边界桶保持空窗；下一桶后只含新身份事件，旧账号历史不回填。
                let cov = coverage_fixture(
                    UploadBucketSize::Hour,
                    90,
                    &(size.floor(after) + chrono::Duration::seconds(1)).to_rfc3339(),
                );
                let w = next_window(&s, &cov, Utc::now());
                assert_eq!(w.backfill, None, "换账号后不得回填");
                assert_eq!(w.from, cursor);
                assert!(w.from > w.to, "边界桶不得上传半截累计值");
            }
        }

        #[tokio::test]
        async fn commands_enable_uses_cloud_coverage_for_authorization_boundary() {
            let env = CmdEnv::new(Some("user-b")).await;
            env.write_state(&enabled_state("user-a"));
            let authorized_at = hour_safe_anchor() + chrono::Duration::minutes(1);
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &authorized_at.to_rfc3339(),
                )))
                .mount(&env.server)
                .await;

            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let state = env.state();
            assert_eq!(state.events_not_before, Some(authorized_at));
            assert_eq!(
                state.cursor,
                Some(ceil_to_bucket(authorized_at, UploadBucketSize::Hour))
            );
            assert!(!state.device_boundary_pending);
            assert_eq!(state.account_id.as_deref(), Some("user-b"));
        }

        #[tokio::test]
        async fn commands_enable_excludes_preconsent_future_timestamp_events() {
            let env = CmdEnv::new(Some("user-b")).await;
            env.write_state(&enabled_state("user-a"));
            let anchor = hour_safe_anchor();
            let authorized_at = anchor + chrono::Duration::minutes(1);
            let old_event = anchor + chrono::Duration::minutes(40);
            let new_event = anchor + chrono::Duration::minutes(45);
            let server_now = anchor + chrono::Duration::minutes(50);
            env.write_event(&old_event.to_rfc3339(), "builtin", "default");
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &authorized_at.to_rfc3339(),
                )))
                .up_to_n_times(1)
                .mount(&env.server)
                .await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now.to_rfc3339(),
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            env.write_event(&new_event.to_rfc3339(), "builtin", "default");
            env.engine.sync_now().await.unwrap();

            let reqs = env.requests().await;
            let uploads: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/user/usage/tokens/batch")
                .collect();
            assert!(!uploads.is_empty(), "授权后追加的事件仍应上传");
            for upload in uploads {
                for bucket in upload.body["buckets"].as_array().unwrap() {
                    assert_eq!(
                        bucket["total_tokens"], 15,
                        "授权前已落盘的未来时间戳事件不得混入新账号"
                    );
                }
            }
        }

        /// 撤销态下切账号 + 重新同意 ⇒ 仍走「撤销后重新同意 = 新设备 id」。
        #[tokio::test]
        async fn commands_enable_after_revoke_with_new_account_makes_new_device() {
            let env = CmdEnv::new(Some("user-b")).await;
            let mut state = enabled_state("user-a");
            disable_for_revoke(&mut state);
            let old_device = state.device_id.clone();
            env.write_state(&state);

            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let s = env.state();
            assert_ne!(s.device_id, old_device, "撤销后重新同意必须换新设备 id");
            assert!(s.enabled && !s.revoked, "矛盾态不得出现");
            assert_eq!(s.account_id.as_deref(), Some("user-b"));
            assert!(s.backfill_suppressed);
        }

        #[tokio::test]
        async fn commands_account_change_clears_last_sync_at_across_restart() {
            let env = CmdEnv::new(Some("user-a")).await;
            let synced_at = dt("2026-10-25T08:00:00Z");
            let mut state = enabled_state("user-a");
            state.last_sync_at = Some(synced_at);
            env.write_state(&state);
            env.engine.runtime.lock().unwrap().last_sync_at = Some(synced_at);
            env.session.set_account(Some("user-b"));

            assert!(env.engine.converge().await.unwrap());

            assert_eq!(env.state().last_sync_at, None);
            assert_eq!(env.engine.status().last_sync_at, None);
            assert_eq!(env.restart_engine().status().last_sync_at, None);
        }

        #[tokio::test]
        async fn commands_reconsent_after_revoke_clears_last_sync_at_across_restart() {
            let env = CmdEnv::new(Some("user-a")).await;
            let synced_at = dt("2026-10-25T08:00:00Z");
            let mut state = enabled_state("user-a");
            state.last_sync_at = Some(synced_at);
            disable_for_revoke(&mut state);
            env.write_state(&state);
            env.engine.runtime.lock().unwrap().last_sync_at = Some(synced_at);

            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();

            assert_eq!(env.state().last_sync_at, None);
            assert_eq!(env.engine.status().last_sync_at, None);
            assert_eq!(env.restart_engine().status().last_sync_at, None);
        }

        #[tokio::test]
        async fn commands_same_account_reenable_keeps_last_sync_at_across_restart() {
            let env = CmdEnv::new(Some("user-a")).await;
            let synced_at = dt("2026-10-25T08:00:00Z");
            let mut state = enabled_state("user-a");
            state.last_sync_at = Some(synced_at);
            disable_toggle(
                &mut state,
                dt("2026-10-25T08:20:00Z"),
                UploadBucketSize::Hour,
            );
            env.write_state(&state);
            env.engine.runtime.lock().unwrap().last_sync_at = Some(synced_at);

            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();

            let expected = synced_at.to_rfc3339();
            assert_eq!(
                env.engine.status().last_sync_at.as_deref(),
                Some(expected.as_str())
            );
            assert_eq!(
                env.restart_engine().status().last_sync_at.as_deref(),
                Some(expected.as_str())
            );
        }

        /// 全新安装首次同意:**不得**被抑制闩挡住回填(账号变化转换只
        /// 在「已绑定别的账号」时才发生)。
        #[tokio::test]
        async fn commands_first_consent_on_fresh_install_still_allows_backfill() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let s = env.state();
            assert!(!s.backfill_suppressed, "全新安装首次同意不得置回填抑制闩");
            assert!(!s.backfill_done, "首次同意还没回填");
            let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:20:00Z");
            let w = next_window(&s, &cov, Utc::now());
            assert_eq!(w.backfill, Some(30), "全新安装首次同意仍要回填");
        }

        /// v3.2.2 已观察到的账号切换(无原因 + `consent_version = null`)
        /// 重新授权 ⇒ 保持身份隔离,不回填旧账号最近 30 天历史。
        #[tokio::test]
        async fn commands_legacy_reasonless_account_change_keeps_isolation() {
            let env = CmdEnv::new(Some("user-b")).await;
            // v3.2.2 的 disable_for_account_change 会清空 consent_version;
            // disable_toggle 则保留 v1,因此两种旧版状态并非无法区分。
            std::fs::write(
                &env.state_file,
                json!({
                    "version": 1,
                    "device_id": "d_aaaa1111",
                    "enabled": false,
                    "account_id": "user-b",
                    "consent_version": null,
                    "cursor": "2026-10-25T09:00:00Z",
                    "backfill_done": true,
                    "bucket_size": "hour",
                    "revoked": false,
                    "provider_keys": {},
                    "backfill_suppressed": true
                })
                .to_string(),
            )
            .unwrap();

            let before = Utc::now();
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let after = Utc::now();

            let s = env.state();
            assert!(s.backfill_suppressed, "账号切换后必须保持回填抑制");
            assert_eq!(
                s.backfill_suppression_reason,
                Some(BackfillSuppressionReason::LegacyUnverified)
            );
            assert!(s.backfill_done, "账号切换后不得重新开放 /backfill");
            let floor = s.events_not_before.expect("账号切换授权必须记事件下界");
            assert!(floor >= before && floor <= after);
            let cursor = s.cursor.expect("重新同意必须推进到下一完整桶");
            assert!(cursor >= UploadBucketSize::Hour.ceil(before));
            assert!(cursor <= UploadBucketSize::Hour.ceil(after));
            assert_eq!(cursor, UploadBucketSize::Hour.ceil(floor));
            let cov = coverage_fixture(UploadBucketSize::Hour, 90, &Utc::now().to_rfc3339());
            let w = next_window(&s, &cov, Utc::now());
            assert_eq!(w.backfill, None, "账号切换后不得回填旧账号历史");
            assert!(w.from >= floor, "窗口不得覆盖授权前历史: from={}", w.from);
        }

        /// v1 撤销后重新同意与同账号重开在 `enabled = true` 时形状相同,
        /// 无法区分 ⇒ 隐私优先按撤销隔离,不得开放 30 天回填。
        #[tokio::test]
        async fn commands_legacy_v1_enabled_reasonless_reconsent_keeps_revoked_isolation() {
            let env = CmdEnv::new(Some("user-a")).await;
            std::fs::write(
                &env.state_file,
                json!({
                    "version": 1,
                    "device_id": "d_aaaa1111",
                    "enabled": true,
                    "account_id": "user-a",
                    "consent_version": "kaya-usage-upload-v1",
                    "cursor": "2026-10-25T09:00:00Z",
                    "backfill_done": true,
                    "bucket_size": "hour",
                    "revoked": false,
                    "provider_keys": {},
                    "backfill_suppressed": true
                })
                .to_string(),
            )
            .unwrap();

            let before = Utc::now();
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let after = Utc::now();

            let s = env.state();
            assert!(s.backfill_suppressed, "legacy 模糊形状必须保持回填抑制");
            assert_eq!(
                s.backfill_suppression_reason,
                Some(BackfillSuppressionReason::LegacyUnverified)
            );
            assert!(s.backfill_done, "legacy 模糊形状不得重新开放 /backfill");
            let floor = s.events_not_before.expect("隔离授权必须记事件下界");
            assert!(floor >= before && floor <= after);
            let cursor = s.cursor.expect("隔离授权必须推进到下一完整桶");
            assert_eq!(cursor, UploadBucketSize::Hour.ceil(floor));
            let cov = coverage_fixture(UploadBucketSize::Hour, 90, &Utc::now().to_rfc3339());
            let w = next_window(&s, &cov, Utc::now());
            assert_eq!(w.backfill, None, "legacy 模糊形状不得回填 30 天");
            assert!(w.from >= floor, "窗口不得覆盖授权前历史: from={}", w.from);
        }

        /// 旧版**无原因**的撤销态(`revoked = true` + 抑制闩置位但**没有
        /// 原因**)重新授权 ⇒ 走「撤销后重新同意 = 新设备 id + 身份隔离」。
        ///
        /// 随后的「关开关 → 重开」**不得**把隔离降级成同账号重开 ⇒ 不得
        /// 回填 30 天历史(撤销前的历史永不外传)。回归点:旧版状态没有
        /// 原因时,若重新同意不显式写回 `revoked`,关开关会把原因覆写成
        /// `toggle_off`,重开时就被误判成同账号重开 ⇒ 30 天回填复活撤销
        /// 隔离前的历史。
        #[tokio::test]
        async fn commands_legacy_reasonless_revoke_keeps_isolation_after_toggle_cycle() {
            let env = CmdEnv::new(Some("user-a")).await;
            // v1 的真实形状:撤销过、抑制闩置位,但**没有原因**。
            std::fs::write(
                &env.state_file,
                json!({
                    "version": 1,
                    "device_id": "d_aaaa1111",
                    "enabled": false,
                    "account_id": "user-a",
                    "consent_version": null,
                    "cursor": "2026-10-25T09:00:00Z",
                    "backfill_done": true,
                    "bucket_size": "hour",
                    "revoked": true,
                    "provider_keys": {},
                    "backfill_suppressed": true
                })
                .to_string(),
            )
            .unwrap();

            // ① 重新同意 ⇒ 撤销后重新同意(新设备 id + 事件下界)。
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let consented = env.state();
            assert!(consented.enabled && !consented.revoked, "矛盾态不得出现");
            assert_ne!(
                consented.device_id, "d_aaaa1111",
                "撤销后重新同意必须换新设备 id"
            );
            assert_eq!(
                consented.backfill_suppression_reason,
                Some(BackfillSuppressionReason::Revoked),
                "必须显式写回 revoked 原因(旧版无原因状态要补齐)"
            );
            let floor_at = consented
                .events_not_before
                .expect("撤销后重新同意必须记下事件下界");

            // ② 关开关 ⇒ 隔离原因**不得**被覆写成 `toggle_off`。
            env.engine.set_enabled(false, None).await.unwrap();
            let closed = env.state();
            assert_eq!(
                closed.backfill_suppression_reason,
                Some(BackfillSuppressionReason::Revoked),
                "关开关不得把撤销原因覆写成 toggle_off"
            );
            assert_eq!(
                closed.events_not_before,
                Some(floor_at),
                "关开关不得清除事件下界"
            );

            // ③ 再重开 ⇒ 仍是撤销隔离(不得被当成同账号重开)。
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let reopened = env.state();
            assert_eq!(
                reopened.backfill_suppression_reason,
                Some(BackfillSuppressionReason::Revoked),
                "重开后仍是撤销隔离(不得被当成同账号重开)"
            );
            assert!(reopened.backfill_suppressed, "撤销隔离必须保持");
            assert!(
                reopened.backfill_done,
                "撤销隔离下不得重置回填标记(否则会走 /backfill)"
            );
            assert_eq!(
                reopened.events_not_before,
                Some(floor_at),
                "事件下界只保持或提前,不得被清除或抬高"
            );

            // ④ 同步一轮 ⇒ **不发 /backfill**(撤销前的历史永不外传)。
            let old = floor_at - chrono::Duration::hours(2);
            let fresh = floor_at + chrono::Duration::hours(2);
            let server_now = floor_at + chrono::Duration::hours(3);
            env.write_event(&old.to_rfc3339(), "builtin", "default");
            env.write_event(&fresh.to_rfc3339(), "builtin", "default");

            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now.to_rfc3339(),
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            env.engine.sync_now().await.unwrap();

            let reqs = env.requests().await;
            assert!(
                reqs.iter().any(|r| r.path.contains("/coverage")),
                "本轮确实跑过同步(否则下面的断言是空的)"
            );
            assert!(
                !reqs
                    .iter()
                    .any(|r| r.method == "POST" && r.path == "/user/usage/tokens/backfill"),
                "撤销隔离期间不得回填(否则撤销前的历史会被拖上云)"
            );
            let old_bucket = UploadBucketSize::Hour
                .floor(old)
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string();
            assert!(
                !reqs
                    .iter()
                    .any(|r| r.body.to_string().contains(&old_bucket)),
                "撤销前的桶不得出现在任何上传请求里"
            );
        }

        #[tokio::test]
        async fn commands_account_change_does_not_rebase_for_history_backfill() {
            let env = CmdEnv::new(Some("user-b")).await;
            let mut state = enabled_state("user-a");
            disable_for_account_change(&mut state, "user-b", Utc::now(), UploadBucketSize::Hour);
            env.write_state(&state);

            let before = Utc::now();
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let after = Utc::now();

            let s = env.state();
            assert!(s.backfill_suppressed);
            assert_eq!(
                s.backfill_suppression_reason,
                Some(BackfillSuppressionReason::AccountChange)
            );
            assert!(s.backfill_done);
            let cursor = s.cursor.expect("换账号重新同意必须推进到下一完整桶");
            assert!(cursor >= UploadBucketSize::Hour.ceil(before));
            assert!(cursor <= UploadBucketSize::Hour.ceil(after));
            assert_eq!(
                cursor,
                UploadBucketSize::Hour.floor(cursor),
                "游标落在桶边界"
            );
            let floor_at = s.events_not_before.expect("换账号重新同意必须记下事件下界");
            assert!(
                floor_at >= before && floor_at <= after,
                "事件下界={floor_at:?}"
            );
        }

        /// schema2可信fixture保留旧consent但没有隔离原因时可回填；
        /// 真v1文件另由minor_v1矩阵验证转换为LegacyUnverified，不走此分支。
        #[tokio::test]
        async fn commands_trusted_schema2_disabled_old_consent_regains_backfill_eligibility() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            state.enabled = false;
            state.consent_version = Some("kaya-usage-upload-v1".into());
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = None;
            state.backfill_done = true;
            state.cursor = Some(dt("2026-10-25T09:00:00Z"));
            env.write_state(&state);

            let before = Utc::now();
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let after = Utc::now();

            let s = env.state();
            assert!(!s.backfill_suppressed, "同账号重新授权解除回填抑制");
            assert!(!s.backfill_done, "重置回填标记 ⇒ 下一轮走 /backfill");
            assert_eq!(s.events_not_before, None, "同账号不需要事件下界");
            let cursor = s.cursor.expect("延迟重开必须重定基游标");
            assert!(cursor >= UploadBucketSize::Hour.floor(before));
            assert!(cursor <= UploadBucketSize::Hour.floor(after));
            assert_eq!(
                cursor,
                UploadBucketSize::Hour.floor(cursor),
                "游标落在桶边界"
            );
            let cov = coverage_fixture(UploadBucketSize::Hour, 90, "2026-10-25T08:20:00Z");
            let w = next_window(&s, &cov, Utc::now());
            assert_eq!(w.backfill, Some(30), "同账号延迟重开立即回填 30 天");
        }

        /// 延迟重开(同账号)⇒ 重新获得回填资格:关闭期间的历史**也**在
        /// 30 天回填里上传(不再只传重开后的新桶)。
        #[tokio::test]
        async fn commands_delayed_reenable_backfills_disabled_period_history() {
            let env = CmdEnv::new(Some("user-a")).await;
            let now = Utc::now();
            let during_disabled = now - chrono::Duration::hours(1);
            let after_enable = now + chrono::Duration::hours(1);
            let server_now = now + chrono::Duration::hours(2);
            let mut state = enabled_state("user-a");
            disable_toggle(
                &mut state,
                now - chrono::Duration::hours(2),
                UploadBucketSize::Hour,
            );
            env.write_state(&state);
            env.write_event(&during_disabled.to_rfc3339(), "builtin", "default");
            env.write_event(&after_enable.to_rfc3339(), "builtin", "default");
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now.to_rfc3339(),
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(2, json!([])),
            )
            .await;

            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            env.engine.sync_now().await.unwrap();

            let reqs = env.requests().await;
            let backfills: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/user/usage/tokens/backfill")
                .collect();
            assert_eq!(backfills.len(), 1, "延迟重开走 30 天回填");
            let buckets = backfills[0].body["buckets"].as_array().unwrap();
            assert_eq!(buckets.len(), 2, "关闭期间的桶与重开后的桶都在回填里");
            // 回填按新到旧发送:重开后的桶在前。
            assert_eq!(
                buckets[0]["bucket_start"],
                UploadBucketSize::Hour
                    .floor(after_enable)
                    .format("%Y-%m-%dT%H:%M:%SZ")
                    .to_string()
            );
            assert_eq!(
                buckets[1]["bucket_start"],
                UploadBucketSize::Hour
                    .floor(during_disabled)
                    .format("%Y-%m-%dT%H:%M:%SZ")
                    .to_string(),
                "关闭期间的历史也上传(同账号重开)"
            );
        }

        // ── 身份隔离边界与稳定设备 id ─────────────────────────────────
        //
        // - **同账号**重新授权 ⇒ 重新获得回填资格(30 天历史照常上传);
        // - **账号 / legacy 边界**⇒ 新-only 授权等待下一完整桶，设备 id 不变;
        // - **撤销后重新授权**⇒ 换新设备 id，当前桶新事件仍可立即上传。
        //
        // ⚠ 所有用例都用 **hour-safe 锚点**([`hour_safe_anchor`]):当前
        // 整点 +30min ⇒「锚 + N 分钟」落在哪个小时桶是确定的,不随跑
        // 测试时距整点几分钟而翻桶(2026-10-28 reviewer 实测 17:57 跑
        // 挂、18:00 跑过的整点边界 flake)。

        /// 真schema v1文件转换后普通开启仅新用量；只有另一次明确history
        /// 确认才发送本机保留历史，不能用旧consent形状冒认可信同账号。
        #[tokio::test]
        async fn commands_legacy_unverified_history_requires_separate_confirmation() {
            let env = CmdEnv::new(Some("user-a")).await;
            // 旧字段形状不能证明历史归属；写真实version1验证保守转换。
            std::fs::write(
                &env.state_file,
                json!({
                    "version": 1,
                    "device_id": "d_aaaa1111",
                    "enabled": false,
                    "account_id": "user-a",
                    "consent_version": "kaya-usage-upload-v1",
                    "cursor": "2026-10-25T09:00:00Z",
                    "backfill_done": true,
                    "bucket_size": "hour",
                    "revoked": false,
                    "provider_keys": {},
                    "backfill_suppressed": true
                })
                .to_string(),
            )
            .unwrap();

            let anchor = hour_safe_anchor();
            // 上一小时桶 + 当前小时桶各一条(桶归属确定)。
            let older = anchor - chrono::Duration::minutes(40);
            let current = anchor + chrono::Duration::minutes(5);
            let server_now = anchor + chrono::Duration::minutes(10);
            env.write_event(&older.to_rfc3339(), "builtin", "default");
            env.write_event(&current.to_rfc3339(), "builtin", "default");

            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now.to_rfc3339(),
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(2, json!([])),
            )
            .await;

            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let migrated = env.state();
            assert!(migrated.backfill_suppressed);
            assert_eq!(migrated.device_id, "d_aaaa1111", "legacy 回填沿用原设备 id");
            let scope = env.engine.status().history_scope.unwrap();
            env.engine.backfill_history(&scope).await.unwrap();
            let status = env.engine.sync_now().await.unwrap();

            assert_ne!(
                status.last_result.as_deref(),
                Some("waiting_next_bucket"),
                "重新授权后不得再等下一整点(不得再是 cursor_ahead 等待)"
            );
            assert_eq!(
                status.last_result.as_deref(),
                Some("synced"),
                "重新授权后必须真的把数据传出去"
            );

            let reqs = env.requests().await;
            let backfills: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/user/usage/tokens/backfill")
                .collect();
            assert_eq!(backfills.len(), 1, "重新授权后必须立即走 30 天回填");
            assert_eq!(backfills[0].body["backfill"], true);
            assert_eq!(backfills[0].body["device_id"], "d_aaaa1111");
            assert_eq!(backfills[0].body["max_days"], 30);
            assert!(
                !reqs
                    .iter()
                    .any(|r| r.method == "POST" && r.path == "/user/usage/tokens/batch"),
                "回填轮不得再叠一轮普通 batch"
            );
            let buckets = backfills[0].body["buckets"].as_array().unwrap();
            assert_eq!(buckets.len(), 2, "历史桶与当前桶都要上传");
            // 回填按**新到旧**发送:当前桶在前。
            assert_eq!(
                buckets[0]["bucket_start"],
                UploadBucketSize::Hour
                    .floor(current)
                    .format("%Y-%m-%dT%H:%M:%SZ")
                    .to_string(),
                "桶起点仍按小时对齐(当前桶优先)"
            );
            assert_eq!(
                buckets[1]["bucket_start"],
                UploadBucketSize::Hour
                    .floor(older)
                    .format("%Y-%m-%dT%H:%M:%SZ")
                    .to_string(),
                "历史桶也在回填里"
            );
            assert_eq!(buckets[0]["total_tokens"], 15);
            assert_eq!(buckets[1]["total_tokens"], 15, "历史事件的计数也要上传");
        }

        /// 关开关后**同账号**重开 ⇒ 重新获得回填资格:关闭期间的历史
        /// 也在 30 天回填里上传(不再只传重开后的新数据)。
        #[tokio::test]
        async fn commands_toggle_off_reopen_backfills_closed_period_history() {
            let env = CmdEnv::new(Some("user-a")).await;
            let anchor = hour_safe_anchor();
            let during = anchor - chrono::Duration::minutes(40);
            let after = anchor + chrono::Duration::minutes(5);
            let server_now = anchor + chrono::Duration::minutes(10);

            let mut state = enabled_state("user-a");
            disable_toggle(
                &mut state,
                anchor - chrono::Duration::minutes(45),
                UploadBucketSize::Hour,
            );
            env.write_state(&state);
            env.write_event(&during.to_rfc3339(), "builtin", "default");
            env.write_event(&after.to_rfc3339(), "builtin", "default");

            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now.to_rfc3339(),
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(2, json!([])),
            )
            .await;

            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            env.engine.sync_now().await.unwrap();

            let reqs = env.requests().await;
            let backfills: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/user/usage/tokens/backfill")
                .collect();
            assert_eq!(backfills.len(), 1, "同账号重开必须立即走 30 天回填");
            assert_eq!(backfills[0].body["max_days"], 30);
            let buckets = backfills[0].body["buckets"].as_array().unwrap();
            assert_eq!(buckets.len(), 2, "关闭期间的桶与当前桶都要上传");
            assert_eq!(
                buckets[1]["bucket_start"],
                UploadBucketSize::Hour
                    .floor(during)
                    .format("%Y-%m-%dT%H:%M:%SZ")
                    .to_string(),
                "关闭期间的历史也在回填里(同账号重开)"
            );
            assert_eq!(buckets[1]["total_tokens"], 15, "关闭期间的计数也要上传");
        }

        /// 换账号后旧账号区间不得上传；边界所在当前桶的新-only 数据也暂缓。
        #[tokio::test]
        async fn commands_account_change_old_period_and_partial_boundary_never_uploaded() {
            let env = CmdEnv::new(Some("user-b")).await;
            let anchor = hour_safe_anchor();
            let t_switch = anchor + chrono::Duration::minutes(1);
            let t_consent = anchor + chrono::Duration::minutes(2);
            let old_account = anchor - chrono::Duration::minutes(40);
            let after = anchor + chrono::Duration::minutes(5);
            let server_now = anchor + chrono::Duration::minutes(10);

            // 换账号(身份隔离)→ 重新授权:事件下界 = 授权当下。
            let mut state = enabled_state("user-a");
            disable_for_account_change(&mut state, "user-b", t_switch, UploadBucketSize::Hour);
            enable_after_consent(&mut state, "user-b", t_consent, UploadBucketSize::Hour);
            env.write_state(&state);
            env.write_event(&old_account.to_rfc3339(), "builtin", "default");
            env.write_event(&after.to_rfc3339(), "builtin", "default");

            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now.to_rfc3339(),
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            env.engine.sync_now().await.unwrap();

            let reqs = env.requests().await;
            let uploads: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/user/usage/tokens/batch")
                .collect();
            assert!(uploads.is_empty(), "边界桶不得以半截累计值上传");
            assert!(
                !reqs
                    .iter()
                    .any(|r| r.method == "POST" && r.path == "/user/usage/tokens/backfill"),
                "换账号后不得回填旧账号的历史(身份隔离)"
            );
            assert!(
                !reqs.iter().any(|r| r.path == "/user/devices"),
                "空窗轮不得注册设备"
            );
        }

        /// 跨下一整点后,**身份隔离**区间的事件**不得回流**(桶值仍是
        /// 授权后的累计值,不含旧账号那一条);新数据继续累计覆盖。
        #[tokio::test]
        async fn commands_reconsent_next_bucket_does_not_reflow_isolated_history() {
            let env = CmdEnv::new(Some("user-b")).await;
            let anchor = hour_safe_anchor();
            let t_switch = anchor + chrono::Duration::minutes(1);
            let t_consent = anchor + chrono::Duration::minutes(2);
            let old_account = anchor - chrono::Duration::minutes(40);
            let after = anchor + chrono::Duration::minutes(5);
            let next_bucket = anchor + chrono::Duration::minutes(65);
            // 下一个小时的 :40,桶归属确定)。
            let server_now_1 = anchor + chrono::Duration::minutes(10);
            let server_now_2 = anchor + chrono::Duration::minutes(70);

            let mut state = enabled_state("user-a");
            disable_for_account_change(&mut state, "user-b", t_switch, UploadBucketSize::Hour);
            env.write_event(&old_account.to_rfc3339(), "builtin", "default");
            let existing = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            enable_after_consent_with_coverage(
                &mut state,
                "user-b",
                t_consent,
                UploadBucketSize::Hour,
                Some(coverage_fixture(
                    UploadBucketSize::Hour,
                    90,
                    &t_consent.to_rfc3339(),
                )),
                &existing,
            );
            env.write_state(&state);
            env.write_event(&after.to_rfc3339(), "builtin", "default");
            env.write_event(&next_bucket.to_rfc3339(), "builtin", "default");

            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now_1.to_rfc3339(),
                )))
                .up_to_n_times(1)
                .mount(&env.server)
                .await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now_2.to_rfc3339(),
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            env.engine.sync_now().await.unwrap();
            env.engine.sync_now().await.unwrap();

            let reqs = env.requests().await;
            let uploads: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/user/usage/tokens/batch")
                .collect();
            assert_eq!(uploads.len(), 1, "第一轮等待边界，第二轮上传下一完整桶");
            assert_eq!(
                uploads[0].body["buckets"][0]["bucket_start"],
                UploadBucketSize::Hour
                    .floor(next_bucket)
                    .format("%Y-%m-%dT%H:%M:%SZ")
                    .to_string()
            );
            assert!(
                !reqs
                    .iter()
                    .any(|r| r.method == "POST" && r.path == "/user/usage/tokens/backfill"),
                "换账号后不得回填旧账号的历史"
            );
            for upload in &uploads {
                let buckets = upload.body["buckets"].as_array().unwrap();
                assert_eq!(buckets.len(), 1, "跨桶后也不得混入隔离区间的事件");
                assert_eq!(
                    buckets[0]["total_tokens"], 15,
                    "桶值仍是授权后的累计值(旧账号的事件不回流)"
                );
            }
        }

        /// 回填轮之后的普通轮:同一个桶的**累计值只增不减**(服务端按覆盖
        /// 语义写入 ⇒ 值回退就等于丢数据)。
        #[tokio::test]
        async fn commands_cumulative_bucket_never_regresses_after_backfill() {
            let env = CmdEnv::new(Some("user-a")).await;
            let anchor = hour_safe_anchor();
            let older = anchor - chrono::Duration::minutes(40);
            let current = anchor + chrono::Duration::minutes(5);
            let extra = anchor + chrono::Duration::minutes(10);
            let server_now_1 = anchor + chrono::Duration::minutes(15);
            let server_now_2 = anchor + chrono::Duration::minutes(20);

            let mut state = enabled_state("user-a");
            // 同账号关闭后重开 ⇒ 重新获得回填资格。
            disable_toggle(
                &mut state,
                anchor - chrono::Duration::minutes(45),
                UploadBucketSize::Hour,
            );
            env.write_state(&state);
            env.write_event(&older.to_rfc3339(), "builtin", "default");
            env.write_event(&current.to_rfc3339(), "builtin", "default");

            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now_1.to_rfc3339(),
                )))
                .up_to_n_times(1)
                .mount(&env.server)
                .await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now_2.to_rfc3339(),
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/backfill",
                ingest_body(2, json!([])),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            env.engine.sync_now().await.unwrap();

            // 回填轮之后:当前桶再来一条事件 ⇒ 累计值必须变大。
            env.write_event(&extra.to_rfc3339(), "builtin", "default");
            env.engine.sync_now().await.unwrap();

            let reqs = env.requests().await;
            let backfills: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/user/usage/tokens/backfill")
                .collect();
            let batches: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/user/usage/tokens/batch")
                .collect();
            assert_eq!(backfills.len(), 1, "重新授权后第一轮是回填");
            assert_eq!(batches.len(), 1, "回填之后的普通轮走 batch");

            let backfill_buckets = backfills[0].body["buckets"].as_array().unwrap();
            let batch_buckets = batches[0].body["buckets"].as_array().unwrap();
            let current_start = UploadBucketSize::Hour
                .floor(current)
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string();

            let backfill_current = backfill_buckets
                .iter()
                .find(|b| b["bucket_start"] == current_start)
                .expect("回填里必须有当前桶");
            let batch_current = batch_buckets
                .iter()
                .find(|b| b["bucket_start"] == current_start)
                .expect("普通轮必须重发当前桶(累计语义)");
            assert_eq!(backfill_current["total_tokens"], 15, "回填轮当前桶的累计值");
            assert_eq!(
                batch_current["total_tokens"], 30,
                "同一桶的累计值只增不减(服务端按覆盖语义写入)"
            );
        }

        /// 关闭快照与状态落盘共用跨进程锁，不能把另一进程已上传的事件纳入关闭排除区间。
        #[tokio::test]
        async fn commands_disable_snapshot_is_inside_cross_process_lock() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            state.backfill_suppressed = true;
            state.backfill_suppression_reason = Some(BackfillSuppressionReason::AccountChange);
            state.events_not_before = Some(dt("2026-10-25T08:20:00Z"));
            state.event_exclusions_captured = true;
            state.cursor = Some(dt("2026-10-25T09:00:00Z"));
            state.bucket_size = Some(UploadBucketSize::Hour);
            env.write_state(&state);
            env.write_event("2026-10-25T09:05:00Z", "builtin", "default");

            let mut lock = UploadFileLock::open(&env.engine.deps.lock_path).unwrap();
            let guard = lock.try_write().unwrap();
            let attempts = env.engine.deps.mutate_attempts.clone();
            let baseline = attempts.load(std::sync::atomic::Ordering::SeqCst);
            let deps = env.engine.deps.clone();
            let disabling =
                tokio::spawn(
                    async move { persist_disabled(&deps, dt("2026-10-25T09:10:00Z")).await },
                );
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while attempts.load(std::sync::atomic::Ordering::SeqCst) == baseline {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();

            // 另一进程在旧快照之后落盘并上传的事件，不能成为关闭区间起点之前
            // 的遗漏；新实现只有在取得同一把状态锁后才拍快照。
            env.write_event("2026-10-25T09:06:00Z", "builtin", "default");
            let after_uploaded = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            drop(guard);
            disabling.await.unwrap().unwrap();

            let mut disabled = env.state();
            let starts = disabled.disabled_event_offsets.as_ref().unwrap();
            assert_eq!(
                starts["events-2026-10-25.jsonl"].offset,
                after_uploaded["events-2026-10-25.jsonl"].offset
            );
            env.write_event("2026-10-25T10:15:00Z", "builtin", "default");
            let reopened_at = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            enable_after_consent_with_coverage(
                &mut disabled,
                "user-a",
                dt("2026-10-25T11:05:00Z"),
                UploadBucketSize::Hour,
                Some(coverage_fixture(
                    UploadBucketSize::Hour,
                    90,
                    "2026-10-25T11:05:00Z",
                )),
                &reopened_at,
            );
            let ranges = &disabled.event_exclusions["events-2026-10-25.jsonl"];
            assert_eq!(ranges.len(), 1);
            assert_eq!(
                ranges[0].start, after_uploaded["events-2026-10-25.jsonl"].offset,
                "已上传事件必须留在后续累计桶中"
            );
            assert_eq!(
                ranges[0].end, reopened_at["events-2026-10-25.jsonl"].offset,
                "只有实际关闭期间的事件被排除"
            );
        }

        /// **同一身份**后续重授权**不得抬高事件下界** —— 抬高会把已上传
        /// 桶的累计值变小(同桶重发覆盖掉已上传的那一段用量)。
        #[tokio::test]
        async fn commands_same_identity_reconsent_does_not_shrink_uploaded_bucket() {
            let env = CmdEnv::new(Some("user-b")).await;
            let anchor = hour_safe_anchor();
            let t0 = anchor + chrono::Duration::minutes(1); // 第一次授权当下
            let t2 = anchor + chrono::Duration::minutes(76); // 下一桶内的同身份重开
            let ev = anchor + chrono::Duration::minutes(2); // 边界桶事件应跳过
            let ev_next = anchor + chrono::Duration::minutes(65);
            let server_now_1 = anchor + chrono::Duration::minutes(10);
            let server_now_2 = anchor + chrono::Duration::minutes(70);
            let server_now_3 = anchor + chrono::Duration::minutes(80);

            // 换账号隔离态 + 第一次授权(事件下界 = t0)。
            let mut state = enabled_state("user-a");
            disable_for_account_change(&mut state, "user-b", anchor, UploadBucketSize::Hour);
            enable_after_consent_with_coverage(
                &mut state,
                "user-b",
                t0,
                UploadBucketSize::Hour,
                Some(coverage_fixture(
                    UploadBucketSize::Hour,
                    90,
                    &t0.to_rfc3339(),
                )),
                &BTreeMap::new(),
            );
            env.write_state(&state);
            env.write_event(&ev.to_rfc3339(), "builtin", "default");
            env.write_event(&ev_next.to_rfc3339(), "builtin", "default");

            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now_1.to_rfc3339(),
                )))
                .up_to_n_times(1)
                .mount(&env.server)
                .await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now_2.to_rfc3339(),
                )))
                .up_to_n_times(1)
                .mount(&env.server)
                .await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now_3.to_rfc3339(),
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            // 第一轮只确定边界；第二轮上传下一完整桶。
            env.engine.sync_now().await.unwrap();
            let reqs = env.requests().await;
            assert!(
                !reqs.iter().any(|r| r.path == "/user/usage/tokens/batch"),
                "边界桶不得上传"
            );
            env.engine.sync_now().await.unwrap();
            let reqs = env.requests().await;
            let uploads: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/user/usage/tokens/batch")
                .collect();
            assert_eq!(uploads.len(), 1, "第二轮上传下一完整桶");
            let buckets = uploads[0].body["buckets"].as_array().unwrap();
            assert_eq!(buckets.len(), 1);
            assert_eq!(buckets[0]["total_tokens"], 15, "下一完整桶首次上传累计值");

            // 同一身份重开(toggle off → on):事件下界**不得抬高**。
            let mut s2 = env.state();
            disable_toggle(
                &mut s2,
                t2 - chrono::Duration::minutes(1),
                UploadBucketSize::Hour,
            );
            enable_after_consent(&mut s2, "user-b", t2, UploadBucketSize::Hour);
            assert_eq!(
                s2.events_not_before,
                Some(t0),
                "同一身份后续重开不得抬高事件下界(否则已上传桶的累计值变小)"
            );
            assert_eq!(
                s2.cursor,
                Some(UploadBucketSize::Hour.floor(t2)),
                "边界已过后继续当前桶，不得跳过到下一桶"
            );
            env.write_state(&s2);

            // 第二轮:同一个桶必须**仍然**包含 [t0,t2) 已上传的用量。
            env.engine.sync_now().await.unwrap();
            let reqs = env.requests().await;
            let uploads: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/user/usage/tokens/batch")
                .collect();
            assert_eq!(uploads.len(), 2, "两轮各上传一次当前桶");
            let buckets = uploads[1].body["buckets"].as_array().unwrap();
            assert_eq!(buckets.len(), 1);
            assert_eq!(
                buckets[0]["total_tokens"], 15,
                "同一桶重发的累计值不得缩小(否则覆盖掉已上传的用量)"
            );
        }

        /// **撤销后**重新同意,再同一身份重开 ⇒ 事件下界同样不得抬高。
        #[tokio::test]
        async fn commands_revoke_reconsent_then_toggle_keeps_events_floor() {
            let env = CmdEnv::new(Some("user-a")).await;
            let anchor = hour_safe_anchor();
            let t0 = anchor + chrono::Duration::minutes(1); // 撤销后重新同意
            let t2 = anchor + chrono::Duration::minutes(3); // 同一身份重开
            let ev = anchor + chrono::Duration::minutes(2);
            let server_now = anchor + chrono::Duration::minutes(10);

            let mut state = enabled_state("user-a");
            disable_for_revoke(&mut state);
            let old_device = state.device_id.clone();
            enable_after_consent_with_coverage(
                &mut state,
                "user-a",
                t0,
                UploadBucketSize::Hour,
                Some(coverage_fixture(
                    UploadBucketSize::Hour,
                    90,
                    &t0.to_rfc3339(),
                )),
                &BTreeMap::new(),
            );
            assert_ne!(state.device_id, old_device, "撤销后重新同意换新设备 id");
            env.write_state(&state);
            env.write_event(&ev.to_rfc3339(), "builtin", "default");

            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now.to_rfc3339(),
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            env.engine.sync_now().await.unwrap();
            let reqs = env.requests().await;
            let uploads: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/user/usage/tokens/batch")
                .collect();
            assert_eq!(uploads.len(), 1, "撤销后重新同意立即上传当前桶");
            assert_eq!(
                uploads[0].body["buckets"].as_array().unwrap()[0]["total_tokens"],
                15
            );

            // 同一身份重开:下界不得抬高。
            let mut s2 = env.state();
            disable_toggle(
                &mut s2,
                t2 - chrono::Duration::minutes(1),
                UploadBucketSize::Hour,
            );
            enable_after_consent(&mut s2, "user-a", t2, UploadBucketSize::Hour);
            assert_eq!(
                s2.events_not_before,
                Some(t0),
                "撤销后的同一身份重开不得抬高事件下界"
            );
            env.write_state(&s2);

            env.engine.sync_now().await.unwrap();
            let reqs = env.requests().await;
            let uploads: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/user/usage/tokens/batch")
                .collect();
            assert_eq!(uploads.len(), 2);
            assert_eq!(
                uploads[1].body["buckets"].as_array().unwrap()[0]["total_tokens"],
                15,
                "同一桶重发的累计值不得缩小"
            );
        }

        /// A → B → A:设备 id 始终稳定；回到 A 后的新-only 授权不上传
        /// 身份边界所在的半截桶，B 的事件也不会进入 A 的上传。
        #[tokio::test]
        async fn commands_account_switch_back_and_forth_keeps_device_and_skips_boundary() {
            let env = CmdEnv::new(Some("user-a")).await;
            let anchor = hour_safe_anchor();
            let t_switch_b = anchor + chrono::Duration::minutes(1);
            let t_consent_b = anchor + chrono::Duration::minutes(2);
            let ev_b = anchor + chrono::Duration::minutes(3);
            let t_switch_a = anchor + chrono::Duration::minutes(4);
            let t_consent_a = anchor + chrono::Duration::minutes(5);
            let ev_a = anchor + chrono::Duration::minutes(6);
            let ev_a_next = anchor + chrono::Duration::minutes(65);
            let server_now = anchor + chrono::Duration::minutes(10);
            let server_now_next = anchor + chrono::Duration::minutes(70);

            let mut state = enabled_state("user-a");
            let device_a = state.device_id.clone();

            // A → B:保留设备 id，另起授权边界。
            disable_for_account_change(&mut state, "user-b", t_switch_b, UploadBucketSize::Hour);
            let device_b = state.device_id.clone();
            assert_eq!(device_a, device_b, "换账号不改变设备 id");
            assert_eq!(
                state.events_not_before, None,
                "换账号必须清空旧事件下界(否则 A→B→A 会沿用旧下界)"
            );
            enable_after_consent(&mut state, "user-b", t_consent_b, UploadBucketSize::Hour);
            assert_eq!(state.events_not_before, Some(t_consent_b));

            // B → A:仍使用同一设备 id，下界不沿用 B 的。
            disable_for_account_change(&mut state, "user-a", t_switch_a, UploadBucketSize::Hour);
            let device_a2 = state.device_id.clone();
            assert_eq!(device_a2, device_b);
            assert_eq!(device_a2, device_a);
            assert_eq!(
                state.events_not_before, None,
                "第二次切换也不沿用 B 的事件下界"
            );
            env.write_event(&ev_b.to_rfc3339(), "builtin", "default");
            env.write_event(&ev_a.to_rfc3339(), "builtin", "default");
            let existing = snapshot_event_offsets_blocking(&env.usage_dir).unwrap();
            enable_after_consent_with_coverage(
                &mut state,
                "user-a",
                t_consent_a,
                UploadBucketSize::Hour,
                Some(coverage_fixture(
                    UploadBucketSize::Hour,
                    90,
                    &t_consent_a.to_rfc3339(),
                )),
                &existing,
            );
            assert_eq!(state.events_not_before, Some(t_consent_a));
            env.write_state(&state);

            env.write_event(&ev_a_next.to_rfc3339(), "builtin", "default");

            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now.to_rfc3339(),
                )))
                .up_to_n_times(1)
                .mount(&env.server)
                .await;
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now_next.to_rfc3339(),
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            env.engine.sync_now().await.unwrap();

            let reqs = env.requests().await;
            assert!(
                !reqs.iter().any(|r| r.path == "/user/devices"),
                "边界桶尚未结束时不得注册或摄入"
            );
            let uploads: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/user/usage/tokens/batch")
                .collect();
            assert!(uploads.is_empty(), "边界桶中的 A/B 事件都不得上传");

            env.engine.sync_now().await.unwrap();
            let reqs = env.requests().await;
            let uploads: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/user/usage/tokens/batch")
                .collect();
            assert_eq!(uploads.len(), 1, "边界后必须上传回到 A 的新事件");
            assert_eq!(uploads[0].body["device_id"], device_a);
            let buckets = uploads[0].body["buckets"].as_array().unwrap();
            assert_eq!(buckets.len(), 1, "B 与边界桶事件不得混入");
            assert_eq!(
                buckets[0]["bucket_start"],
                UploadBucketSize::Hour
                    .floor(ev_a_next)
                    .format("%Y-%m-%dT%H:%M:%SZ")
                    .to_string()
            );
            assert_eq!(buckets[0]["total_tokens"], 15);
        }

        /// 撤销后重新同意 ⇒ **当前桶**立即上传(命令 / wire 级;此前只有
        /// 状态单测)。
        #[tokio::test]
        async fn commands_revoke_reconsent_uploads_current_bucket_immediately() {
            let env = CmdEnv::new(Some("user-a")).await;
            let anchor = hour_safe_anchor();
            let t_consent = anchor + chrono::Duration::minutes(1);
            let ev = anchor + chrono::Duration::minutes(2);
            let server_now = anchor + chrono::Duration::minutes(10);

            let mut state = enabled_state("user-a");
            disable_for_revoke(&mut state);
            let old_device = state.device_id.clone();
            enable_after_consent_with_coverage(
                &mut state,
                "user-a",
                t_consent,
                UploadBucketSize::Hour,
                Some(coverage_fixture(
                    UploadBucketSize::Hour,
                    90,
                    &t_consent.to_rfc3339(),
                )),
                &BTreeMap::new(),
            );
            let new_device = state.device_id.clone();
            assert_ne!(new_device, old_device, "撤销后重新同意换新设备 id");
            env.write_state(&state);
            env.write_event(&ev.to_rfc3339(), "builtin", "default");

            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    &server_now.to_rfc3339(),
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code":0,"data":{},"message":"ok"}),
            )
            .await;
            expect_json(
                &env.server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(1, json!([])),
            )
            .await;

            let status = env.engine.sync_now().await.unwrap();
            assert_eq!(
                status.last_result.as_deref(),
                Some("synced"),
                "撤销后重新同意必须立刻传当前桶"
            );

            let reqs = env.requests().await;
            assert!(
                !reqs
                    .iter()
                    .any(|r| r.method == "POST" && r.path == "/user/usage/tokens/backfill"),
                "撤销后重新同意不回填旧历史"
            );
            let uploads: Vec<_> = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/user/usage/tokens/batch")
                .collect();
            assert_eq!(uploads.len(), 1, "当前桶立即上传");
            let buckets = uploads[0].body["buckets"].as_array().unwrap();
            assert_eq!(buckets.len(), 1);
            assert_eq!(
                buckets[0]["bucket_start"],
                UploadBucketSize::Hour
                    .floor(ev)
                    .format("%Y-%m-%dT%H:%M:%SZ")
                    .to_string()
            );
            assert_eq!(buckets[0]["total_tokens"], 15);
        }

        // ── 撤销态落盘失败(review fix round 1 Important-2)────────────────

        /// 撤销态**没落盘**(写盘失败)⇒ 运行时必须记住撤销:
        /// 自动与手动都不许再发网络,状态视图显示 revoked / consent_required。
        #[tokio::test]
        async fn commands_device_revoked_persist_failure_blocks_all_uploads() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            // 预建锁文件(之后状态目录变只读,不能再新建文件)。
            let _ = UploadFileLock::open(&env.lock_file).unwrap();
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                    "code": 4003,
                    "error": "device_revoked",
                    "message": "revoked"
                })))
                .mount(&env.server)
                .await;
            // 写盘必失败(读仍可用)⇒ 撤销态落不下去。
            env.block_state_writes();

            let status = env.engine.sync_now().await.unwrap();

            assert!(status.revoked, "撤销必须立刻反映到状态视图");
            assert!(status.consent_required, "撤销后必须要求重新同意");
            assert!(!status.enabled);
            assert_eq!(
                status.last_error.as_deref(),
                Some("usage_upload_device_revoked")
            );
            // 撤销态确实没落盘(写失败)—— 但运行时闸挡住了后续一切。
            assert!(env.state().enabled, "撤销态没落盘(写盘失败)");
            let before = env.requests().await.len();
            env.engine.sync_now().await.unwrap();
            assert_eq!(
                env.requests().await.len(),
                before,
                "撤销(未落盘)后 manual 也不得再发网络"
            );
            assert!(
                !env.engine.should_run(Utc::now()),
                "撤销(未落盘)后必须停自动重试"
            );
            // 落盘失败要留固定码痕迹(零内容)。
            let log = env.log_text();
            assert!(
                log.contains("usage_upload_state_io") || log.contains("usage_upload_locked"),
                "撤销态落盘失败必须记固定错误码: {log}"
            );
            assert!(!log.contains("user-a"), "日志不得含账号");
        }

        // ── 登录态变化立即 kick(review fix round 1 Critical-1 续)───────

        /// 登录态事件(`auth:logged-in` / `auth:logged-out`)⇒ kick worker。
        #[tokio::test]
        async fn auth_events_kick_the_upload_worker() {
            use tauri::Emitter;
            let app = tauri::test::mock_app();
            let env = CmdEnv::new(Some("user-a")).await;
            spawn_auth_event_watch(&app.handle().clone(), env.engine.clone());

            for event in ["auth:logged-in", "auth:logged-out"] {
                // 清掉上一次可能残留的 permit。
                let _ = tokio::time::timeout(Duration::from_millis(50), env.engine.kick.notified())
                    .await;
                let _ = app.emit(event, ());
                let kicked =
                    tokio::time::timeout(Duration::from_secs(2), env.engine.kick.notified()).await;
                assert!(kicked.is_ok(), "{event} 必须 kick worker(立即收敛账号变化)");
            }
        }

        /// kick ⇒ worker 立刻收敛账号变化(不等 60s 扫描)。
        #[tokio::test]
        async fn worker_converges_account_change_on_kick() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            tokio::time::sleep(Duration::from_millis(120)).await;

            // 换账号 + kick(生产里由 `auth:logged-in` 事件触发)。
            env.session.set_account(Some("user-b"));
            env.engine.kick();

            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let s = env.state();
                if !s.enabled {
                    assert_eq!(s.account_id.as_deref(), Some("user-b"));
                    assert!(s.consent_version.is_none(), "换账号后要重新 consent");
                    assert!(s.backfill_suppressed);
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "kick 后必须立刻收敛账号变化(不得等 60s)"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        // ── 调度闸门 ──────────────────────────────────────────────────────

        #[tokio::test]
        async fn worker_does_not_upload_more_than_once_per_5min() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.mark_success();
            assert!(
                !env.engine.should_run(Utc::now()),
                "刚上传过 ⇒ 5min 内不得再跑"
            );
            assert!(
                env.engine
                    .should_run(Utc::now() + chrono::Duration::seconds(301)),
                "5min 后才允许再跑"
            );
        }

        #[tokio::test]
        async fn worker_never_uploads_without_consent_or_after_revoke() {
            let env = CmdEnv::new(Some("user-a")).await;
            assert!(
                !env.engine.should_run(Utc::now()),
                "未同意 ⇒ 不得上传(零网络)"
            );
            let mut state = enabled_state("user-a");
            disable_for_revoke(&mut state);
            env.write_state(&state);
            assert!(
                !env.engine.should_run(Utc::now()),
                "已撤销 ⇒ 不得上传(零网络)"
            );
            env.write_state(&enabled_state("user-a"));
            env.engine
                .handle_error(UploadError::Permanent("invalid_bucket"))
                .await;
            assert!(!env.engine.should_run(Utc::now()), "永久错误 ⇒ 停自动重试");
        }

        #[tokio::test]
        async fn commands_state_write_shares_the_sync_lock() {
            let env = CmdEnv::new(Some("user-a")).await;
            // 模拟另一个 kaya 进程(或同一进程的同步轮)持着跨进程锁。
            let mut lock = UploadFileLock::open(&env.lock_file).unwrap();
            let _guard = lock.try_write().unwrap();
            let err = env
                .engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap_err();
            assert_eq!(
                err.code(),
                "usage_upload_locked",
                "命令改状态必须与 sync 共用同一把跨进程锁(不得裸写)"
            );
        }

        // ── DTO 口径 ──────────────────────────────────────────────────────
        #[tokio::test]
        async fn commands_status_dto_never_leaks_account_or_buckets() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            let value = serde_json::to_value(env.engine.status()).unwrap();
            let obj = value.as_object().unwrap();
            for forbidden in [
                "account_id",
                "user_id",
                "jwt",
                "token",
                "bucket",
                "buckets",
                "events",
            ] {
                assert!(!obj.contains_key(forbidden), "状态 DTO 不得含 {forbidden}");
            }
            assert_eq!(obj.len(), 20, "状态 DTO 字段数固定");
        }

        // ── 用量事件驱动的近实时同步(2026-10-26)──────────────────────────
        //
        // 事件驱动路径:**用量事件成功落盘后**唤醒 worker → ~5s trailing
        // debounce 合并连续事件 → 上传一轮。
        //
        // 与兜底路径(60s 检查 / 5min 最小间隔)的差别只有一处:**不受
        // 5min 最小间隔限制**。退避 / 自动暂停 / 等登录代际 / consent
        // 闸门一条都不绕。

        /// 等到 coverage 请求数 ≥ n(有界等待;返回是否等到)。
        async fn wait_for_coverage_count(server: &MockServer, n: usize, timeout: Duration) -> bool {
            let deadline = tokio::time::Instant::now() + timeout;
            loop {
                let reqs = captured(server).await;
                if reqs.iter().filter(|r| r.path.contains("/coverage")).count() >= n {
                    return true;
                }
                if tokio::time::Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        /// 等到「没有在途同步」(有界等待;返回是否等到)。
        async fn wait_until_idle(env: &CmdEnv, timeout: Duration) -> bool {
            let deadline = tokio::time::Instant::now() + timeout;
            loop {
                if !env.engine.status().syncing {
                    return true;
                }
                if tokio::time::Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        /// 挂一个「一轮同步」的云端替身(coverage [+ 注册 + 摄入])。
        ///
        /// `coverage_delay` = 覆盖响应延迟(用来把一轮拉长,制造「在途」
        /// 窗口)。
        async fn mount_cloud(server: &MockServer, coverage_delay: Option<Duration>) {
            let mut coverage = ResponseTemplate::new(200).set_body_json(coverage_body(
                "hour",
                90,
                "2026-10-25T08:00:00Z",
            ));
            if let Some(delay) = coverage_delay {
                coverage = coverage.set_delay(delay);
            }
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(coverage)
                .mount(server)
                .await;
            expect_json(
                server,
                "POST",
                "/user/devices",
                json!({"code": 0, "data": {}, "message": "ok"}),
            )
            .await;
            expect_json(
                server,
                "POST",
                "/user/usage/tokens/batch",
                ingest_body(0, json!([])),
            )
            .await;
        }

        /// 事件路径**不受**「两次实际同步 ≥5min」限制(近实时要求)。
        ///
        /// 兜底路径(60s 周期)仍受该限制 —— 两条路径的差别只有这一条。
        #[tokio::test]
        async fn usage_event_path_is_not_blocked_by_the_5min_interval() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.mark_success(); // 刚上传过 ⇒ 5min 闸关闭
            assert!(
                !env.engine.should_run(Utc::now()),
                "兜底路径:5min 内不得再跑"
            );
            assert!(
                env.engine.should_run_event(Utc::now()),
                "事件路径:不得被 5min 最小间隔挡住(近实时)"
            );
        }

        /// 游标领先云端时间 ⇒ 本轮「跳过」⇒
        /// - **不得**刷新 `last_sync_at`(等待不是「同步成功」);
        /// - **不得**清掉既有的 `last_error`(跳过不是「错误已恢复」);
        /// - 但**必须**更新 `last_upload_at` —— 否则 60s 兜底检查会变成
        ///   每 60s 一次的 coverage 轮询(等云端时钟追上来的那段时间里)。
        /// - 待办用量事件代际**必须保留**(跳过 ≠ 已覆盖)。
        #[tokio::test]
        async fn engine_cursor_ahead_skip_keeps_last_sync_at_and_error_but_throttles() {
            // 第 1 轮 token 成功;第 2 轮网络失败(留下 last_error);
            // 之后的轮次重复最后一个脚本项(成功)。
            let env = CmdEnv::new_with_script(
                Some("user-a"),
                vec![
                    Ok("tok-a".to_string()),
                    Err(UploadError::Network),
                    Ok("tok-a".to_string()),
                ],
            )
            .await;
            mount_cloud(&env.server, None).await;

            // 第 1 轮:游标在云端时间之前 ⇒ 正常一轮(成功)。
            let mut behind = enabled_state("user-a");
            behind.cursor = Some(dt("2026-10-25T07:00:00Z"));
            env.write_state(&behind);
            env.engine.sync_now().await.unwrap();
            let after_success = env.engine.status();
            assert!(after_success.last_sync_at.is_some(), "第一轮必须成功");
            assert!(
                after_success.last_error.is_none(),
                "第一轮不得留错误: {:?}",
                after_success.last_error
            );

            // 第 2 轮:取 token 网络失败 ⇒ `last_error` 有值。
            env.engine.sync_now().await.unwrap();
            let after_failure = env.engine.status();
            assert_eq!(
                after_failure.last_error.as_deref(),
                Some("usage_upload_network"),
                "网络失败必须保留网络类别"
            );
            assert_eq!(
                after_failure.last_sync_at, after_success.last_sync_at,
                "失败不得刷新 last_sync_at"
            );

            // 第 3 轮:游标领先云端时间 ⇒ 跳过。
            let mut ahead = enabled_state("user-a");
            ahead.cursor = Some(dt("2026-10-25T09:00:00Z")); // 云端时间 = 08:00
            env.write_state(&ahead);
            env.engine.notify_usage_event(); // 一个待办事件(跳过时必须保留)
            let outcome = env.engine.run_round().await.unwrap();
            assert_eq!(outcome.skipped, Some("cursor_ahead"), "游标领先 ⇒ 本轮跳过");

            let after_skip = env.engine.status();
            assert_eq!(
                after_skip.last_sync_at, after_success.last_sync_at,
                "跳过不得刷新 last_sync_at(等待不是同步成功)"
            );
            assert_eq!(
                after_skip.last_error.as_deref(),
                Some("usage_upload_network"),
                "跳过不得清掉 last_error(跳过不是错误已恢复)"
            );
            {
                let rt = env.engine.runtime.lock().unwrap();
                let last_upload_at = rt.last_upload_at.expect("必须有 last_upload_at");
                assert!(
                    last_upload_at > Utc::now() - chrono::Duration::seconds(30),
                    "跳过必须更新 last_upload_at(否则兜底路径变成 60s 一次轮询): {last_upload_at}"
                );
            }

            // 手动同步路径同样不得把待办代际当成「已覆盖」。
            env.engine.sync_now().await.unwrap();
            assert_eq!(env.engine.usage_event_gen(), 1, "待办事件代际");
            assert_eq!(
                env.engine.usage_gen_covered(),
                0,
                "跳过时待办代际必须保留(不得当成已覆盖)"
            );
        }

        /// 连续事件不断续期时,trailing debounce 会被「续期到天荒地老」——
        /// 必须有**兜底上限**,否则上传被饿死(5 分钟兜底同步的保证丢
        /// 失)。这里把 debounce 设成 30s、上限设成 200ms:持续事件下必须
        /// 在上限内就传一轮(而不是等 30s)。
        #[tokio::test]
        async fn continuous_usage_events_are_bounded_by_the_fallback_wait() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.set_usage_debounce(Duration::from_secs(30));
            env.engine.set_usage_max_wait(Duration::from_millis(200));
            mount_cloud(&env.server, None).await;

            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            assert!(wait_for_coverage_count(&env.server, 1, Duration::from_secs(15)).await);
            assert!(wait_until_idle(&env, Duration::from_secs(15)).await);
            let baseline = count(&env.requests().await, "/coverage");

            // 持续事件(每 50ms 一个,共 1s):debounce 30s 永远等不到 ——
            // 兜底上限必须兜住。
            for _ in 0..20 {
                env.engine.notify_usage_event();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(
                count(&env.requests().await, "/coverage") > baseline,
                "持续事件下必须在兜底上限内上传一轮(不得被 debounce 饿死)"
            );
        }

        /// 持续事件下,兜底上限(cap)到期后**仍要有间隔** —— cap 不能一直
        /// 停在过去(否则持续事件会退化成「每事件一轮」的背靠背上传)。
        ///
        /// debounce 30s(远大于 cap 250ms)⇒ 只有 cap 能触发上传。
        ///
        /// 上界**由实测墙钟 + 配置 cap 推导**:cap 250ms ⇒ 观测窗口内
        /// 最多 `elapsed / 250 + 2` 轮上传(每轮至少隔一个 cap;+2 是
        /// 边界余量)。不写死常数,也不按事件数推比 —— runner 变慢只会
        /// 同时拉长观测窗口、减少轮次 ⇒ 上界随之放宽,不会假失败;旧行为
        /// (cap 停在过去 ⇒ 每事件一轮)会让轮数远超该上界 ⇒ 必然失败。
        #[tokio::test]
        async fn continuous_usage_events_keep_a_gap_after_the_cap_expires() {
            const EVENTS: usize = 60;
            const CAP_MS: u128 = 250;
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.set_usage_debounce(Duration::from_secs(30));
            env.engine
                .set_usage_max_wait(Duration::from_millis(CAP_MS as u64));
            mount_cloud(&env.server, None).await;

            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            assert!(wait_for_coverage_count(&env.server, 1, Duration::from_secs(15)).await);
            assert!(wait_until_idle(&env, Duration::from_secs(15)).await);
            let baseline = count(&env.requests().await, "/coverage");

            // 持续事件(每 20ms 一个)。
            let t0 = std::time::Instant::now();
            for _ in 0..EVENTS {
                env.engine.notify_usage_event();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let elapsed = t0.elapsed();
            let uploads = count(&env.requests().await, "/coverage") - baseline;
            // 上界 = 实测墙钟 / cap + 2(每轮至少隔一个 cap,+2 是边界余量)。
            let max_uploads = elapsed.as_millis() / CAP_MS + 2;
            assert!(
                uploads >= 2,
                "兜底上限必须至少触发一轮上传(实际 {uploads} 轮)"
            );
            assert!(
                uploads as u128 <= max_uploads,
                "兜底上限到期后仍要有间隔:实际 {uploads} 轮,上界 {max_uploads} 轮                  (观测窗口 {elapsed:?} / cap {CAP_MS}ms ⇒ 每事件一轮的背靠背上传)"
            );
        }

        /// 「已覆盖代际」必须**单调**:乱序 / 并发推进都不许把高水位拉低
        /// (拉低 ⇒ 同一批事件被重复处理,或已被游标越过的数据被重传)。
        #[tokio::test]
        async fn covered_generation_never_goes_backwards() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.engine.mark_usage_gen_covered(5);
            env.engine.mark_usage_gen_covered(3); // 较低值不得回退
            assert_eq!(
                env.engine.usage_gen_covered(),
                5,
                "已覆盖代际不得被较低值拉低"
            );
            env.engine.mark_usage_gen_covered(7); // 较高值照常推进
            assert_eq!(env.engine.usage_gen_covered(), 7);
        }

        /// 手动同步撞上跨进程锁(常态竞争)⇒ 状态里**看得见**这个错误码
        /// (用户需要知道「另一个 kaya 进程正在同步」),但**不进退避阶梯**
        /// —— 否则常态竞争会把 1~16m 的阶梯一格格推高,污染真实错误的
        /// 退避(用户点一次「立即同步」不该被锁占用拖住后续重试)。
        #[tokio::test]
        async fn manual_locked_reports_the_error_but_does_not_back_off() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            // 另一个 kaya 进程占着跨进程锁。
            let mut other = UploadFileLock::open(&env.lock_file).unwrap();
            let held = other.try_write().unwrap();

            let status = env.engine.sync_now().await.unwrap();
            assert_eq!(
                status.last_error.as_deref(),
                Some("usage_upload_locked"),
                "手动路径必须让用户看得见锁占用"
            );
            {
                let rt = env.engine.runtime.lock().unwrap();
                assert!(rt.backoff_until.is_none(), "锁占用不得进退避阶梯");
                assert_eq!(rt.backoff_step, 0, "锁占用不得推高退避阶梯档位");
            }
            drop(held);
            drop(other);
        }

        /// 自动路径撞上跨进程锁(常态竞争)⇒ 本轮跳过(不写错误、不进退避)
        /// 并 arm 一个**短重试** ⇒ 锁释放后**不需要新事件**也会自己补一
        /// 轮(不必等满 60s tick);重试仍走全部闸门(不绕过)。
        #[tokio::test]
        async fn locked_round_is_retried_without_waiting_for_a_new_event() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.set_usage_debounce(Duration::from_millis(50));
            mount_cloud(&env.server, None).await;

            // 另一个 kaya 进程占着跨进程锁。
            let mut other = UploadFileLock::open(&env.lock_file).unwrap();
            let held = other.try_write().unwrap();

            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            // 用量事件 ⇒ worker 跑一轮 ⇒ 撞上 Locked。
            env.engine.notify_usage_event();
            tokio::time::sleep(Duration::from_millis(300)).await;

            // 放锁 ⇒ 无需新事件,worker 必须自己补一轮。
            drop(held);
            drop(other);
            assert!(
                wait_for_coverage_count(&env.server, 1, Duration::from_secs(15)).await,
                "锁释放后必须自动补轮(不需要新事件)"
            );
        }

        /// `Locked`(另一个 kaya 进程占着跨进程锁)是**常态竞争**,不是故障:
        /// 自动路径遇它必须本轮跳过 —— 不写 `last_error`、不进 1~16m 的
        /// 退避阶梯(否则高频事件会把阶梯一格格推高,污染真实错误的
        /// 退避),待办代际保留,后续 tick / 通知自然重试。
        #[tokio::test]
        async fn locked_is_not_an_error_state_for_the_automatic_path() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.set_usage_debounce(Duration::from_millis(50));
            mount_cloud(&env.server, None).await;

            // 另一个 kaya 进程占着跨进程锁。
            let mut other = UploadFileLock::open(&env.lock_file).unwrap();
            let held = other.try_write().unwrap();

            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            // 用量事件 ⇒ worker 跑一轮 ⇒ 撞上 Locked。
            env.engine.notify_usage_event();
            tokio::time::sleep(Duration::from_millis(400)).await;

            let status = env.engine.status();
            assert!(
                status.last_error.is_none(),
                "Locked 是常态竞争,不得写 last_error: {:?}",
                status.last_error
            );
            assert_eq!(
                status.last_result.as_deref(),
                Some("skipped"),
                "自动路径的 Locked 不得显示成同步失败"
            );
            {
                let rt = env.engine.runtime.lock().unwrap();
                assert!(rt.backoff_until.is_none(), "Locked 不得进退避阶梯");
                assert_eq!(rt.backoff_step, 0, "Locked 不得推高退避阶梯档位");
            }
            assert_eq!(
                env.engine.usage_gen_covered(),
                0,
                "Locked 时待办代际必须保留(不得当成已上传)"
            );

            // 放锁 + 再来一个事件 ⇒ 自然重试成功。
            drop(held);
            drop(other);
            env.engine.notify_usage_event();
            assert!(
                wait_for_coverage_count(&env.server, 1, Duration::from_secs(15)).await,
                "锁释放后必须自然重试"
            );
        }

        /// 手动同步**真的传了** ⇒ 推进「已覆盖代际」⇒ 事件路径不会在
        /// debounce 之后又跑一轮冗余的。
        #[tokio::test]
        async fn manual_sync_covers_pending_usage_events() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.set_usage_debounce(Duration::from_millis(50));
            mount_cloud(&env.server, None).await;

            // 一个待办事件(worker 还没起 ⇒ 不会被自动传)。
            env.engine.notify_usage_event();
            // 手动同步一轮(真的传了)。
            env.engine.sync_now().await.unwrap();
            assert_eq!(
                env.engine.usage_gen_covered(),
                1,
                "手动同步成功后必须推进已覆盖代际"
            );

            let baseline = count(&env.requests().await, "/coverage");
            // 起 worker:事件已被覆盖 ⇒ 不得再跑冗余的一轮。
            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert_eq!(
                count(&env.requests().await, "/coverage"),
                baseline,
                "已被手动同步覆盖的事件不得再触发冗余一轮"
            );
        }

        /// 重新同意(撤销后 / 换账号后)时复位运行时闸 ⇒ **不受**「两次实际
        /// 同步 ≥5min」限制(否则用户点完同意还要干等 5 分钟)。
        #[tokio::test]
        async fn re_consent_within_five_minutes_uploads_immediately() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.mark_success(); // 刚上传过 ⇒ 5min 闸关闭
            assert!(
                !env.engine.should_run(Utc::now()),
                "兜底路径:5min 内不得再跑"
            );
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            assert!(
                env.engine.should_run(Utc::now()),
                "重新同意后必须能立即上传(不得被 5min 闸挡住)"
            );
        }

        /// worker 撞上「在途同步」(单飞闸被占)⇒ 本轮跳过 ⇒ **不得**等满
        /// 60s tick 才补轮。
        #[tokio::test]
        async fn worker_retries_promptly_after_inflight_busy() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.set_usage_debounce(Duration::from_millis(50));
            mount_cloud(&env.server, None).await;

            // 占住单飞闸(模拟手动同步在途)。
            let busy = env.engine.inflight.try_lock().unwrap();
            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(busy);
            assert!(
                wait_for_coverage_count(&env.server, 1, Duration::from_secs(10)).await,
                "在途结束后必须及时补轮(不得等满 60s tick)"
            );
        }

        /// 「立即 kick」不得让 5min 闸把**事件路径**一起吞掉:事件待办
        /// 且 debounce 已到期时,立即 kick 必须能触发事件路径那一轮。
        #[tokio::test]
        async fn immediate_wake_evaluates_the_event_path() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.set_usage_debounce(Duration::from_millis(50));
            // 短重试拉长(免得短重试替事件路径「补轮」,让断言只测立即
            // kick 这一条)。
            env.engine.set_usage_retry_delay(Duration::from_secs(30));
            mount_cloud(&env.server, None).await;

            // 刚上传过 ⇒ 5min 闸关闭(兜底路径被挡)。
            env.engine.mark_success();
            // 一个待办事件。
            env.engine.notify_usage_event();

            // 占住单飞闸 ⇒ worker 撞在途后跳过一轮。
            let busy = env.engine.inflight.try_lock().unwrap();
            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            // 等 debounce 到期(那一轮撞上在途被跳过)。
            tokio::time::sleep(Duration::from_millis(300)).await;

            // 在途结束(手动同步完成 ⇒ kick)。
            drop(busy);
            env.engine.kick();
            assert!(
                wait_for_coverage_count(&env.server, 1, Duration::from_secs(10)).await,
                "立即 kick 必须能走事件路径(不得被 5min 闸吞掉)"
            );
        }

        /// 用量事件 ⇒ 近实时上传一轮(**不等 5min**)。
        ///
        /// 启动轮已经上传过一次(`last_upload_at` 已置)⇒ 兜底路径被 5min
        /// 闸挡住 ⇒ 这一轮**只可能**由用量事件触发。
        #[tokio::test]
        async fn worker_uploads_after_usage_event_without_waiting_five_minutes() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.set_usage_debounce(Duration::from_millis(50));
            mount_cloud(&env.server, None).await;

            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });

            // worker 启动轮:上传一次。
            assert!(
                wait_for_coverage_count(&env.server, 1, Duration::from_secs(15)).await,
                "worker 启动后必须先跑一轮"
            );
            assert!(wait_until_idle(&env, Duration::from_secs(15)).await);
            let baseline = count(&env.requests().await, "/coverage");

            // 用量事件 ⇒ 近实时再上传一轮。
            env.engine.notify_usage_event();
            assert!(
                wait_for_coverage_count(&env.server, baseline + 1, Duration::from_secs(15)).await,
                "用量事件必须触发上传(不得等 5min)"
            );
        }

        /// 连续事件**合并**成一轮(不是每事件一轮 HTTP)。
        #[tokio::test]
        async fn consecutive_usage_events_are_merged_into_one_upload_round() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.set_usage_debounce(Duration::from_millis(400));
            mount_cloud(&env.server, None).await;

            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            assert!(wait_for_coverage_count(&env.server, 1, Duration::from_secs(15)).await);
            assert!(wait_until_idle(&env, Duration::from_secs(15)).await);
            let baseline = count(&env.requests().await, "/coverage");

            // 5 个连续事件(间隔 50ms;总跨度 < debounce)。
            for _ in 0..5 {
                env.engine.notify_usage_event();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(
                wait_for_coverage_count(&env.server, baseline + 1, Duration::from_secs(15)).await,
                "合并后必须至少上传一轮"
            );
            // 等 debounce + 余量:不得出现第二轮。
            tokio::time::sleep(Duration::from_millis(900)).await;
            assert_eq!(
                count(&env.requests().await, "/coverage"),
                baseline + 1,
                "连续事件必须合并成**一轮**上传(不得每事件一轮)"
            );
        }

        /// 上传在途时又来事件 ⇒ 记 dirty ⇒ 本轮结束后自动补一轮
        /// (通知不丢、不并发)。
        #[tokio::test]
        async fn usage_event_during_inflight_upload_triggers_another_round() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.set_usage_debounce(Duration::from_millis(50));
            // coverage 延迟 ⇒ 第一轮在途窗口足够长,事件必然落在途中。
            mount_cloud(&env.server, Some(Duration::from_millis(800))).await;

            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });

            // 等第一轮发出 coverage(响应还没回来 ⇒ 仍在途)。
            assert!(
                wait_for_coverage_count(&env.server, 1, Duration::from_secs(15)).await,
                "第一轮必须发出 coverage 请求"
            );
            // 在途期间来事件。
            env.engine.notify_usage_event();
            assert!(
                wait_for_coverage_count(&env.server, 2, Duration::from_secs(20)).await,
                "在途期间的事件必须在本轮结束后自动补一轮"
            );
        }

        /// 事件 kick **不得**绕过退避 / 自动暂停。
        #[tokio::test]
        async fn usage_event_does_not_bypass_backoff_or_auto_pause() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.engine.set_usage_debounce(Duration::from_millis(50));
            mount_cloud(&env.server, None).await;

            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            assert!(wait_for_coverage_count(&env.server, 1, Duration::from_secs(15)).await);
            assert!(wait_until_idle(&env, Duration::from_secs(15)).await);
            let baseline = count(&env.requests().await, "/coverage");

            // 网络类失败 ⇒ 进退避阶梯。
            env.engine.handle_error(UploadError::Network).await;
            assert!(
                !env.engine.should_run_event(Utc::now()),
                "退避期内事件路径不得放行"
            );
            env.engine.notify_usage_event();
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert_eq!(
                count(&env.requests().await, "/coverage"),
                baseline,
                "退避期内不得因用量事件产生任何请求"
            );

            // 永久类错误 ⇒ 自动暂停。
            env.engine
                .handle_error(UploadError::Permanent("invalid_bucket"))
                .await;
            assert!(
                !env.engine.should_run_event(Utc::now()),
                "自动暂停后事件路径不得放行"
            );
        }

        /// 未同意 ⇒ 事件**不得**产生任何网络(零网络硬闸)。
        #[tokio::test]
        async fn usage_event_without_consent_does_not_upload() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.engine.set_usage_debounce(Duration::from_millis(50));
            mount_cloud(&env.server, None).await;

            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            tokio::time::sleep(Duration::from_millis(200)).await;
            env.engine.notify_usage_event();
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert!(
                env.requests().await.is_empty(),
                "未同意时用量事件不得触发任何云端请求"
            );
        }

        /// 已撤销 ⇒ 事件**不得**产生任何网络。
        #[tokio::test]
        async fn usage_event_after_revoke_does_not_upload() {
            let env = CmdEnv::new(Some("user-a")).await;
            let mut state = enabled_state("user-a");
            disable_for_revoke(&mut state);
            env.write_state(&state);
            env.engine.set_usage_debounce(Duration::from_millis(50));
            mount_cloud(&env.server, None).await;

            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            tokio::time::sleep(Duration::from_millis(200)).await;
            env.engine.notify_usage_event();
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert!(
                env.requests().await.is_empty(),
                "撤销后用量事件不得触发任何云端请求"
            );
        }

        /// 未登录(会话无账号)⇒ 事件**不得**产生任何网络。
        ///
        /// 状态里仍有账号 + 已同意,但登录态没了 ⇒ 同步在取 token 之前
        /// 就短路(零网络)。
        #[tokio::test]
        async fn usage_event_while_logged_out_does_not_upload() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            env.session.set_account(None); // 登出
            env.engine.set_usage_debounce(Duration::from_millis(50));
            mount_cloud(&env.server, None).await;

            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            tokio::time::sleep(Duration::from_millis(200)).await;
            env.engine.notify_usage_event();
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert!(
                env.requests().await.is_empty(),
                "未登录时用量事件不得触发任何云端请求"
            );
        }

        /// 「立即 kick」(同意 / 账号变化 / 手动同步)**不得**被新增的
        /// 用量事件 debounce 延迟 —— debounce 设成 30s 时,同意后的上传
        /// 仍必须在几秒内发生(否则就是被 debounce 拖住了)。
        #[tokio::test]
        async fn immediate_kick_is_not_delayed_by_the_usage_debounce() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.engine.set_usage_debounce(Duration::from_secs(30));
            mount_cloud(&env.server, None).await;

            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            // 未同意 ⇒ 启动轮不传(零网络)。
            tokio::time::sleep(Duration::from_millis(200)).await;

            // 同意 ⇒ 立即 kick ⇒ 立刻上传(不等 30s 的 debounce)。
            env.engine
                .set_enabled(true, Some(USAGE_UPLOAD_CONSENT_VERSION))
                .await
                .unwrap();
            assert!(
                wait_for_coverage_count(&env.server, 1, Duration::from_secs(10)).await,
                "同意后的立即 kick 不得被用量事件 debounce 延迟"
            );
        }

        /// 桌面**聊天**记账路径(与网关同源 recorder)落盘成功后必须触发
        /// 「已落盘」通知 —— 近实时上传的触发源。
        ///
        /// 断言只取**身份过滤**后的计数(唯一 source / provider / model)
        /// ⇒ hermetic:兄弟测试的并行落盘不会把计数抬高(「≥1」式断言会
        /// 误报绿)。本测试同时用**生产接线**注册监听器(引擎侧因此也被
        /// 通知),但断言不依赖那个未按身份过滤的计数。
        #[tokio::test]
        async fn chat_usage_persist_notifies_the_upload_engine() {
            use kaya_core::usage_stats::{UsageEvent, UsageRecorder};
            const CHAT_PROVIDER: &str = "p_chat01";
            const CHAT_MODEL: &str = "m_chat01";
            let env = CmdEnv::new(Some("user-a")).await;
            // ① 生产接线(桌面 setup 同一段):弱引用 + 唤醒上传引擎。
            let listener_id = register_usage_event_hook(&env.engine);
            // ② 身份过滤探针:只统计**桌面聊天路径**那条事件(唯一身份)
            // ⇒ 兄弟测试的并行落盘不会把计数抬高(「≥1」式断言会误报绿)。
            let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let h = hits.clone();
            let probe_id = kaya_core::usage_stats::add_persisted_event_listener(Arc::new(
                move |ev: &UsageEvent| {
                    if ev.source == "chat"
                        && ev.provider_id == CHAT_PROVIDER
                        && ev.model_id == CHAT_MODEL
                    {
                        h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                },
            ));
            // 兜底:即使断言 panic 也不把 listener 泄漏给其它测试。
            struct Guard(u64, u64);
            impl Drop for Guard {
                fn drop(&mut self) {
                    kaya_core::usage_stats::remove_persisted_event_listener(self.0);
                    kaya_core::usage_stats::remove_persisted_event_listener(self.1);
                }
            }
            let _guard = Guard(listener_id, probe_id);

            let dir = tempfile::tempdir().unwrap();
            // 桌面聊天路径(`llm_commands::build_usage_meter`)用的同一个
            // recorder 类型。
            let recorder =
                kaya_core::usage_stats::JsonlUsageRecorder::new(dir.path().to_path_buf());
            recorder.record(&UsageEvent {
                deployment: Some("cn".to_string()),
                ts: chrono::Utc::now().to_rfc3339(),
                source: "chat".into(),
                agent: "chat".into(),
                provider_id: CHAT_PROVIDER.into(),
                model_id: CHAT_MODEL.into(),
                prompt_tokens: Some(3),
                completion_tokens: Some(2),
                total_tokens: Some(5),
            });
            // 落盘在 spawn_blocking 里 ⇒ 有界轮询等落定(只等**自己**那条
            // 身份的事件;不依赖任何未按身份过滤的全局计数)。
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                if hits.load(std::sync::atomic::Ordering::SeqCst) >= 1 {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "桌面聊天路径的用量落盘必须触发通知"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert_eq!(
                hits.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "桌面聊天路径自己的事件必须被通知(身份精确,不受兄弟测试影响)"
            );
        }

        /// 取消闸置位时,一轮同步以**正常跳过**收尾:不是错误、不是
        /// 成功同步、不推进游标、**零网络**(连 token 与 coverage 都不取)。
        #[tokio::test]
        async fn cancelled_round_is_a_skipped_outcome_without_cloud_traffic() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));
            mount_cloud(&env.server, None).await;

            // 取消闸置位(等价于用户点了「关闭上传」,在途同步被打断)。
            env.engine.deps.cancel.store(true, Ordering::SeqCst);
            let outcome = env.engine.run_round().await.unwrap();
            assert_eq!(
                outcome.skipped,
                Some("cancelled"),
                "取消 = 正常跳过(不是错误、不是成功同步)"
            );
            assert_eq!(
                count(&env.requests().await, "/coverage"),
                0,
                "取消后零网络(连 coverage 都不该取)"
            );
            // 取消不是成功同步 ⇒ 不刷新 `last_sync_at`、不清错误码。
            let status = env.engine.status();
            assert!(status.last_sync_at.is_none(), "取消不得算作成功同步");
            assert!(status.last_error.is_none(), "取消不是错误");
        }

        /// 「关闭上传」完成后**取消闸必须复位** —— 否则一次失败的关闭
        /// (或任何一次关闭)都会永久抑制后续同步(用户再也传不了用量,
        /// 界面上也看不出原因)。
        #[tokio::test]
        async fn cancel_flag_is_reset_after_the_disable_completes() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));

            env.engine.set_enabled(false, None).await.unwrap();
            assert!(
                !env.engine.deps.cancel.load(Ordering::SeqCst),
                "关闭完成后取消闸必须复位(不得永久抑制后续同步)"
            );

            // 复位后的一轮**照常**跑(未被取消)。
            mount_cloud(&env.server, None).await;
            env.engine.deps.cancel.store(false, Ordering::SeqCst);
            let outcome = env.engine.run_round().await.unwrap();
            assert_ne!(outcome.skipped, Some("cancelled"), "复位后不得再被取消");
        }

        /// 「关闭上传」的命令 future 被 **abort / drop** 时,取消闸必须复位。
        ///
        /// 场景:关闭命令在**等在途同步**(inflight)那一步被中止(调用方
        /// 取消、窗口关闭、future 被 drop)⇒ 关闭态**永远不会落盘**,
        /// 关闭态落盘后的那句复位也**永远不会执行** ⇒ 取消闸**永久**
        /// 置位 ⇒ 之后每一轮同步都被 `skipped("cancelled")` 跳过
        /// (用户再也传不了用量,界面上也看不出原因)。
        ///
        /// 断言:中止该命令 future 后取消闸必须复位,且复位后的一轮照常跑。
        #[tokio::test]
        async fn aborted_disable_command_resets_the_cancel_flag() {
            let env = CmdEnv::new(Some("user-a")).await;
            env.write_state(&enabled_state("user-a"));

            // 占住 inflight ⇒ 「关闭上传」停在「等在途同步」那一步
            // (取消闸已置位,关闭态还没落盘)。
            let held = env.engine.inflight.lock().await;
            let engine = env.engine.clone();
            let disable = tokio::spawn(async move { engine.set_enabled(false, None).await });

            // 等取消闸置位(关闭命令已越过第一道闸)。
            let mut saw_cancel = false;
            for _ in 0..200 {
                if env.engine.deps.cancel.load(Ordering::SeqCst) {
                    saw_cancel = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(saw_cancel, "关闭命令必须已置位取消闸");

            // 中止该命令 future(= 模拟命令被取消 / 调用方 drop)。
            disable.abort();
            let _ = disable.await;

            assert!(
                !env.engine.deps.cancel.load(Ordering::SeqCst),
                "中止后取消闸必须复位(不得永久抑制后续同步)"
            );
            drop(held);

            // 复位后的一轮**照常**跑(未被取消)。
            mount_cloud(&env.server, None).await;
            let outcome = env.engine.run_round().await.unwrap();
            assert_ne!(outcome.skipped, Some("cancelled"), "复位后不得再被取消");
        }

        /// 「关闭上传」必须能**打断**在途同步的 429 等待。
        ///
        /// 场景:回填批数 >10 必撞服务端限流(契约 §3.6 / §8:回填 10
        /// 请求/分钟/用户);若服务端**持续**返回 429 + `Retry-After`,
        /// 这一轮会一直等下去 —— 而「关闭上传」(`set_enabled(false)`)
        /// 要等在途同步(inflight)退出 ⇒ 用户点了关闭**没反应**。
        ///
        /// 断言:
        /// - `set_enabled(false)` **及时完成**(不等满 `Retry-After`);
        /// - 取消后**不再发摄入请求**(取消与退出之间也不发);
        /// - 游标**不推进**(取消不是成功同步);
        /// - 落盘状态 = **已关闭**;
        /// - 在途同步以**正常跳过**收尾(不是错误、不是成功同步)。
        ///
        /// 虚拟时钟:`Retry-After: 60` 的等待瞬时过去(客户端**不设请求
        /// 超时** —— 虚拟时钟下请求超时定时器会瞬时到期,把在途请求掐掉;
        /// 见 [`CloudClient::with_timeout`])。生产仍是 10s 超时。
        #[tokio::test(start_paused = true)]
        async fn disabling_upload_cancels_an_in_flight_rate_limited_backfill() {
            let env = CmdEnv::new_paused(Some("user-a")).await;
            // 首次同意(还没回填过)⇒ 走 30 天回填窗口。
            let mut state = enabled_state("user-a");
            state.backfill_done = false;
            state.cursor = None;
            env.write_state(&state);

            let server_now = dt("2026-10-25T08:00:00Z");
            let from = server_now - chrono::Duration::days(30);
            // 721 个整点 × 8 个模型 = 5768 个桶 ⇒ 12 批(>10 批 ⇒ 必然
            // 撞服务端「回填 10 请求/分钟」的限流)。
            let models: Vec<String> = (0..8).map(|i| format!("model-{i}")).collect();
            let model_refs: Vec<&str> = models.iter().map(|s| s.as_str()).collect();
            env.write_events_bulk(from, 721, &model_refs, "p_aaaa1111");

            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code": 0, "data": {}, "message": "ok"}),
            )
            .await;
            // 前 10 批成功,第 11 批起**持续** 429(服务端一直不给过)。
            let responder = Arc::new(BackfillResponder::persistent_from(
                11,
                env.state_file.clone(),
            ));
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/backfill"))
                .respond_with(SharedResponder(responder.clone()))
                .mount(&env.server)
                .await;

            // 启动同步(`sync_now` 占住 inflight ⇒ 「关闭上传」要等它)。
            let engine = env.engine.clone();
            // 一个待办用量事件:取消**不得**把它当成「已覆盖」。
            env.engine.notify_usage_event();
            let sync = tokio::spawn(async move { engine.sync_now().await });

            // 等到第一次 429(第 11 个回填请求到达)。
            //
            // ⚠ 等待上界用**真实**墙钟而不是虚拟时钟:虚拟时钟下任何
            // pending 定时器都会让 runtime 在 park 时**直接跳到那个
            // 截止点**(虚拟时钟的自动推进)⇒ 虚拟 `timeout` 会瞬间
            // 触发、变成假失败。这里只等「状态收敛」(轮询是收敛等待,
            // 不是性能断言)。
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                if responder.seen.load(Ordering::SeqCst) >= 11 {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "必须等到第一次 429(持续限流场景)"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }

            // 「关闭上传」必须**及时**完成(不得等满 `Retry-After` = 60s)。
            //
            // 上界用**真实**墙钟:虚拟时钟下任何 pending 定时器都会让
            // runtime 在 park 时**直接跳到那个截止点** ⇒ 虚拟 `timeout`
            // 会在真实进展之前就触发(假失败)。这里的轮询是「等状态
            // 收敛」,不是性能断言。
            let before_disable = responder.seen.load(Ordering::SeqCst);
            let engine = env.engine.clone();
            let disable = tokio::spawn(async move { engine.set_enabled(false, None).await });
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                if disable.is_finished() {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "关闭上传必须及时完成(不得被在途同步的 429 等待挡住)"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            disable.await.unwrap().expect("关闭上传必须成功");

            // 在途同步以**正常跳过**收尾(不是错误、不是成功同步)。
            let status = sync.await.unwrap().expect("同步必须以跳过收尾,不是错误");
            assert_eq!(
                status.last_result.as_deref(),
                Some("skipped"),
                "前 10 批已被云端接受;取消只表示本轮未完成,不表示零上传"
            );
            assert!(
                status.last_error.is_none(),
                "取消不是错误: {:?}",
                status.last_error
            );
            assert!(
                status.last_sync_at.is_none(),
                "取消不是成功同步(不刷新 last_sync_at)"
            );
            assert_eq!(
                env.engine.usage_gen_covered(),
                0,
                "取消不得把待办用量事件当成已覆盖"
            );

            // 落盘状态 = 已关闭;游标**不推进**到云端时间(取消不是同步)。
            let persisted = env.state();
            assert!(!persisted.enabled, "关闭后 enabled 必须为 false");
            assert_ne!(
                persisted.cursor,
                Some(server_now),
                "取消不得把游标推进到云端时间"
            );

            // 取消之后**不再发摄入请求**。
            //
            // 允许至多一个**已经发出**的请求在取消之后才落地(单线程
            // runtime 下,请求已写出去时测试任务才可能置位取消闸);但
            // 关闭完成之后必须**完全停止**。
            let after_disable = responder.seen.load(Ordering::SeqCst);
            assert!(
                after_disable <= before_disable + 1,
                "取消后不得再发摄入请求(实际 {after_disable} > {before_disable})"
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert_eq!(
                responder.seen.load(Ordering::SeqCst),
                after_disable,
                "关闭完成后不得再发摄入请求"
            );
        }

        /// 游标领先(等云端时钟)期间,**事件驱动路径**也必须被「两轮
        /// ≥5min」节流。
        ///
        /// 背景:游标领先时每一轮都是「跳过」(等待)。60s 兜底检查靠
        /// `last_upload_at` 节流,但**事件路径**原本不受该间隔限制 ⇒
        /// 待办用量事件持续到达时,每个事件都会拉一次 coverage ⇒ 等待
        /// 期退化成高频轮询(云端无意义负载 + 本机无意义请求)。
        ///
        /// 断言(真实 worker + 真实唤醒:用量事件 + 立即 kick):
        /// - 等待窗口内反复唤醒 ⇒ coverage 请求数**不增加**;
        /// - 间隔到期后 ⇒ coverage 请求数增加(等待结束后自动补一轮)。
        ///
        /// 5min 是墙钟常量,测试**不真等 5 分钟**:把 `last_upload_at`
        /// 往前拨 = 等价于「间隔已过去」(判据就是 `now - last_upload_at`
        /// 与常量比较),避免分钟级的真实等待。
        #[tokio::test]
        async fn worker_cursor_ahead_wait_throttles_the_event_path() {
            let env = CmdEnv::new(Some("user-a")).await;
            // 游标领先云端时间(云端时间 = 2026-10-25T08:00:00Z)。
            let mut ahead = enabled_state("user-a");
            ahead.cursor = Some(dt("2026-10-25T09:00:00Z"));
            env.write_state(&ahead);
            env.engine.set_usage_debounce(Duration::from_millis(30));
            env.engine.set_usage_max_wait(Duration::from_millis(60));
            mount_cloud(&env.server, None).await;

            let engine = env.engine.clone();
            tokio::spawn(async move { engine.run_worker().await });
            // 第 1 轮:游标领先 ⇒ 跳过(等待)。
            assert!(wait_for_coverage_count(&env.server, 1, Duration::from_secs(15)).await);
            assert!(wait_until_idle(&env, Duration::from_secs(15)).await);
            let baseline = count(&env.requests().await, "/coverage");
            assert_eq!(baseline, 1, "此时只应有第一轮 coverage");

            // 待办用量事件(跳过的轮次**不覆盖**代际 ⇒ 待办保留)。
            env.engine.notify_usage_event();
            // 反复唤醒:事件路径 + 立即 kick(两条路径都必须被节流)。
            for _ in 0..40 {
                env.engine.notify_usage_event();
                env.engine.kick();
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert_eq!(
                count(&env.requests().await, "/coverage"),
                baseline,
                "游标等待期间事件路径必须被 5min 间隔节流(不得每事件一次 coverage)"
            );

            // 间隔到期:把 `last_upload_at` 往前拨(等价于等到间隔过去)。
            {
                let mut rt = env.engine.runtime.lock().unwrap();
                rt.last_upload_at =
                    Some(Utc::now() - chrono::Duration::seconds(UPLOAD_INTERVAL_SECS + 1));
            }
            // 再唤醒 ⇒ 自动补一轮(覆盖请求增加)。
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            loop {
                env.engine.notify_usage_event();
                if count(&env.requests().await, "/coverage") > baseline {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "游标等待的间隔到期后必须自动补一轮"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        /// 回填批数多时必然撞服务端限流(契约 §3.6 / §8:回填 **10
        /// 请求/分钟/用户**)⇒ 中途 429 必须**重发同一批**,不能整轮
        /// 从头再来。
        ///
        /// 旧行为:第 11 批 429 ⇒ 整轮失败(游标不推进)⇒ 下一轮**从第
        /// 1 批重来** ⇒ 又在第 11 批 429 ⇒ 永远传不完(活锁)。
        ///
        /// 断言(真实 wiremock + 虚拟时钟):
        /// - 撞 429 的那一批被**重发**(body 逐字相同);
        /// - 前面成功的批**不重发**(总请求数 = 批数 + 1);
        /// - 后续批全部完成(批数按成功批计);
        /// - 游标**只在最后**推进(请求期间游标保持不变)。
        ///
        /// 虚拟时钟(`start_paused`):`Retry-After: 60` 的等待瞬时过去
        /// —— 客户端**不设请求超时**(见 [`CloudClient::with_timeout`]:
        /// 虚拟时钟下请求超时定时器会瞬时到期,把在途请求掐掉)。
        #[tokio::test(start_paused = true)]
        async fn backfill_429_resumes_the_same_batch_without_resending_earlier_batches() {
            let env = CmdEnv::new_paused(Some("user-a")).await;
            // 首次同意(还没回填过)⇒ 走 30 天回填窗口。
            let mut state = enabled_state("user-a");
            state.backfill_done = false;
            state.cursor = None;
            env.write_state(&state);

            let server_now = dt("2026-10-25T08:00:00Z");
            let from = server_now - chrono::Duration::days(30);
            // 721 个整点 × 8 个模型 = 5768 个桶 ⇒ 12 批(>10 批 ⇒ 必然
            // 撞服务端「回填 10 请求/分钟」的限流)。
            let models: Vec<String> = (0..8).map(|i| format!("model-{i}")).collect();
            let model_refs: Vec<&str> = models.iter().map(|s| s.as_str()).collect();
            env.write_events_bulk(from, 721, &model_refs, "p_aaaa1111");

            // 期望批数:用**同一套**切分逻辑算(不写死「500 桶/批」的魔数)。
            let agg = kaya_core::usage_upload::aggregate_range(
                kaya_core::usage_stats::UsageDeployment::Cn,
                &env.usage_dir,
                from,
                server_now,
                UploadBucketSize::Hour,
                &BTreeMap::new(),
                server_now,
            );
            let expected_batches =
                kaya_core::usage_upload::batches("d_aaaa1111", agg.buckets.clone(), Some(30)).len();
            assert!(
                expected_batches > 10,
                "回填批数必须 >10(服务端限流 10 请求/分钟),实际 {expected_batches}"
            );

            // 云端替身:coverage + 设备注册 + 回填(第 11 批撞一次 429)。
            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code": 0, "data": {}, "message": "ok"}),
            )
            .await;
            let responder = Arc::new(BackfillResponder::new(11, env.state_file.clone()));
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/backfill"))
                .respond_with(SharedResponder(responder.clone()))
                .mount(&env.server)
                .await;

            let outcome = env
                .engine
                .run_round()
                .await
                .expect("回填撞限流后必须整轮跑完(重发同一批)");
            assert!(outcome.backfilled, "走的是回填路径");
            assert_eq!(
                outcome.batches_sent, expected_batches,
                "批数按**成功批**计(重试不重复计)"
            );

            // 请求数 = 批数 + 1:只有撞限流的那一批被重发。
            let bodies = responder.bodies.lock().unwrap().clone();
            assert_eq!(
                bodies.len(),
                expected_batches + 1,
                "只允许重发撞限流的那一批(前面的批不得重发)"
            );
            let failed_idx = 10; // 第 11 批(0 起)。
            assert_eq!(
                bodies[failed_idx],
                bodies[failed_idx + 1],
                "重发必须逐字相同(同一批)"
            );
            let earlier: BTreeSet<&String> = bodies.iter().take(failed_idx).collect();
            assert_eq!(earlier.len(), failed_idx, "前面的批必须互不相同(没有重发)");
            assert!(
                !earlier.contains(&bodies[failed_idx]),
                "前面的批不得与失败批相同"
            );

            // 游标只在最后推进:请求期间游标保持未推进。
            let cursors = responder.cursors.lock().unwrap().clone();
            assert!(
                cursors.iter().all(|c| c.is_none()),
                "请求期间游标不得提前推进"
            );
            assert_eq!(
                env.state().cursor,
                Some(server_now),
                "全部批次成功后才推进游标"
            );
        }

        /// 服务端**持续** 429(一直不给过)不得让一轮同步无限等待:单批
        /// 429 等待超过 [`MAX_429_WAITS_PER_BATCH`] 次 ⇒ 本轮以**可重试**
        /// 的 429 收尾(走引擎退避阶梯),游标**不推进**(下一轮重发整轮
        /// 累计桶,幂等安全)—— 跨进程锁与「同步中」状态不被无限占用。
        ///
        /// 虚拟时钟(`start_paused`):每次 60s 的 `Retry-After` 等待瞬时
        /// 过去 —— 客户端**不设请求超时**(见 [`CloudClient::with_timeout`]:
        /// 虚拟时钟下请求超时定时器会瞬时到期,把在途请求掐掉)。
        #[tokio::test(start_paused = true)]
        async fn persistent_429_stops_waiting_after_the_per_batch_cap() {
            let env = CmdEnv::new_paused(Some("user-a")).await;
            // 首次同意(还没回填过)⇒ 走 30 天回填窗口。
            let mut state = enabled_state("user-a");
            state.backfill_done = false;
            state.cursor = None;
            env.write_state(&state);
            env.write_event("2026-10-25T07:30:00Z", "builtin", "default");

            Mock::given(method("GET"))
                .and(url_path("/user/usage/tokens/coverage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(coverage_body(
                    "hour",
                    90,
                    "2026-10-25T08:00:00Z",
                )))
                .mount(&env.server)
                .await;
            expect_json(
                &env.server,
                "POST",
                "/user/devices",
                json!({"code": 0, "data": {}, "message": "ok"}),
            )
            .await;
            // 持续限流:从第 1 个回填请求起一直 429。
            let responder = Arc::new(BackfillResponder::persistent_from(
                1,
                env.state_file.clone(),
            ));
            Mock::given(method("POST"))
                .and(url_path("/user/usage/tokens/backfill"))
                .respond_with(SharedResponder(responder.clone()))
                .mount(&env.server)
                .await;

            let err = env
                .engine
                .run_round()
                .await
                .expect_err("持续 429 超过上限 ⇒ 本轮必须失败(可重试)");
            assert_eq!(
                err,
                UploadError::RetryAfter {
                    seconds: DEFAULT_RETRY_AFTER_SECS
                },
                "超限后上抛可重试 429(走引擎退避阶梯)"
            );
            assert_eq!(
                responder.seen.load(Ordering::SeqCst),
                (MAX_429_WAITS_PER_BATCH + 1) as usize,
                "单批 429 等待有上限(首发 + 上限次重发后放弃本轮)"
            );
            assert_eq!(env.state().cursor, None, "失败不得推进游标");
            assert_eq!(
                env.engine.status().last_error.as_deref(),
                Some("usage_upload_rate_limited"),
                "失败码必须透出(限流)"
            );
        }
    }
}
