//! 统一模型库(2026-09-10,统一模型库 Task 1)—— 全局模型注册表,取代
//! `agent_providers.rs` 的「agent 供应商库」(后者在 Task 4 才删,本模块
//! 把它的 v1/v2 解析逻辑拷贝进来,不引用它)。
//!
//! ⚠️ 以下两段(v1 一条 ModelEntry 三端点 / v1 存储 JSON)是 **v1 历史
//! 形态**(2026-10-16 供应商分层 v2 起以 provider × model 两层为准,见
//! 下方 v2 banner 与 `ModelLibraryV2`;v1 只出现在迁移输入与旧文件留底):
//!
//! 一条 ModelEntry 携带三个可选端点:chat(BYOK 聊天)/ anthropic /
//! openai(后两者供 coding agent 配置写入),一条 Kimi Coding Plan 式
//! 端点只需登记一次。
//!
//! 存储:`~/.kaya/model-library.json`
//! ```json
//! { "version": 1, "entries": [ { "id": "m_ab12cd34", "name": "…",
//!   "chat": {"base_url":"…","model":"…","reasoning_model":"…",
//!            "thinking":"auto","max_context_messages":20},
//!   "anthropic": {"base_url":"…","model":"…"},
//!   "openai": {"base_url":"…","model":"…"} } ] }
//! ```
//! 2026-10-16(model-provider-hierarchy Task 5):新增 v2 两层格式
//!(version 2,`providers` + 模型级 models,见 `ModelLibraryV2` 与
//! spec §4);首个模型库命令触发 v1→v2 迁移(见 `migrate_store_v1_to_v2`),
//! 旧文件留底 `.migrated-v1-<ts>`。v1 CRUD / sync 读路径在 Task 6-9 切换,
//! 切换前 `entries_of` 对 v2 文件按空库返回。
//!
//! Wire 形状约定(前端 Task 2/4 镜像依赖):
//! - 磁盘 JSON 与命令**返回值**字段一律 snake_case(serde 默认);
//! - 命令**入参** entry 内部字段按扁平命令惯例 camelCase —— 靠字段上的
//!   `#[serde(alias = "...")]` 同时吃下两种形态,序列化永远 snake_case。
//!
//! 安全约定:api_key **永不落盘、永不进返回值** —— ModelEntry 结构上根本
//! 没有 key 字段;upsert 的 `apiKey` 入参与迁移上收的 key 一律写 OS
//! keychain(secrets blob,key 名 `llm_api_key_<id>`,复用 secret_tauri
//! 的 namespace 与 `^[a-z0-9_]{1,64}$` 形状校验,`m_`+8hex 天然兼容)。
//!
//! 迁移:首个读写命令发现 `~/.kaya/agent-providers.json` 时导入(v2 直接
//! 读;v1 分桶形状按 agent_providers.rs `load_store` 的 V1_BUCKETS 逻辑
//! 拷贝实现,含跨桶 (base_url,model,api_key) 全同合并)。每条 provider
//! 转 entry:新 `m_` id、端点拷贝、`chat: None`、`api_key` 非空写
//! keychain 后从内存剔除。全部成功后原文件 rename 为
//! `agent-providers.json.migrated`(同名已存在则覆盖);任一步失败:不动
//! 原文件、库文件不落盘、错误经命令包装层记 app_log(tag "models")、
//! 本次按库现状(通常为空)返回,不阻塞 app。
//!
//! 核心 CRUD 接收 `store_path` / `legacy_path` 与 `KeyStore`(测试注入
//! tempdir + 内存 fake keychain;CI/headless 无 keychain);
//! `#[tauri::command]` 包装层负责解析真实路径与 keychain namespace。
//!
//! 一次性迁移(2026-10-28):旧在线发现把「本次抓取走哪条协议」写成了模型级
//! `protocols` 白名单(Provider 配了 anthropic 端点、auto 行却只认 chat ⇒
//! Claude Code 选不到那些模型)。库文件顶层留完成标记
//! `auto_protocols_migrated`,首次触发(模型库漏斗 / overview / ensure 同款
//! 触发点)把 `source == "auto"` 且 `protocols` 是**旧代码真正写下的单元素
//! 已知协议形状**(`["chat"]` / `["openai"]` / `["anthropic"]`)的行**清空
//! protocols**(恢复「继承 Provider 全部启用端点」);多元素显式数组、单元素
//! 但值不在已知协议集合里的数组、`manual` 行与其它 source 一律不动。
//! 未知顶层 / provider / 模型字段的**值**保留(整份文件经 `write_store` 的
//! JSON 重排落盘 ⇒ 键序 / 空白可能改写)。标记存在即 no-op；显式编辑与在线发现只读检查，不触发迁移。
//!
//! ## 绑定与同步(2026-09-10,agent 绑定 spec §3.1 / §4.3)
//!
//! 库文件顶层多一个 `bindings`(v2 起:agent_id → `Binding`
//! {provider_id, model_id, via_gateway, kaya_managed?, only_bound_model?};
//! v1 历史形态 agent_id → entry_id,见下方 `Binding` 文档),记录「哪个
//! agent 在用哪个 provider/模型」—— 见 `agent_model_sync.rs`(事实源 =
//! 库,agent 配置文件 = 投影)。本模块负责:
//!
//! - 访问器 `bindings_of` / `set_binding_v2` / `clear_binding`(形状非法按空
//!   处理 + `bindings_shape_warning` 让命令层记 app_log,绝不让库读失败;
//!   `bindings_of` 只丢**非法项**,合法项照常用 —— 一个坏值不该让整份绑定
//!   登记失效;「非法」含 id **形状**校验,见 `binding_pair`;`set_binding` 是
//!   测试用老载体夹具,生产写口为 `set_binding_v2`);
//!   `bindings` 键在**清掉最后一条绑定时删除**(n1:不把空壳留在用户文件里);
//! - 条目读路径**逐条容错**(2026-10-07):单条 entry 反序列化失败(手改
//!   删掉 `name` / `chat.thinking` 等)不再让整库报 "corrupt entries key"
//!   (否则 list / upsert / delete 全失败,UI 无修复路径);坏条目不进返回
//!   列表、由 `entries_shape_warning` 经编排记 warn 级 app_log,原始 JSON
//!   在写回时逐字保留在数组尾部(`persist`),delete 在其它条目损坏时仍
//!   可用。entries 键**整体**不是数组仍报错(整库形状损坏,不同语义);
//! - 编排的单一入口 `mutate_library`(M4):migrate → adopt(用**变更前**的
//!   条目)→ CRUD → sync 全部跑在**同一个 `STORE_LOCK` 临界区**里。此前每一步
//!   各自取锁做 read-modify-write,崩溃 / 掉电会停在中间态(绑定已改、agent
//!   配置没跟上,留下悬空绑定)——现在调用方拿到的要么是全部生效,要么没有
//!   agent 配置被单方面改写;那三类命令只是「解析路径 → 调它 → 记 app_log」
//!   的薄壳。bindings 是库文件顶层键,经 `persist_store` 与 providers 分头
//!   落盘(`persist_providers`;`persist` 只服务 legacy 导入;v1→v2 迁移经
//!   `copy_migrated_v1_backup` + `write_store` 落盘),
//!   所以绑定天然随库落盘、老版本忽略它、也不会被 provider 的增删改写丢掉;
//! - **悬空绑定的收敛**(M3):读路径(`agents_model_config_get` /
//!   `model_library_list`)发现绑定指向的条目已不在库里(非原子编排的残渣),
//!   就对该 agent 跑 un-apply 并清绑定 —— 见
//!   `agent_model_sync::reconcile_dangling_binding`;
//! - `LibraryOp::Upsert` 的 `clear_api_key`(`upsert_provider_locked` 实现):
//!   provider 没有 key 时显式删 keychain 里
//!   的 `llm_api_key_<p_id>`(「删掉 key」这个意图在旧契约里无法表达 ——
//!   空 api_key 一律是「保留现有 key」);清 key 与换 key 同走持久化事务:
//!   先写 credential_pending,成功提交 provider 后再清标记。失败先回滚;
//!   无法验证回滚时保留标记,出站拒读,避免残留 key 发给新端点;
//! - 登记 / 收敛失败一律**不阻断**模型库命令:单个 agent 的失败包成
//!   `SyncAction::Failed` / 逐条 `LogNote`,其余 agent 照常收敛(M1)。
//!   记 app_log(tag "models")后照常返回,`LogNote` 是这条约定的载体
//!   (`append_line` 是 async,而编排都在 spawn_blocking 的同步代码里)。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use tauri::{AppHandle, State};

use crate::agent_model_sync::GatewaySyncMode;
use crate::auth_region::Region;
use crate::auth_tauri::AuthState;
use crate::gateway_tauri;

mod edits;
pub use edits::{ModelProviderEdit, ModelProviderEditorSnapshot};

// ---------------------------------------------------------------------------
// Wire 类型
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProviderEndpoint {
    /// alias:命令入参 camelCase;序列化/磁盘永远 snake_case。
    #[serde(alias = "baseUrl")]
    pub base_url: String,
    pub model: String,
    /// OpenAI 兼容端点的 wire 能力声明:"chat" | "responses" | "both"。
    /// 缺省(旧库文件 / anthropic 切片)= "chat" —— 严格:未声明 = 不支持
    /// Responses(codex 绑定校验用)。"chat" 序列化时跳过:旧库文件写回后
    /// 逐字节不变,不需要迁移。
    #[serde(default = "default_wire", skip_serializing_if = "is_chat_wire")]
    pub wire: String,
    /// 2026-09-18(E53/E52b):停用标志。缺省 / 旧库文件 = true。
    /// `None`(从未配置)与 `enabled: false`(配过但停用)分离:停用保留
    /// base_url / model / wire,重新启用原样恢复 —— 旧语义「停用 = 置 null」
    /// 会销毁用户已填的值(E53)。语义上停用视同「摘掉该端点」:`usable` /
    /// `resolved_endpoint` / `codex_wire_ok` / 前端 `resolveEndpoint` /
    /// `entryToProfile` 一律视为不可用(同步走与删除端点相同的 un-apply +
    /// 清绑定路径)。true 序列化时跳过(缺省值不落盘,旧文件零改动)。
    #[serde(
        default = "default_enabled",
        skip_serializing_if = "is_default_enabled"
    )]
    pub enabled: bool,
}

/// `ProviderEndpoint.wire` 的缺省值(旧文件 / 旧前端不带该字段)。
fn default_wire() -> String {
    "chat".to_string()
}

/// `"chat"` 不落盘(缺省即 chat,旧文件零改动)。
fn is_chat_wire(wire: &str) -> bool {
    wire == "chat"
}

/// `enabled` 的缺省值(旧文件 / 旧前端不带该字段 = 启用)。
fn default_enabled() -> bool {
    true
}

/// `true` 不落盘(缺省即启用,与 wire 的「chat 跳过」同款理由)。
fn is_default_enabled(enabled: &bool) -> bool {
    *enabled
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ChatEndpoint {
    #[serde(alias = "baseUrl")]
    pub base_url: String,
    pub model: String,
    #[serde(default, alias = "reasoningModel")]
    pub reasoning_model: Option<String>,
    /// "auto" | "on" | "off"(upsert 校验锁死取值集合)。
    pub thinking: String,
    #[serde(default, alias = "maxContextMessages")]
    pub max_context_messages: Option<u32>,
    /// 2026-09-18(E53):停用标志,语义同 `ProviderEndpoint.enabled`
    /// (停用保留字段值、可用性判定一律视为不可用;缺省 true 不落盘)。
    #[serde(
        default = "default_enabled",
        skip_serializing_if = "is_default_enabled"
    )]
    pub enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ModelEntry {
    /// 空串 = 新增(upsert 时生成 `m_`+8hex);非空必须匹配
    /// `^m_[0-9a-f]{8}$`。
    pub id: String,
    pub name: String,
    /// BYOK 聊天端点(可选;内置模型不走这里)。
    #[serde(default)]
    pub chat: Option<ChatEndpoint>,
    /// Anthropic 协议端点(claude-code 用)。
    #[serde(default)]
    pub anthropic: Option<ProviderEndpoint>,
    /// OpenAI 兼容端点(kimi-code / opencode / codex 用)。
    #[serde(default)]
    pub openai: Option<ProviderEndpoint>,
    /// 条目级「图片输入(多模态)」三态声明(2026-10-03 设计修订):
    /// "auto"(缺省)= 前端按 LiteLLM 蒸馏快照查表(imageCapability);
    /// "on" / "off" = 用户显式声明,压过查表(上游数据滞后 / 表里没有的
    /// 逃生舱,如 deepseek 看图变体这类历史误杀的兜底)。None / "auto"
    /// 序列化时跳过(缺省不落盘,旧库文件零改动,同 wire/enabled 先例);
    /// 取值集合由 normalize_entry 校验锁死(同 thinking)。
    #[serde(default, skip_serializing_if = "is_auto_vision")]
    pub vision: Option<String>,
    /// spec §3.3:网关别名 slug,首次生成后定格不可变;None → 别名回退 kaya/<id>。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
}

/// `vision` 的缺省判定:None / "auto" 不落盘(缺省即 auto,旧文件零改动)。
fn is_auto_vision(vision: &Option<String>) -> bool {
    vision.as_deref().is_none_or(|v| v == "auto")
}

/// 磁盘文件形状(version 恒 1)。读路径整体反序列化只在**测试**里用了
/// (agent_model_sync / remote_config 的 fixture 构造);生产读路径自
/// 2026-10-07 起走 `entries_of` 的**逐条容错**解析(见该函数注释),写
/// 路径走 read-modify-write map 以保留未知顶层键(同 agent_providers 的
/// 降级共存约定)。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
// 2026-10-16(Task 6):生产读写全程走 map(`load_library` / `providers_of`),
// 本 struct 只剩测试 fixture 在用(v1 文件形状的整段反序列化)。
#[cfg_attr(not(test), allow(dead_code))]
pub struct ModelLibrary {
    pub version: u32,
    #[serde(default)]
    pub entries: Vec<ModelEntry>,
}

// ---------------------------------------------------------------------------
// Wire 类型 v2(2026-10-16,model-provider-hierarchy Task 4):
// 供应商 / 模型两层结构,取代 v1「一条 entry = 一个模型 + 三协议端点」。
// 本任务只**新增**类型与 serde 兼容层 —— v1 类型与既有行为一律不动,
// v1 → v2 迁移的读写路径在 Task 5 落地。default/skip 判定复用 v1 的
// helper(「缺省值不落盘」同一约定)。
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProviderModel {
    /// 供应商侧模型 id。
    pub id: String,
    /// "auto"|"on"|"off",语义平移自 v1 条目级 vision;None / "auto" 不落盘。
    #[serde(default, skip_serializing_if = "is_auto_vision")]
    pub vision: Option<String>,
    #[serde(
        default = "default_enabled",
        skip_serializing_if = "is_default_enabled"
    )]
    pub enabled: bool,
    /// "auto" | "manual";缺省 "manual"(v1 迁来的一律 manual),"manual" 不落盘。
    #[serde(
        default = "default_model_source",
        skip_serializing_if = "is_manual_source"
    )]
    pub source: String,
    /// 受限时落盘:["chat","anthropic","openai"] 子集;缺省 = provider 全部启用端点。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protocols: Vec<String>,
    /// 「Responses 走 Chat」模型级偏好(2026-11-21 Responses→Chat 兼容):
    /// 显式 `true` = 该模型的入站 Responses 切片复用 Chat Completions 上游
    /// (经 ResponsesToChat 适配),即使 provider 声明了原生 Responses 端点;
    /// 缺省 / `false` = 原生优先(无原生但有可用 Chat 时的自动适配行为
    /// 不由本键表达)。`false` 不落盘(旧库文件零字节变化);显式 `true`
    /// 但无可用 Chat 切片时普通供应商保存拒绝(手改库造成的非法组合在
    /// 选路侧按「无切片」处理,不得偷偷回原生);ChatGPT 订阅的固定契约
    /// 恒走原生 Responses,写盘漏斗强制复位本键。
    #[serde(default, skip_serializing_if = "is_false")]
    pub responses_via_chat: bool,
    /// 定格规则同旧 entry slug;None 不落盘。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    /// 模型上下文窗口(tokens)。目录 / 在线发现提供的可选元数据,后续
    /// 任务用它填 agent 配置;None 不落盘(旧库文件零改动)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// 单次最大输出 tokens(同上,可选元数据)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    /// 展示名(agent 配置的显示面用;None 不落盘)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// kimi-code 官方能力词表子集(thinking / always_thinking / image_in /
    /// video_in / audio_in / tool_use)的显式声明(spec §7.1);投影时与
    /// 「恒含 tool_use + vision 有效 on 追加 image_in」的派生规则并入。
    /// 空不落盘。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// **用户显式声明**的思考能力(2026-10-22 三态化):None = 未声明
    /// (走 capabilities → 目录蒸馏的兜底链);`Some(false)` = 显式
    /// **不支持**思考 —— **压过**目录蒸馏(models.dev 的 reasoning 标记
    /// 说的是「官方模型支持」,渠道实况可能不同;用户既然显式关掉了,
    /// 兜底不得再把它推回 true)。`Some(true)` 同理压过目录的「不支持」。
    ///
    /// 与 `capabilities` 的关系:显式字段**优先**于 capabilities 声明
    /// (见 [`model_supports_thinking`] 的优先级链)—— `capabilities` 是
    /// kimi 投影用的词表(且恒含 tool_use 等非思考项),思考能力单独由
    /// 本字段表达「用户说不支持」。
    ///
    /// **写盘语义(2026-10-22 裁决):整行替换** —— upsert 时入参的
    /// `thinking` **全量替换**既有行:入参 None(= wire 上**键不在**)=
    /// 该模型行**没有显式声明**,既有行的显式声明被**清除**。
    /// 与 `capabilities` / `vision` / `display_name` 同款「整行替换」
    /// 字段;前端每次 upsert 都从库读回的完整行构造载荷(有值就带、
    /// 用户点「清除声明」就不带),前端持有完整真相,Rust 不猜。
    /// (唯一例外:自动来源的在线发现合并**只补 None、不覆盖既有值**
    /// —— 见 `model_discovery::merge_discovered_models`。)
    ///
    /// None 不落盘(旧库文件零字节变化)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    /// **Rust 算出的有效值**(读取时填充;`model_supports_thinking` 的
    /// 结果)。**永不落盘** —— 写盘漏斗(`normalize_provider`)强制置
    /// None,否则库里会存下一份「算出来的副本」,用户改显式声明后那份
    /// 副本就成了脏数据。None 不落盘。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_thinking: Option<bool>,
    /// **用户显式声明**的思考档位(2026-10-24):该模型接受的离散档位,
    /// 固定词表 minimal / low / medium / high / xhigh / max / ultra(写盘漏斗归一:
    /// 小写、去重、按词表定序)。空表 = **未声明** —— 投影时回退目录
    /// 蒸馏的 `thinking_efforts`(models.dev `reasoning_options`),两者都
    /// 空则不写任何档位键(未知 ≠ 不支持)。
    ///
    /// 整行替换语义(与 `capabilities` 同款):upsert 时入参的空表 =
    /// 清除既有显式声明;前端每次 upsert 都从库读回的完整行构造载荷。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking_efforts: Vec<String>,
    /// 默认思考档位(2026-10-24):必须落在 `thinking_efforts` 内(写盘
    /// 漏斗强制校验)。None = 不指定 —— agent 自己按模型默认 / 全局默认
    /// 解析(kimi 的 `default_effort` 缺省行为)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_default: Option<String>,
    /// **Rust 算出的有效档位**(读取时填充:显式声明非空取显式,否则取
    /// 目录蒸馏;思考能力无效时为空)。**永不落盘** —— 与
    /// `effective_thinking` 同一条纪律(写盘漏斗强制清空)。空表 =
    /// 未知(下游不显示档位选择)。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effective_thinking_efforts: Vec<String>,
}

pub(crate) fn effective_token_limits(
    model: &ProviderModel,
    catalog: Option<&kaya_core::catalog::CatalogProvider>,
) -> (Option<u64>, Option<u64>) {
    let known = |value: &u64| *value > 0;
    let context_window = model
        .context_window
        .filter(known)
        .or_else(|| catalog?.context_window_for_model(&model.id).filter(known));
    let max_output_tokens = model
        .max_output_tokens
        .filter(known)
        .or_else(|| catalog?.max_output_for_model(&model.id).filter(known));
    (context_window, max_output_tokens)
}

/// `ProviderModel.source` 的缺省值(v1 迁来的一律 manual)。
fn default_model_source() -> String {
    "manual".to_string()
}

/// `"manual"` 不落盘(缺省即 manual,与 wire/enabled 的「缺省跳过」同款理由)。
fn is_manual_source(source: &str) -> bool {
    source == "manual"
}

/// `"api_key"` 与 None 都不落盘(缺省即 api_key;Phase 3 Task 3 三态:
/// None = 未声明 / 未提供,读侧经 [`provider_auth_kind`] 视同 api_key)。
fn auth_kind_is_default(kind: &Option<String>) -> bool {
    matches!(kind.as_deref(), None | Some("api_key"))
}

/// auth_kind 读侧归一(Phase 3 Task 3):None(未声明 / 旧库文件)视同
/// `"api_key"`。消费方(model_discovery 预检 / provider_auth 的 resolver /
/// provider_oauth 的 start 校验)一律走这里,不直接解 `Option`。
pub(crate) fn provider_auth_kind(provider: &ModelProvider) -> &str {
    provider.auth_kind.as_deref().unwrap_or("api_key")
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProviderEndpointV2 {
    /// 去掉 model 字段的 ProviderEndpoint;alias 同 v1(入参 camelCase,
    /// 序列化 / 磁盘永远 snake_case)。
    #[serde(alias = "baseUrl")]
    pub base_url: String,
    #[serde(default = "default_wire", skip_serializing_if = "is_chat_wire")]
    pub wire: String,
    #[serde(
        default = "default_enabled",
        skip_serializing_if = "is_default_enabled"
    )]
    pub enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ChatEndpointV2 {
    /// 去掉 model;extras 留 provider 级默认。alias 同 v1。
    #[serde(alias = "baseUrl")]
    pub base_url: String,
    #[serde(default, alias = "reasoningModel")]
    pub reasoning_model: Option<String>,
    pub thinking: String,
    #[serde(default, alias = "maxContextMessages")]
    pub max_context_messages: Option<u32>,
    #[serde(
        default = "default_enabled",
        skip_serializing_if = "is_default_enabled"
    )]
    pub enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ModelProvider {
    /// 空串 = 新增;否则 ^p_[0-9a-f]{8}$。
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_id: Option<String>,
    #[serde(default)]
    pub chat: Option<ChatEndpointV2>,
    #[serde(default)]
    pub anthropic: Option<ProviderEndpointV2>,
    #[serde(default)]
    pub openai: Option<ProviderEndpointV2>,
    /// "api_key" | "oauth";None(未声明)与 Some("api_key") 都不落盘。
    /// 读侧 None 视同 api_key(见 [`provider_auth_kind`]);upsert 入参
    /// None = 未提供 → 保留既有,Some = 显式切换(Phase 3 Task 3 三态,
    /// 显式 oauth 的目录校验见 `validate_oauth_switch`)。
    #[serde(default, skip_serializing_if = "auth_kind_is_default")]
    pub auth_kind: Option<String>,
    /// 仅 v1 迁移来的 provider:原 entry id,定格不可变;网关 legacy 别名
    /// `kaya/<m_id>` 永久可解析靠它(见 Task 9)。None 不落盘。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_entry_id: Option<String>,
    #[serde(default)]
    pub models: Vec<ProviderModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_fetched_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_fetch_error: Option<String>,
    /// provider 级自定义出站头(spec 2026-10-20 §4.2):字面值或动态哨兵
    /// `$KAYA_SESSION_FINGERPRINT`(网关注入期求值)。值是准敏感数据:进库
    /// 文件(0o600)但绝不进 app_log / 审计 / debug dump。空表不落盘。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_headers: std::collections::BTreeMap<String, String>,
}

/// v2 库文件形状(version 恒 2)。bindings 仍走 map 层,不进 struct
///(同 v1 `ModelLibrary` 的「未知顶层键保留」约定)。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
// 生产读写走 map(未知顶层键保留约定);本 struct 是形状文档 + 测试往返用。
#[cfg_attr(not(test), allow(dead_code))]
pub struct ModelLibraryV2 {
    pub version: u32,
    #[serde(default)]
    pub providers: Vec<ModelProvider>,
}

/// `skip_serializing_if` 用:false 省略(默认形态不落盘,老绑定读出仍为
/// false —— 加了字段也不改存量库文件的字节)。
fn is_false(v: &bool) -> bool {
    !*v
}

/// v2 绑定(agent_id → provider + model)。序列化**只写新形状**
/// `{provider_id, model_id, via_gateway?, kaya_managed?, only_bound_model?}`。
/// **反序列化不经过本结构**(2026-10-17 review M-10 收口;此前另有
/// `BindingV2Wire` untagged 中介做三形状判定,与 `binding_pair` 双解析器
/// 易漂移):三形状兼容读统一走 [`binding_pair`](`Binding.legacy` 即迁移
/// 通道),本结构只剩「写新形状」一处用途(`rewrite_bindings_v2` 的改写
/// 落盘 + 测试往返)。改 bindings 形状时只需动 `binding_pair` 一处。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct BindingV2 {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_gateway: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kaya_managed: Option<bool>,
    /// 2026-10-19(全量模型目录 Task 2):「只显示绑定模型」开关。
    /// true 时 agent picker / catalog 只写绑定模型一行;false(缺省)写
    /// 全量候选。false 不落盘(存量库零字节变化)。
    #[serde(default, skip_serializing_if = "is_false")]
    pub only_bound_model: bool,
    /// 2026-10-19(全量模型目录 Task 13):codex「全局接管」开关(spec §7.4)。
    /// true 时网关形态写进 codex 官方 base `config.toml`(快照先行);
    /// false(缺省)不动 base。false 不落盘(存量库零字节变化)。
    #[serde(default, skip_serializing_if = "is_false")]
    pub global_takeover: bool,
    /// 迁移通道的历史字段:老形状(裸字符串 / `{entry_id, ...}`)的 entry
    /// id 曾经经本字段传给 Task 5 迁移;M-10 后改由 `Binding.legacy` 承载,
    /// 本字段恒 None,`skip` —— 永不落盘,序列化只写新形状。
    #[serde(skip)]
    pub legacy_entry_id: Option<String>,
}

// ---------------------------------------------------------------------------
// KeyStore:keychain 写/删抽象 —— 生产实现走 secret_tauri 的 secrets blob,
// 测试注入内存 fake(keychain 在 CI/headless 不可用)。
// ---------------------------------------------------------------------------

pub trait KeyStore {
    fn set(&mut self, key: &str, value: &str) -> Result<(), String>;
    fn delete(&mut self, key: &str) -> Result<(), String>;
    /// 读回当前值(2026-09-10 agent 绑定:同步要把 keychain 的 key 与 agent
    /// 配置文件里的明文 key 逐项比对 —— 不比 key 就永远发现不了「只改了
    /// key」这种变更)。未配置 → `Ok(None)`,不是错误。
    fn get(&self, key: &str) -> Result<Option<String>, String>;
    /// 持久库的凭据必须同时核对库快照和独立的钥匙串绑定。内存测试库无外部文件。
    fn provider_store_path(&self) -> Result<Option<PathBuf>, String> {
        Ok(None)
    }
    fn get_for_provider(&self, provider: &ModelProvider) -> Result<Option<String>, String> {
        let read = || self.get_for_provider_locked(provider);
        match self.provider_store_path()? {
            Some(path) => read_credential_for_current_provider(&path, provider, read),
            None => read(),
        }
    }

    fn provider_vault(&self) -> Option<crate::secret_tauri::ProviderVault<'_>> {
        None
    }

    /// 仅用于凭据事务的回滚、迁移与授权核验，不能直接交给出站调用方。
    fn credential_state(&self, id: &str) -> Result<(Option<String>, Option<String>, bool), String> {
        match self.provider_vault() {
            Some(vault) => {
                let state = vault.read_state(id)?;
                Ok((state.key, state.binding, state.backfill_done))
            }
            None => Ok((self.get(&api_key_name(id))?, None, false)),
        }
    }

    /// 仅用于凭据事务的回滚和授权核验，不能直接交给出站调用方。
    fn credential_pair(&self, id: &str) -> Result<[Option<String>; 2], String> {
        let (key, binding, _) = self.credential_state(id)?;
        Ok([key, binding])
    }

    fn replace_credential_pair(&mut self, id: &str, pair: [Option<&str>; 2]) -> Result<(), String> {
        if let Some(vault) = self.provider_vault() {
            return vault.replace(id, pair);
        }
        match pair[0] {
            Some(key) => self.set(&api_key_name(id), key),
            None => self.delete(&api_key_name(id)),
        }
    }

    /// 调用方已经持有 STORE_LOCK，不能再次取锁。不能以可写库本身证明端点获批。
    /// 水位封存前尚未写入 `endpoint_v1` 绑定的存量密钥允许读取（随后由回填补齐绑定）；
    /// 水位封存后的无绑定密钥或已存在绑定且与当前端点不匹配时均拒绝读取。
    fn get_for_provider_locked(&self, provider: &ModelProvider) -> Result<Option<String>, String> {
        let (key, binding, backfill_done) = self.credential_state(&provider.id)?;
        if let (Some(value), Some(_)) = (&key, self.provider_vault()) {
            let confirmed = binding
                .as_deref()
                .map(|bound| {
                    Ok::<bool, String>(bound == endpoint_binding(provider, value)?.as_str())
                })
                .transpose()?
                .unwrap_or(!backfill_done);
            if !confirmed {
                return Err(format!(
                    "model_provider_endpoint_unconfirmed:{}",
                    clamp_sentinel_payload(&provider.id)
                ));
            }
        }
        Ok(key)
    }

    /// Phase 3 Task 6:oauth provider 的 access token **本地读**(零网络;
    /// 只要 token 包存在即返回,不要求未过期 —— 临期刷新归请求期 401
    /// 重放)。默认 `Ok(None)`(既有 fake / 非 oauth 路径无需实现)。
    fn oauth_access_token(&self, _provider_id: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// oauth provider 的**凭据材料**(access token + 可选的 ChatGPT 账号
    /// 身份)。未实现时显式失败,不能静默降级为只有 token;
    /// 生产实现读一次 token 包,顺带带出账号身份(避免读两次 keychain)。
    fn oauth_credential(&self, _provider_id: &str) -> Result<Option<OAuthCredential>, String> {
        Err("model_oauth_credential_unimplemented".into())
    }

    /// oauth provider 的「可用凭据存在」判定(agent sync 期望态):
    /// keychain 存在 token 包**且 access token trim 后非空**即 true(不要求
    /// 未过期)。空白 token 与网关装配口径一致按「无凭据」处理。默认 false。
    fn oauth_token_present(&self, provider_id: &str) -> Result<bool, String> {
        Ok(self
            .oauth_access_token(provider_id)?
            .is_some_and(|token| !token.trim().is_empty()))
    }
}

/// 生产 keychain 实现:与 secret_* 命令同一 service namespace
/// (region/staging 决定,dev/prod/intl 隔离一致)。
/// `pub(crate)`(Phase 3 Task 3,仅可见性):provider_oauth 的 logout 经
/// `run_library_op` 走同一条编排。
pub(crate) struct KeychainStore {
    pub(crate) region: Region,
    pub(crate) staging: bool,
}

impl KeyStore for KeychainStore {
    fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        crate::secret_tauri::secret_set_sync(self.region, self.staging, key, value)
    }
    fn delete(&mut self, key: &str) -> Result<(), String> {
        crate::secret_tauri::secret_delete_sync(self.region, self.staging, key)
    }
    fn provider_vault(&self) -> Option<crate::secret_tauri::ProviderVault<'_>> {
        kaya_core::agents::SYSTEM_CODEX_PLATFORM.then(|| crate::secret_tauri::ProviderVault {
            be: crate::isolated_test::active_secrets_backend(),
            region: self.region,
            staging: self.staging,
        })
    }
    fn provider_store_path(&self) -> Result<Option<PathBuf>, String> {
        store_path().map(Some)
    }

    fn get(&self, key: &str) -> Result<Option<String>, String> {
        crate::secret_tauri::secret_get_sync(self.region, self.staging, key)
    }
    fn oauth_access_token(&self, provider_id: &str) -> Result<Option<String>, String> {
        // 传统一 oauth keychain 域(逻辑键 llm_oauth_<p_id>);同步 I/O 的
        // 调用方都在 spawn_blocking 内(model_library 命令闭包 / 网关装配)。
        Ok(
            crate::secret_tauri::oauth_token_get_sync(self.region, self.staging, provider_id)?
                .map(|bundle| bundle.access_token),
        )
    }

    /// 一次读出凭据材料(token + 可选的 ChatGPT 账号身份)。
    fn oauth_credential(&self, provider_id: &str) -> Result<Option<OAuthCredential>, String> {
        Ok(
            crate::secret_tauri::oauth_token_get_sync(self.region, self.staging, provider_id)?.map(
                |bundle| OAuthCredential {
                    token: bundle.access_token,
                    account_id: bundle.account_id,
                },
            ),
        )
    }
}

/// provider 的上游形态(目录 preset **显式**声明;core 不按 host 猜 ——
/// 同样的 host 形态可能是不同产品线,猜错就是把订阅 token 发去 API Key
/// 端点)。
///
/// 2026-10-27(OpenAI ChatGPT 订阅):`Some(ChatgptResponses)` = 该 provider
/// 走 ChatGPT 订阅上游(`/backend-api/codex/responses`)。
pub(crate) fn provider_upstream_flavor(
    provider: &ModelProvider,
) -> Option<kaya_core::catalog::UpstreamFlavor> {
    provider
        .preset_id
        .as_deref()
        .map(str::trim)
        .filter(|preset| !preset.is_empty())
        .and_then(|preset| kaya_core::catalog::find(preset))
        .and_then(|entry| entry.upstream_flavor)
}

/// 该 provider 是否走 ChatGPT 订阅上游(目录 **显式** 声明的 upstream
/// flavor —— core 不按 host 猜)。
///
/// 单一事实源,两个派生判据都基于它:
///   - 缺账号身份 = 无凭据(装配层不装凭据 / 凭据就绪判定为 false);
///   - **禁止**作为 kaya 内置 Chat profile(kaya 自身说 Chat Completions,
///     ChatGPT backend 只说 Responses,且强制账号身份头)。
pub(crate) fn provider_is_chatgpt_flavor(provider: &ModelProvider) -> bool {
    provider_upstream_flavor(provider) == Some(kaya_core::catalog::UpstreamFlavor::ChatgptResponses)
}

/// oauth 凭据材料(access token + 可选的 ChatGPT 账号身份)。
///
/// 账号身份(2026-10-27,OpenAI ChatGPT 订阅)从 ID token 的
/// `https://api.openai.com/auth` claims 解析 —— 出站时写
/// `chatgpt-account-id` 头。**只进 Rust 内存** —— 不进 IPC / 日志 / 审计。
///
/// Debug 手写 redacted(绝不 derive):token 与 account_id 都是 secret 级
/// 材料,任何 `{:?}` 输出不得含本体(同 `provider_auth::ResolvedBearer`)。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct OAuthCredential {
    pub token: String,
    pub account_id: Option<String>,
}

impl std::fmt::Debug for OAuthCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthCredential")
            .field("token", &"<redacted>")
            .field(
                "account_id",
                &self.account_id.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// 按角色绑定全部地址（含路径、端口和停用切片）。凭据也参与摘要，避免跨
/// 进程交错写入或旧版客户端改密钥时，沿用另一把密钥的授权。摘要只存钥匙串。
fn endpoint_binding(provider: &ModelProvider, key: &str) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let endpoints = serde_json::to_vec(&(
        &provider.id,
        &provider.preset_id,
        provider.chat.as_ref().map(|p| &p.base_url),
        provider.openai.as_ref().map(|p| (&p.base_url, &p.wire)),
        provider.anthropic.as_ref().map(|p| (&p.base_url, &p.wire)),
    ))
    .map_err(|_| "model_provider_configuration_changed")?;
    let digest = Sha256::new()
        .chain_update(endpoints)
        .chain_update(key.as_bytes())
        .finalize();
    Ok(format!("{digest:x}"))
}

/// 检查参与 `endpoint_binding` 摘要的字段是否发生变化。
fn endpoint_binding_inputs_changed(old: &ModelProvider, next: &ModelProvider) -> bool {
    old.preset_id != next.preset_id
        || old.chat.as_ref().map(|p| &p.base_url) != next.chat.as_ref().map(|p| &p.base_url)
        || old.openai.as_ref().map(|p| (&p.base_url, &p.wire))
            != next.openai.as_ref().map(|p| (&p.base_url, &p.wire))
        || old.anthropic.as_ref().map(|p| (&p.base_url, &p.wire))
            != next.anthropic.as_ref().map(|p| (&p.base_url, &p.wire))
}

/// 为缺少 `endpoint_v1` 绑定的存量 API Key 供应商一次性回填绑定摘要。
/// 已存在绑定或处于 `credential_pending` 状态的供应商不会被覆盖。
pub(crate) fn backfill_legacy_endpoint_bindings(
    providers: &[ModelProvider],
    is_pending: impl Fn(&str) -> bool,
    keys: &mut dyn KeyStore,
) -> Result<usize, String> {
    let Some(vault) = keys.provider_vault() else {
        return Ok(0);
    };
    let mut by_id = std::collections::HashMap::new();
    let mut ids = Vec::new();
    for provider in providers {
        if provider_auth_kind(provider) == "oauth"
            || !is_valid_provider_id(&provider.id)
            || is_pending(&provider.id)
        {
            continue;
        }
        if by_id.insert(provider.id.as_str(), provider).is_none() {
            ids.push(provider.id.clone());
        }
    }
    vault.backfill_missing_bindings(&ids, |id, key| {
        let provider = by_id
            .get(id)
            .copied()
            .ok_or_else(|| "model_provider_configuration_changed".to_string())?;
        endpoint_binding(provider, key)
    })
}

/// 调用方须已持有 `STORE_LOCK`。
fn backfill_legacy_endpoint_bindings_locked(
    store_path: &Path,
    keys: &mut dyn KeyStore,
) -> Result<usize, String> {
    if keys.provider_vault().is_none() {
        return Ok(0);
    }
    let store = read_store(store_path)?;
    if store.get("version").and_then(|v| v.as_u64()) != Some(2) {
        return Ok(0);
    }
    let providers = providers_of(&store)?;
    backfill_legacy_endpoint_bindings(&providers, |id| credential_pending(&store, id), keys)
}

fn backfill_endpoint_bindings_note(result: Result<usize, String>) -> Option<LogNote> {
    match result {
        Ok(0) => None,
        Ok(bound) => Some(LogNote::info(serde_json::json!({
            "event": "model_library_endpoint_binding_backfilled",
            "bound": bound,
        }))),
        Err(error) => Some(LogNote::warn(serde_json::json!({
            "event": "model_library_endpoint_binding_backfill_failed",
            "error": error,
        }))),
    }
}

/// 锁外入口（如网关快照重建前）：在 `STORE_LOCK` 内读取当前库并回填缺失的端点绑定。
pub(crate) fn backfill_legacy_endpoint_bindings_for_store(
    store_path: &Path,
    keys: &mut dyn KeyStore,
) -> Result<usize, String> {
    if keys.provider_vault().is_none() {
        return Ok(0);
    }
    let _guard = STORE_LOCK.lock();
    backfill_legacy_endpoint_bindings_locked(store_path, keys)
}

/// key 名 `llm_api_key_<id>`:命中 secret_tauri 的 `llm_api_key_` 前缀
/// 放行规则,`p_`/`m_`+8hex 天然落在 `^[a-z0-9_]{1,64}$` 字符集内。
/// `pub(crate)`:agent_model_sync / model_usage 按 provider id 取同名
/// keychain key(v1 迁移把老 `m_` 键搬到 `p_` 键)。
pub(crate) fn api_key_name(id: &str) -> String {
    format!("llm_api_key_{id}")
}

// ---------------------------------------------------------------------------
// 库文件读写(version 守卫 / 损坏护栏 / 未知键保留,模式同 agent_providers)
// ---------------------------------------------------------------------------

/// 锁外读库的 async 薄壳(resolve_bearer 与 provider_oauth_start 共用;
/// review round-1 M-4):store_path 解析 + spawn_blocking + read_store +
/// providers_of。不经 STORE_LOCK(库文件走原子写,无锁读最坏读到旧的完整
/// 版本,下一跳自愈)。
pub(crate) async fn read_providers_async() -> Result<Vec<ModelProvider>, String> {
    let store_path = store_path()?;
    tauri::async_runtime::spawn_blocking(move || {
        let store = read_store(&store_path)?;
        providers_of(&store)
    })
    .await
    .map_err(|e| format!("model library read join: {e}"))?
}

/// `pub(crate)`(Phase 3 Task 3,仅可见性):provider_auth 的 resolver 薄壳
/// 读库复用 —— 它与 `load_library` 同源,只是不做 version 守卫(resolver
/// 读路径 fail-closed 于 provider 缺席,不经 STORE_LOCK)。
pub(crate) fn read_store(
    path: &Path,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    read_store_with_permissions(path, true)
}

fn read_store_with_permissions(
    path: &Path,
    tighten: bool,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => {
            if tighten {
                crate::agent_config::tighten_permissions(path);
            }
            Ok(serde_json::Map::new())
        }
        Ok(text) => {
            if tighten {
                crate::agent_config::tighten_permissions(path);
            }
            serde_json::from_str::<serde_json::Value>(&text)
                .map_err(|e| format!("parse {}: {e}", path.display()))
                .and_then(|v| {
                    v.as_object()
                        .cloned()
                        .ok_or_else(|| format!("{}: root is not an object", path.display()))
                })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::Map::new()),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

/// version 守卫:== 1(v1 entries 库)与 == 2(v2 providers 库,
/// 2026-10-16 model-provider-hierarchy Task 5)正常;> 2 是更新版本写的库
///(降级共享 ~/.kaya/ 场景),拒绝读写(当空库/重建等于清库);无 version
/// 却带 entries 键 = 手改损坏或外来文件,拒绝(同 agent_providers
/// 2026-09-08 review 护栏)。
/// 注意:v1 读路径(`entries_of`)对 v2 文件读不出 entries —— 按空库
/// 返回;providers 消费面在 Task 6 接线。
/// `pub(crate)`(2026-09-20):agent_model_sync::bound_model_display 的
/// watcher 状态行模型兜底只读复用。
pub(crate) fn load_library(
    path: &Path,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    validate_library_version(path, read_store(path)?)
}

fn validate_library_version(
    path: &Path,
    map: serde_json::Map<String, serde_json::Value>,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    match map.get("version").and_then(|v| v.as_u64()) {
        Some(1) | Some(2) => Ok(map),
        Some(v) => Err(format!(
            "unsupported store version {v} in {} (written by a newer kaya; refusing to migrate)",
            path.display()
        )),
        None => {
            if map.contains_key("entries") {
                return Err(format!(
                    "{}: no version but an entries key exists; refusing to rewrite (corrupt or foreign store)",
                    path.display()
                ));
            }
            Ok(map)
        }
    }
}

/// entries 键存在但**整体形状**损坏(不是数组,手改/半截写入)必须报错
/// —— 静默当空库会让下一次 upsert/delete 把盘上其余条目全部丢掉。键不
/// 存在 = 空库。
///
/// 数组内**逐条容错**(2026-10-07):单条反序列化失败(如手改删掉 `name`
/// 或 `chat.thinking`)不再让整库报 "corrupt entries key" —— 否则 list /
/// upsert / delete 全部失败,UI 没有修复路径。坏条目不进返回列表,由
/// `entries_shape_warning` 上报(编排层记 warn 级 app_log),原始 JSON 在
/// 写回时由 [`persist`] 逐字保留(不因后续 upsert/delete 静默丢用户数据)。
/// `pub(crate)`(2026-09-20):同 load_library,供模型兜底只读复用。
pub(crate) fn entries_of(
    store: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<ModelEntry>, String> {
    match store.get("entries") {
        None => Ok(Vec::new()),
        Some(serde_json::Value::Array(items)) => Ok(items
            .iter()
            .filter_map(|v| serde_json::from_value::<ModelEntry>(v.clone()).ok())
            .collect()),
        Some(_) => Err("corrupt entries key in model library: entries is not an array".to_string()),
    }
}

/// 无法反序列化为 `ModelEntry` 的原始条目值(写回时逐字保留的依据)。
/// 只在 entries 是数组时有意义;非数组由 `entries_of` 报错,不会走到这里。
fn bad_entry_values(store: &serde_json::Map<String, serde_json::Value>) -> Vec<serde_json::Value> {
    match store.get("entries") {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter(|v| serde_json::from_value::<ModelEntry>((*v).clone()).is_err())
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

/// entries 里有坏条目时的说明,供编排层记 warn 级 app_log(tag "models");
/// 全部健康或键不存在 → `None`。坏条目按能解析出的 `id` 指认(解析不出
/// id 的按下标),对齐 `bindings_shape_warning` 的「只丢/只报非法项」先例。
pub(crate) fn entries_shape_warning(
    store: &serde_json::Map<String, serde_json::Value>,
) -> Option<String> {
    let serde_json::Value::Array(items) = store.get("entries")? else {
        return None;
    };
    let bad: Vec<String> = items
        .iter()
        .enumerate()
        .filter(|(_, v)| serde_json::from_value::<ModelEntry>((*v).clone()).is_err())
        .map(|(i, v)| {
            v.get("id")
                .and_then(|id| id.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| format!("#{i}"))
        })
        .collect();
    (!bad.is_empty()).then(|| {
        format!(
            "entries has {} corrupt item(s) {bad:?}; skipped on read, preserved verbatim on write",
            bad.len()
        )
    })
}

fn persist(
    path: &Path,
    store: &serde_json::Map<String, serde_json::Value>,
    entries: &[ModelEntry],
) -> Result<(), String> {
    let mut store = store.clone();
    store.insert("version".into(), serde_json::Value::from(1));
    let mut out: Vec<serde_json::Value> =
        match serde_json::to_value(entries).map_err(|e| format!("serialize: {e}"))? {
            serde_json::Value::Array(items) => items,
            // Vec 序列化恒为数组,不可达;不用 unwrap 之外的静默兜底。
            other => unreachable!("Vec<ModelEntry> 序列化必须是数组,得到 {other:?}"),
        };
    // 2026-10-07 逐条容错的写侧:坏条目(读不进 ModelEntry 的原始 JSON)
    // 逐字保留在数组尾部 —— upsert/delete 不得静默丢用户数据。位置移到
    // 尾部是刻意的:好条目的相对顺序不变,坏条目集中可审。
    out.extend(bad_entry_values(&store));
    store.insert("entries".into(), serde_json::Value::Array(out));
    write_store(path, &store)
}

/// 模型库写入版本号：每次写盘 / 凭据事务 / 删除 provider 前后单调递增，
/// 供远程 BYOK 缓存命中复核与首次 HTTP 请求前版本票据校验使用（#12）。
static LIBRARY_CONFIG_VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn library_config_version() -> u64 {
    LIBRARY_CONFIG_VERSION.load(std::sync::atomic::Ordering::SeqCst)
}

/// `model-library.json` 文件元数据指纹，用于捕获不经 Kaya `write_store` 的外部手改/替换/删除。
#[derive(Clone, Debug, PartialEq, Eq)]
enum LibraryFileFingerprint {
    Missing,
    #[cfg(unix)]
    Present {
        dev: u64,
        ino: u64,
        len: u64,
        mtime_sec: i64,
        mtime_nsec: i64,
    },
    #[cfg(windows)]
    Present {
        /// 由 `kaya_core::usage_stats::event_file_id` 返回的 `volume_serial:file_index`。
        file_id: String,
        len: u64,
        mtime: Option<std::time::SystemTime>,
    },
    #[cfg(not(any(unix, windows)))]
    Present {
        len: u64,
        mtime: Option<std::time::SystemTime>,
    },
}

fn read_library_file_fingerprint(path: &Path) -> Option<LibraryFileFingerprint> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match std::fs::metadata(path) {
            Ok(meta) => Some(LibraryFileFingerprint::Present {
                dev: meta.dev(),
                ino: meta.ino(),
                len: meta.len(),
                mtime_sec: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Some(LibraryFileFingerprint::Missing)
            }
            Err(_) => None,
        }
    }
    #[cfg(windows)]
    {
        match std::fs::File::open(path) {
            Ok(file) => {
                let file_id = kaya_core::usage_stats::event_file_id(&file).ok()?;
                let meta = file.metadata().ok()?;
                Some(LibraryFileFingerprint::Present {
                    file_id,
                    len: meta.len(),
                    mtime: meta.modified().ok(),
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Some(LibraryFileFingerprint::Missing)
            }
            Err(_) => None,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        match std::fs::metadata(path) {
            Ok(meta) => Some(LibraryFileFingerprint::Present {
                len: meta.len(),
                mtime: meta.modified().ok(),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Some(LibraryFileFingerprint::Missing)
            }
            Err(_) => None,
        }
    }
}

/// 跨进程模型库版本票据：同时绑定同路径进程内原子版本（避免测试多临时库并发串扰）、
/// 跨进程 `GateEpochTicket`（零 I/O 原子读）以及 `model-library.json` 元数据指纹。
///
/// 任一维度捕获失败即 fail-closed（`is_current()` 恒 false）。
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct LibraryVersionTicket {
    store_path: PathBuf,
    path_counter: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    in_process_version: u64,
    gate_ticket: Option<kaya_core::coordination::work_store::gate_epoch::GateEpochTicket>,
    file_fingerprint: Option<LibraryFileFingerprint>,
}

fn canonical_library_key(store_path: &Path) -> Option<PathBuf> {
    let parent = store_path.parent()?;
    let canonical_parent = parent.canonicalize().ok()?;
    let file_name = store_path.file_name()?;
    Some(canonical_parent.join(file_name))
}

/// 按规范化 `store_path` 弱缓存进程内原子版本号：
/// - 只要该路径上仍有存活票据，`write_store` 就对其前后双递增；
/// - 全部票据 drop 后自动清理条目，不跨不同临时目录串扰并发测试。
fn library_path_versions() -> &'static parking_lot::Mutex<
    std::collections::HashMap<PathBuf, std::sync::Weak<std::sync::atomic::AtomicU64>>,
> {
    static VERSIONS: std::sync::OnceLock<
        parking_lot::Mutex<
            std::collections::HashMap<PathBuf, std::sync::Weak<std::sync::atomic::AtomicU64>>,
        >,
    > = std::sync::OnceLock::new();
    VERSIONS.get_or_init(Default::default)
}

fn get_or_create_library_path_counter(
    canonical_key: &Path,
) -> std::sync::Arc<std::sync::atomic::AtomicU64> {
    let mut map = library_path_versions().lock();
    map.retain(|_, weak| weak.strong_count() > 0);
    if let Some(existing) = map.get(canonical_key).and_then(std::sync::Weak::upgrade) {
        return existing;
    }
    let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    map.insert(
        canonical_key.to_path_buf(),
        std::sync::Arc::downgrade(&counter),
    );
    counter
}

fn bump_library_path_counter(store_path: &Path) {
    let Some(key) = canonical_library_key(store_path) else {
        return;
    };
    let counter = {
        let mut map = library_path_versions().lock();
        map.retain(|_, weak| weak.strong_count() > 0);
        map.get(&key).and_then(std::sync::Weak::upgrade)
    };
    if let Some(counter) = counter {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl LibraryVersionTicket {
    fn invalid(store_path: PathBuf) -> Self {
        Self {
            store_path,
            path_counter: None,
            in_process_version: 0,
            gate_ticket: None,
            file_fingerprint: None,
        }
    }

    /// 包括外部编辑的完整核验只在阻塞准备阶段执行。
    pub(crate) fn is_current(&self) -> bool {
        self.is_version_current()
            && self.file_fingerprint.as_ref().is_some_and(|expected| {
                read_library_file_fingerprint(&self.store_path).as_ref() == Some(expected)
            })
    }

    pub(crate) fn is_version_current(&self) -> bool {
        self.path_counter.as_ref().is_some_and(|counter| {
            counter.load(std::sync::atomic::Ordering::SeqCst) == self.in_process_version
        }) && self
            .gate_ticket
            .as_ref()
            .is_some_and(|ticket| ticket.is_current())
            && self.file_fingerprint.is_some()
    }

    pub(crate) fn try_with_current<T>(&self, step: impl FnOnce() -> T) -> Option<T> {
        self.gate_ticket
            .as_ref()?
            .try_with_current(|| self.is_version_current().then(step))
            .flatten()
    }

    #[cfg(test)]
    fn in_process_version_unchanged(&self) -> bool {
        self.path_counter
            .as_ref()
            .is_some_and(|c| c.load(std::sync::atomic::Ordering::SeqCst) == self.in_process_version)
    }
}

/// 在指定模型库路径上捕获跨进程版本票据（共享控制锁内一致读取 `GateEpochTicket` 与文件指纹，
/// 与并发读端共享、与写端保存互斥）。
#[allow(dead_code)]
pub(crate) fn capture_library_version_ticket_at(store_path: &Path) -> LibraryVersionTicket {
    let captured = with_library_control_read(store_path, |epoch, control| {
        let key = canonical_library_key(store_path)
            .ok_or_else(|| "model_catalog_unavailable".to_owned())?;
        let path_counter = get_or_create_library_path_counter(&key);
        let in_process_version = path_counter.load(std::sync::atomic::Ordering::SeqCst);
        let gate_ticket = epoch
            .ticket_shared(control)
            .map_err(|_| "model_catalog_unavailable".to_owned())?;
        let file_fingerprint = read_library_file_fingerprint(store_path);
        Ok((
            path_counter,
            in_process_version,
            gate_ticket,
            file_fingerprint,
        ))
    });
    match captured {
        Ok((path_counter, in_process_version, gate_ticket, file_fingerprint))
            if path_counter.load(std::sync::atomic::Ordering::SeqCst) == in_process_version =>
        {
            LibraryVersionTicket {
                store_path: store_path.to_path_buf(),
                path_counter: Some(path_counter),
                in_process_version,
                gate_ticket: Some(gate_ticket),
                file_fingerprint,
            }
        }
        _ => LibraryVersionTicket::invalid(store_path.to_path_buf()),
    }
}

/// 在默认模型库路径（`~/.kaya/model-library.json`）上捕获跨进程版本票据。
#[allow(dead_code)]
pub(crate) fn capture_library_version_ticket() -> LibraryVersionTicket {
    match store_path() {
        Ok(path) => capture_library_version_ticket_at(&path),
        Err(_) => LibraryVersionTicket::invalid(PathBuf::new()),
    }
}

/// 仅测试：通过独立 `GateEpoch` 映射模拟跨进程写入递增，不触碰进程内 `LIBRARY_CONFIG_VERSION`。
#[cfg(test)]
pub(crate) fn bump_library_gate_epoch_cross_process_for_test(
    store_path: &Path,
) -> Result<(), String> {
    let epoch =
        kaya_core::coordination::work_store::gate_epoch::GateEpoch::for_control_path(store_path)
            .map_err(|_| "model_catalog_unavailable".to_owned())?;
    let _control = epoch
        .lock_control()
        .map_err(|_| "model_catalog_unavailable".to_owned())?;
    epoch.bump();
    Ok(())
}

struct LibraryConfigVersionGuard {
    store_path: PathBuf,
}

impl LibraryConfigVersionGuard {
    fn begin(store_path: &Path) -> Self {
        LIBRARY_CONFIG_VERSION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        bump_library_path_counter(store_path);
        Self {
            store_path: store_path.to_path_buf(),
        }
    }
}

impl Drop for LibraryConfigVersionGuard {
    fn drop(&mut self) {
        LIBRARY_CONFIG_VERSION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        bump_library_path_counter(&self.store_path);
    }
}

fn write_store(
    path: &Path,
    store: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let text = serde_json::to_string_pretty(&serde_json::Value::Object(store.clone()))
        .map_err(|e| format!("serialize: {e}"))?;
    with_library_control(path, |epoch, _control| {
        let _version_guard = LibraryConfigVersionGuard::begin(path);
        struct FinishSave<'a>(&'a kaya_core::coordination::work_store::gate_epoch::GateEpoch);
        impl Drop for FinishSave<'_> {
            fn drop(&mut self) {
                self.0.bump();
            }
        }
        // 覆盖备份、临时写、sync及rename；失败/unwind也先撤票，再释放原控制锁。
        epoch.bump();
        let _finish = FinishSave(epoch.as_ref());
        crate::agent_config::write_with_backup(path, &text)
    })
}

fn library_control_source_and_epoch(
    path: &Path,
) -> Result<
    (
        std::sync::Arc<parking_lot::RwLock<()>>,
        std::sync::Arc<kaya_core::coordination::work_store::gate_epoch::GateEpoch>,
    ),
    String,
> {
    let parent = path
        .parent()
        .ok_or_else(|| "model_catalog_unavailable".to_owned())?;
    std::fs::create_dir_all(parent).map_err(|_| "model_catalog_unavailable".to_owned())?;
    let key = parent
        .canonicalize()
        .map_err(|_| "model_catalog_unavailable".to_owned())?
        .join(
            path.file_name()
                .ok_or_else(|| "model_catalog_unavailable".to_owned())?,
        );
    type SourceLock = parking_lot::RwLock<()>;
    static SOURCES: std::sync::OnceLock<
        parking_lot::Mutex<std::collections::HashMap<PathBuf, std::sync::Weak<SourceLock>>>,
    > = std::sync::OnceLock::new();
    let source = {
        let mut sources = SOURCES.get_or_init(Default::default).lock();
        sources.retain(|_, source| source.strong_count() > 0);
        if let Some(source) = sources.get(&key).and_then(std::sync::Weak::upgrade) {
            source
        } else {
            let source = std::sync::Arc::new(SourceLock::new(()));
            sources.insert(key.clone(), std::sync::Arc::downgrade(&source));
            source
        }
    };
    type EpochCache = std::collections::HashMap<
        PathBuf,
        std::sync::Weak<kaya_core::coordination::work_store::gate_epoch::GateEpoch>,
    >;
    static EPOCHS: std::sync::OnceLock<parking_lot::Mutex<EpochCache>> = std::sync::OnceLock::new();
    let cached_epoch = {
        let mut cache = EPOCHS.get_or_init(Default::default).lock();
        cache.retain(|_, weak| weak.strong_count() > 0);
        cache.get(&key).and_then(std::sync::Weak::upgrade)
    };
    let epoch = match cached_epoch {
        Some(existing) => existing,
        None => {
            let opened =
                kaya_core::coordination::work_store::gate_epoch::GateEpoch::for_control_path(&key)
                    .map_err(|_| "model_catalog_unavailable".to_owned())?;
            let mut cache = EPOCHS.get_or_init(Default::default).lock();
            cache.retain(|_, weak| weak.strong_count() > 0);
            if let Some(existing) = cache.get(&key).and_then(std::sync::Weak::upgrade) {
                existing
            } else {
                cache.insert(key, std::sync::Arc::downgrade(&opened));
                opened
            }
        }
    };
    Ok((source, epoch))
}

/// 保存等写路径使用的独占控制锁短临界区；不覆盖整轮 STORE_LOCK 读改写，也不嵌套调用。
pub(crate) fn with_library_control<T>(
    path: &Path,
    save: impl FnOnce(
        &std::sync::Arc<kaya_core::coordination::work_store::gate_epoch::GateEpoch>,
        &kaya_core::coordination::work_store::gate_epoch::GateEpochControlLock<'_>,
    ) -> Result<T, String>,
) -> Result<T, String> {
    let (source, epoch) = library_control_source_and_epoch(path)?;
    let _source = source
        .try_write_for(std::time::Duration::from_secs(2))
        .ok_or_else(|| "model_catalog_unavailable".to_owned())?;
    let control = epoch
        .lock_control()
        .map_err(|_| "model_catalog_unavailable".to_owned())?;
    save(&epoch, &control)
}

/// 票据捕获与能力快照等只读路径使用的共享控制锁短临界区：与并发读端共享，与写端保存互斥。
pub(crate) fn with_library_control_read<T>(
    path: &Path,
    read: impl FnOnce(
        &std::sync::Arc<kaya_core::coordination::work_store::gate_epoch::GateEpoch>,
        &kaya_core::coordination::work_store::gate_epoch::GateEpochSharedLock<'_>,
    ) -> Result<T, String>,
) -> Result<T, String> {
    let (source, epoch) = library_control_source_and_epoch(path)?;
    let _source = source
        .try_read_for(std::time::Duration::from_secs(2))
        .ok_or_else(|| "model_catalog_unavailable".to_owned())?;
    let control = epoch
        .lock_control_shared()
        .map_err(|_| "model_catalog_unavailable".to_owned())?;
    read(&epoch, &control)
}

/// 读-改-写临界区锁(同 agent_providers::STORE_LOCK 语义):进程内串行,
/// 不防跨进程并发写,有 .bak 兜底。
static STORE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

// 只记 provider id,不落 key/端点。跨 JSON 与 keychain 的写入中断时,
// 重启后仍拒绝出站读取,直到显式重存 key 或清 key 成功。
const CREDENTIAL_PENDING_KEY: &str = "credential_pending";

fn credential_pending(store: &serde_json::Map<String, serde_json::Value>, id: &str) -> bool {
    match store.get(CREDENTIAL_PENDING_KEY) {
        None => false,
        Some(serde_json::Value::Object(ids)) => ids.contains_key(id),
        Some(_) => true, // 损坏的事务标记也不得被当作已提交。
    }
}

fn set_credential_pending(
    store: &mut serde_json::Map<String, serde_json::Value>,
    id: &str,
    pending: bool,
) -> Result<(), String> {
    let ids = store
        .entry(CREDENTIAL_PENDING_KEY)
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or_else(|| "model_provider_configuration_changed".to_string())?;
    if pending {
        ids.insert(id.to_string(), serde_json::Value::Bool(true));
    } else {
        ids.remove(id);
        if ids.is_empty() {
            store.remove(CREDENTIAL_PENDING_KEY);
        }
    }
    Ok(())
}

/// 锁外调用:校验快照与取凭据必须持同一 STORE_LOCK,不能将新 key 配给旧端点。
/// mutate/sync 已持锁的内部调用使用 get_for_provider_locked，避免递归取锁。
pub(crate) fn read_credential_for_current_provider<T>(
    path: &Path,
    expected: &ModelProvider,
    read: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let _guard = STORE_LOCK.lock();
    let store = load_library(path)?;
    if credential_pending(&store, &expected.id) {
        return Err(format!(
            "model_provider_credential_update_incomplete:{}",
            clamp_sentinel_payload(&expected.id)
        ));
    }
    let current = providers_of(&store)?
        .into_iter()
        .find(|p| p.id == expected.id);
    if current
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|_| "model_provider_configuration_changed".to_string())?
        != Some(
            serde_json::to_value(expected)
                .map_err(|_| "model_provider_configuration_changed".to_string())?,
        )
    {
        return Err(format!(
            "model_provider_configuration_changed:{}",
            clamp_sentinel_payload(&expected.id)
        ));
    }
    read()
}

/// 前端按 provider id 回填 key 的只读入口,仍需经过与 HTTP 准备相同的
/// pending/快照闸。未知 id 返回空,绝不退回读取孤儿 key。
pub(crate) fn read_credential_for_provider_id(
    path: &Path,
    id: &str,
    read: impl FnOnce(&ModelProvider) -> Result<Option<String>, String>,
) -> Result<Option<String>, String> {
    let Some(provider) = read_providers(path)?.into_iter().find(|p| p.id == id) else {
        return Ok(None);
    };
    read_credential_for_current_provider(path, &provider, || read(&provider))
}

// ---------------------------------------------------------------------------
// bindings:顶层 agent_id → `Binding` 的绑定记录(agent 绑定 spec §3.1;
// v2 分层形态,见 `Binding` 文档 —— v1 历史形态为 agent_id → entry_id)
// ---------------------------------------------------------------------------

const BINDINGS_KEY: &str = "bindings";

/// 一条绑定的完整记录(模型网关 §17.2,2026-10-14;2026-10-16
/// model-provider-hierarchy Task 6 起 v2 化):绑定目标 +
/// `via_gateway`(该 agent 是否经网关路由的 per-agent 开关)。
/// `via_gateway: None` = 未回填的绑定(待 `agent_model_sync::backfill_via_gateway`
/// 一次性回填),语义上按「不走网关」处理(fail-closed 到不打扰用户既有形态)。
///
/// 两种载体形状(见 `binding_pair`):
/// - 新形状(`legacy == false`):`{provider_id, model_id, via_gateway?, …}`,
///   `provider_id` 是 `p_`+8hex,`model_id` 为 `Some`;
/// - legacy 载体(`legacy == true`):盘上仍是 v1 形状(裸字符串 /
///   `{entry_id, …}`)的迁移残留 —— Task 5 迁移没能改写的绑定(未知 agent /
/// 悬空 / 无协议模型)原样保留成这种载体,`provider_id` 字段装的是老 entry
///   id(`m_`…),`model_id` 恒 None;消费方凡按 provider 语义使用本字段
///   必须先排除 legacy 载体。Task 8 重写 adopt 后不再有新写入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Binding {
    pub provider_id: String,
    pub model_id: Option<String>,
    pub via_gateway: Option<bool>,
    /// 2026-10-15 发版 review round-3(严重):「kaya 当前是否管理着该
    /// agent 的配置」标志 —— apply 网关形态成功置 true,kaya 自己撤除
    /// (停网关 / 退出写回 / 无 key Revoke)置 false。漂移裁决靠它切开
    /// 「kaya 撤的」(期望态收敛时接回)与「用户主动取消」(via 落 false)
    /// —— 文件层面两者都是「无 kaya 标记」,没有这个标志时 kaya 自己的
    /// 撤除会被误判成用户取消,重启 / 关开往返后 agent 静默断连。
    /// 存量 binding 缺省 None 视同 false(接回自愈;真正的用户取消在
    /// apply 后 flag=true,下次删除仍判 Revoked)。
    pub kaya_managed: Option<bool>,
    /// 2026-10-19(全量模型目录 Task 2):per-agent「只显示绑定模型」开关
    /// (`only_bound_model`)。true 时 agent picker / catalog 只写绑定模型
    /// 一行;false(缺省)写全量候选。纯 UX 规模控制(网关仍接受其它
    /// `kaya/` 别名,不是安全边界)。只在网关形态有意义;未落盘的老
    /// binding 读出为 false。
    pub only_bound_model: bool,
    /// 2026-10-19(全量模型目录 Task 13):codex 专属「全局接管」开关
    /// (spec §7.4)。true 时网关形态除写 profile 外,还把 loopback + 占位
    /// token 形态写进官方 base `~/.codex/config.toml`(快照 `codex-base`
    /// 先行)—— 裸跑 codex(含 ChatGPT 桌面版拉起的会话)也走网关;
    /// 关闭 / Revoke / 停网关经 `codex_restore_base_if_needed` 恢复用户
    /// 原值。其它 agent 恒 false(`model_agent_unsupported` 拒写);
    /// 未落盘的老 binding 读出为 false。
    pub global_takeover: bool,
    /// true = 盘上仍是 v1 形状(裸字符串 / `{entry_id,…}`),写回时保持
    /// 老形状(「未经回填的存量记录一个字都不改」不变量,§17.2)。
    pub legacy: bool,
}

/// 解析一对 `bindings` 的值 —— 三种合法形状(§17.2 + Task 6 v2):
/// - 新形状对象:`{"provider_id": "p_…", "model_id": "…", "via_gateway": …}` —
///   `provider_id` 须是合法 provider id 形状(`is_valid_provider_id`),
///   `model_id` trim 后非空;
/// - 裸字符串(老 binding):trim 后是合法 v1 条目 id 形状(`is_valid_entry_id`),
///   `via_gateway` 待回填(`None`);
/// - 老对象:`{"entry_id": "m_…", "via_gateway": true|false}`,`via_gateway`
///   缺失 / null 视同待回填(`None`)。
/// 三种形状共用一个规则:`via_gateway` **类型不是 bool → 整对非法**
/// (写坏落的值不认,与「形状不对一律非法」同口径)。其余(非字符串非对象 /
/// 空白 / id 形状不对)一律非法。`bindings_detail_of` 与
/// `bindings_shape_warning` 共用这一个判定,免得「按什么丢弃」与「按什么
/// 告警」两处口径分叉。
fn binding_pair(value: &serde_json::Value) -> Option<Binding> {
    if let Some(id) = value.as_str() {
        return is_valid_entry_id(id.trim()).then(|| Binding {
            provider_id: id.trim().to_string(),
            model_id: None,
            via_gateway: None,
            kaya_managed: None,
            only_bound_model: false,
            global_takeover: false,
            legacy: true,
        });
    }
    let obj = value.as_object()?;
    let via_gateway = match obj.get("via_gateway") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Bool(b)) => Some(*b),
        // via_gateway 类型非法 → 整对丢弃(部分合法的猜测比丢弃更危险:
        // 猜错开关方向会改写用户 agent 的配置形态)。
        Some(_) => return None,
    };
    // kaya_managed 是内部收敛标志,类型非法只丢该字段(视同 None → 接回
    // 自愈方向),不像 via_gateway 整对丢弃 —— 它不承载用户意图。
    let kaya_managed = obj.get("kaya_managed").and_then(|v| v.as_bool());
    // 2026-10-19(Task 2):纯 UX 开关,缺省 / 类型非法一律按 false ——
    // 老绑定(没有该键)读出即默认形态,与 via_gateway 的整对丢弃口径
    // 刻意不同(猜错它只是 picker 行数不同,不影响配置形态)。
    let only_bound_model = obj
        .get("only_bound_model")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // 2026-10-19(Task 13):codex 全局接管开关 —— 缺省 / 类型非法一律按
    // false(与 only_bound_model 同口径:猜错它只是 base 配置写不写,猜对
    // via_gateway 方向那种「整对丢弃」口径不适用)。
    let global_takeover = obj
        .get("global_takeover")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if let Some(pid) = obj.get("provider_id") {
        let pid = pid.as_str()?.trim();
        if !is_valid_provider_id(pid) {
            return None;
        }
        let model_id = obj.get("model_id")?.as_str()?.trim();
        if model_id.is_empty() {
            return None;
        }
        return Some(Binding {
            provider_id: pid.to_string(),
            model_id: Some(model_id.to_string()),
            via_gateway,
            kaya_managed,
            only_bound_model,
            global_takeover,
            legacy: false,
        });
    }
    let id = obj.get("entry_id")?.as_str()?.trim();
    if !is_valid_entry_id(id) {
        return None;
    }
    Some(Binding {
        provider_id: id.to_string(),
        model_id: None,
        via_gateway,
        kaya_managed,
        only_bound_model,
        global_takeover,
        legacy: true,
    })
}

/// 库文件顶层 `bindings` 的完整只读视图(entry_id + via_gateway)。
/// **只丢非法的那一对**(2026-09-10 评审 M2):早先任一值非法就整表按空
/// (全有或全无),而 `set_binding` 落盘时用的是这份视图 —— 于是一条手改坏
/// 的记录会把**其余有效绑定**一起写掉,用户下次改库就静默丢了三个 agent 的
/// 绑定。现在非对象(整个键的形状就不对)仍按空处理,对象里的非法值逐条
/// 丢弃、保留合法项;降级事实由 `bindings_shape_warning` 上报,命令层记
/// app_log。
pub(crate) fn bindings_detail_of(
    store: &serde_json::Map<String, serde_json::Value>,
) -> BTreeMap<String, Binding> {
    let Some(obj) = store.get(BINDINGS_KEY).and_then(|v| v.as_object()) else {
        return BTreeMap::new();
    };
    obj.iter()
        .filter_map(|(agent_id, value)| binding_pair(value).map(|b| (agent_id.clone(), b)))
        .collect()
}

/// 库文件顶层 `bindings` 的只读视图(agent_id → 绑定目标 id)。**只丢非法的
/// 那一对**(2026-09-10 评审 M2,详见 `bindings_detail_of`)。
///
/// 「合法」含**形状校验**(2026-09-10 复审 n5:此前只判「非空字符串」,一条
/// 手改成 `"kimi"` / `"m_AB12CD34"` 的绑定会被当成合法事实读出来,随后读
/// 路径拿它去 un-apply 一个根本不存在的条目并静默清掉绑定)。
///
/// 2026-10-14(§17.2):bindings 值升格为对象后,本视图仍是「谁在用哪条」
/// 的 id 映射(日志 / overview / 陈旧判定的消费口径不变);要 via_gateway
/// 的调用方(sync / 回填)用 [`bindings_detail_of`]。
/// 2026-10-16(Task 6):新形状绑定的目标 id 是 provider id(`p_`…);
/// legacy 载体仍是老 entry id(`m_`…),调用方不区分时一律按「目标 id」
/// 处理(日志 / 悬空判定 / key 名推导都能正确落到对应 id 上)。
pub(crate) fn bindings_of(
    store: &serde_json::Map<String, serde_json::Value>,
) -> BTreeMap<String, String> {
    bindings_detail_of(store)
        .into_iter()
        .map(|(agent, b)| (agent, b.provider_id))
        .collect()
}

/// `bindings` 已降级(形状非法 / 有值非法)时的原因,供命令层记 app_log;
/// 形状健康或键不存在 → `None`。
pub(crate) fn bindings_shape_warning(
    store: &serde_json::Map<String, serde_json::Value>,
) -> Option<String> {
    let value = store.get(BINDINGS_KEY)?;
    let Some(obj) = value.as_object() else {
        return Some(format!("{BINDINGS_KEY} is not an object; ignored"));
    };
    let bad: Vec<&String> = obj
        .iter()
        .filter(|(_, v)| binding_pair(v).is_none())
        .map(|(k, _)| k)
        .collect();
    (!bad.is_empty()).then(|| {
        format!(
            "{BINDINGS_KEY} has malformed entry ids or via_gateway flags for {bad:?}; \
             those entries ignored"
        )
    })
}

/// 登记一条 **legacy 形状**绑定(v1 entry id),返回是否真的改动了(目标 id
/// 与 via_gateway 全同且形状健康 → false,不写盘)。
///
/// 2026-10-16(Task 8):生产写路径已全部消亡(adopt 重写后认领写的是
/// 新形状)—— 本函数只剩**测试 fixture** 用来构造 legacy 载体(存量库的
/// 老 binding 形状)。新绑定一律走 [`set_binding_v2`]。`None` 的
/// via_gateway 只留给「保持老 binding 待回填」的写路径。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn set_binding(
    store: &mut serde_json::Map<String, serde_json::Value>,
    agent_id: &str,
    entry_id: &str,
    via_gateway: Option<bool>,
) -> bool {
    let entry_id = entry_id.trim();
    let mut bindings = bindings_detail_of(store);
    // 2026-10-15 round-3:重绑**同一条目**连 kaya_managed 一起保留
    // (与 via_gateway 同口径,round-1 A1);换条目则重新从 None 收敛。
    let preserved_managed = bindings
        .get(agent_id)
        .filter(|b| b.legacy && b.provider_id == entry_id)
        .and_then(|b| b.kaya_managed);
    let unchanged = bindings.get(agent_id)
        == Some(&Binding {
            provider_id: entry_id.to_string(),
            model_id: None,
            via_gateway,
            kaya_managed: preserved_managed,
            only_bound_model: false,
            global_takeover: false,
            legacy: true,
        })
        && bindings_shape_warning(store).is_none();
    if unchanged {
        return false;
    }
    bindings.insert(
        agent_id.to_string(),
        Binding {
            provider_id: entry_id.to_string(),
            model_id: None,
            via_gateway,
            kaya_managed: preserved_managed,
            only_bound_model: false,
            global_takeover: false,
            legacy: true,
        },
    );
    write_bindings(store, bindings);
    true
}

/// 登记一条**新形状**绑定(provider + model,Task 6),返回是否真的改动了
/// (目标与 via_gateway 全同且形状健康 → false,不写盘)。
/// `via_gateway` 恒落定为新值(新绑定默认 true 由调用方 `bind_provider_locked`
/// 决策);重绑同一 provider+model 时 via / kaya_managed 都保留 ——
/// 2026-10-15 round-1 A1 / round-3 同口径:via=false 是用户显式退出网关,
/// 再点「使用」只是确认选择,不应静默把网关接回。
pub(crate) fn set_binding_v2(
    store: &mut serde_json::Map<String, serde_json::Value>,
    agent_id: &str,
    provider_id: &str,
    model_id: &str,
    via_gateway: bool,
) -> bool {
    let provider_id = provider_id.trim();
    let model_id = model_id.trim();
    let mut bindings = bindings_detail_of(store);
    let same_target = |b: &Binding| {
        !b.legacy && b.provider_id == provider_id && b.model_id.as_deref() == Some(model_id)
    };
    let preserved_managed = bindings
        .get(agent_id)
        .filter(|b| same_target(b))
        .and_then(|b| b.kaya_managed);
    // 2026-10-19(Task 2):重绑同一 provider+model 连 only_bound_model 一起
    // 保留(与 via_gateway / kaya_managed 同口径)—— 再点「使用」只是确认
    // 选择,不应把用户开的「只显示绑定模型」静默扳回 false。换目标按默认
    // false 收敛。
    let preserved_scope = bindings
        .get(agent_id)
        .filter(|b| same_target(b))
        .map(|b| b.only_bound_model)
        .unwrap_or(false);
    // 2026-10-19(Task 13):重绑同一 provider+model 连 global_takeover 一起
    // 保留(与 only_bound_model / via_gateway 同口径)。换目标按默认 false
    // 收敛 —— 新目标是一条全新的绑定关系。
    let preserved_takeover = bindings
        .get(agent_id)
        .filter(|b| same_target(b))
        .map(|b| b.global_takeover)
        .unwrap_or(false);
    let unchanged = bindings.get(agent_id)
        == Some(&Binding {
            provider_id: provider_id.to_string(),
            model_id: Some(model_id.to_string()),
            via_gateway: Some(via_gateway),
            kaya_managed: preserved_managed,
            only_bound_model: preserved_scope,
            global_takeover: preserved_takeover,
            legacy: false,
        })
        && bindings_shape_warning(store).is_none();
    if unchanged {
        return false;
    }
    bindings.insert(
        agent_id.to_string(),
        Binding {
            provider_id: provider_id.to_string(),
            model_id: Some(model_id.to_string()),
            via_gateway: Some(via_gateway),
            kaya_managed: preserved_managed,
            only_bound_model: preserved_scope,
            global_takeover: preserved_takeover,
            legacy: false,
        },
    );
    write_bindings(store, bindings);
    true
}

/// 只更新一条既有绑定的 `kaya_managed`(sync 收敛写路径:apply 成功 →
/// true,kaya 撤除 → false;语义见 `Binding::kaya_managed`),返回是否真的
/// 改动了。绑定不存在 → false(绝不凭空造绑定)。
pub(crate) fn set_kaya_managed(
    store: &mut serde_json::Map<String, serde_json::Value>,
    agent_id: &str,
    kaya_managed: bool,
) -> bool {
    let mut bindings = bindings_detail_of(store);
    let Some(binding) = bindings.get_mut(agent_id) else {
        return false;
    };
    // via 未落定的存量老 binding:managed 是惰性值(只在 via=true 的网关
    // 形态裁决里有语义),且 write_bindings 对它保持裸字符串不落地 ——
    // 置了也读不回,直接不置(否则每轮 sync 都报 bindings_changed 重写
    // 一份字节不变的库文件)。
    if binding.via_gateway.is_none() {
        return false;
    }
    if binding.kaya_managed == Some(kaya_managed) && bindings_shape_warning(store).is_none() {
        return false;
    }
    binding.kaya_managed = Some(kaya_managed);
    write_bindings(store, bindings);
    true
}

/// 只翻转一条既有绑定的 `via_gateway`(§17.3 的 per-agent 开关写路径与
/// §17.4 漂移裁决的「主动取消」落点),返回是否真的改动了。绑定不存在 →
/// false(没有绑定就没有开关可扳,绝不凭空造一条)。
pub(crate) fn set_via_gateway(
    store: &mut serde_json::Map<String, serde_json::Value>,
    agent_id: &str,
    via_gateway: bool,
) -> bool {
    let mut bindings = bindings_detail_of(store);
    let Some(binding) = bindings.get_mut(agent_id) else {
        return false;
    };
    if binding.via_gateway == Some(via_gateway) && bindings_shape_warning(store).is_none() {
        return false;
    }
    binding.via_gateway = Some(via_gateway);
    write_bindings(store, bindings);
    true
}

/// 只设置一条既有绑定的 `only_bound_model`(2026-10-19,全量模型目录
/// Task 2),返回是否真的改动了(值相同且形状健康 → false,不写盘)。
/// 只对新形状绑定有意义:legacy 载体的写回形状不带本键(调用方
/// `set_model_scope_locked` 已先拒),这里再兜一层 —— legacy 恒 false。
pub(crate) fn set_model_scope(
    store: &mut serde_json::Map<String, serde_json::Value>,
    agent_id: &str,
    only_bound_model: bool,
) -> bool {
    let mut bindings = bindings_detail_of(store);
    let Some(binding) = bindings.get_mut(agent_id) else {
        return false;
    };
    if binding.legacy {
        return false;
    }
    if binding.only_bound_model == only_bound_model && bindings_shape_warning(store).is_none() {
        return false;
    }
    binding.only_bound_model = only_bound_model;
    write_bindings(store, bindings);
    true
}

/// 只翻转一条既有 codex 绑定的 `global_takeover`(2026-10-19,全量模型
/// 目录 Task 13,spec §7.4 的「全局接管」开关写路径),返回是否真的改动
/// 了(值相同且形状健康 → false,不写盘)。与 `set_model_scope` 同口径:
/// 只对新形状绑定有意义(legacy 载体的写回形状不带本键,置了也读不回),
/// 绑定不存在 → false(绝不凭空造)。
pub(crate) fn set_global_takeover(
    store: &mut serde_json::Map<String, serde_json::Value>,
    agent_id: &str,
    enabled: bool,
) -> bool {
    let mut bindings = bindings_detail_of(store);
    let Some(binding) = bindings.get_mut(agent_id) else {
        return false;
    };
    if binding.legacy {
        return false;
    }
    if binding.global_takeover == enabled && bindings_shape_warning(store).is_none() {
        return false;
    }
    binding.global_takeover = enabled;
    write_bindings(store, bindings);
    true
}

/// 清掉一条绑定,返回是否真的改动了(本来就没有 → false)。
pub(crate) fn clear_binding(
    store: &mut serde_json::Map<String, serde_json::Value>,
    agent_id: &str,
) -> bool {
    let mut bindings = bindings_detail_of(store);
    let removed = bindings.remove(agent_id).is_some();
    if !removed && bindings_shape_warning(store).is_none() {
        return false;
    }
    // 形状非法时 bindings_detail_of 已回空 —— 顺带把这份不可用记录重建成合法形状
    // (自愈;下次读不会再降级)。
    write_bindings(store, bindings);
    true
}

fn write_bindings(
    store: &mut serde_json::Map<String, serde_json::Value>,
    bindings: BTreeMap<String, Binding>,
) {
    // n1:一条都不剩时**删掉键**而不是写 `{"bindings":{}}` —— 空对象对老版本 /
    // 排查脚本是「有绑定但全空」的噪音,删键才是「没有这回事」。
    if bindings.is_empty() {
        store.remove(BINDINGS_KEY);
        return;
    }
    store.insert(
        BINDINGS_KEY.into(),
        serde_json::Value::Object(
            bindings
                .into_iter()
                .map(|(k, b)| {
                    let value = if b.legacy {
                        match (b.via_gateway, b.kaya_managed) {
                            // legacy 载体:via_gateway 已落定(回填后)→
                            // 老对象形状;仍是 None(尚未回填的老 binding)→
                            // 保持裸字符串,未经回填的存量记录一个字都不改(§17.2)。
                            (Some(via), managed) => {
                                let mut o = serde_json::json!({
                                    "entry_id": b.provider_id,
                                    "via_gateway": via,
                                });
                                if let Some(m) = managed {
                                    o["kaya_managed"] = serde_json::Value::Bool(m);
                                }
                                o
                            }
                            // 2026-10-16 round-4 自审:via 未落定时 kaya_managed
                            // 一并压掉不落地 —— 该标志只在网关形态裁决(via=true
                            // 才走到)里有语义,via=None 下是惰性值;为它对未经
                            // 回填的存量记录改形状,违反上面「一个字都不改」。
                            (None, _) => serde_json::Value::String(b.provider_id),
                        }
                    } else {
                        // 新形状(Task 6):恒为对象;via_gateway / kaya_managed
                        // 缺省(None)不落盘(与 BindingV2 的 skip 序列化同口径)。
                        // 裸字符串是 legacy 专属形状,新绑定永不退化成它。
                        // 不变量:非 legacy 绑定的 model_id 恒为 Some ——
                        // binding_pair 拒绝构造缺 / 空 model_id 的新形状,
                        // set_binding_v2 是唯一写入口且恒写 Some;
                        // unwrap_or_default 只是类型层面的兜底,正常走不到空串。
                        debug_assert!(b.model_id.is_some(), "非 legacy 绑定的 model_id 恒为 Some");
                        let mut o = serde_json::json!({
                            "provider_id": b.provider_id,
                            "model_id": b.model_id.unwrap_or_default(),
                        });
                        if let Some(via) = b.via_gateway {
                            o["via_gateway"] = serde_json::Value::Bool(via);
                        }
                        if let Some(m) = b.kaya_managed {
                            o["kaya_managed"] = serde_json::Value::Bool(m);
                        }
                        // 2026-10-19(Task 2):false 不落盘(默认形态;与
                        // BindingV2 的 skip_serializing_if 同口径)。
                        if b.only_bound_model {
                            o["only_bound_model"] = serde_json::Value::Bool(true);
                        }
                        // 2026-10-19(Task 13):codex 全局接管开关,false 不
                        // 落盘(默认形态,同 only_bound_model 口径)。
                        if b.global_takeover {
                            o["global_takeover"] = serde_json::Value::Bool(true);
                        }
                        o
                    };
                    (k, value)
                })
                .collect(),
        ),
    );
}

/// 只更新库文件本身(bindings 等顶层键),不重写 providers —— 用于「登记 /
/// 清绑定」这类不碰供应商的落盘:避免把 provider 里 kaya 不认识的字段抹掉,
/// 也避免无谓地重排 providers。version 缺省补 2(2026-10-16 Task 6 起库文件
/// 恒为 v2;v1 文件在漏斗入口已被迁移,到不了这里)。
fn persist_store(
    path: &Path,
    store: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let mut store = store.clone();
    store
        .entry("version".to_string())
        .or_insert_with(|| serde_json::Value::from(2));
    write_store(path, &store)
}

// ---------------------------------------------------------------------------
// agent-providers.json 遗留格式解析(v2 直读 + v1 分桶,拷贝自
// agent_providers.rs::load_store —— 原模块 Task 4 才删,两处暂并存)
// ---------------------------------------------------------------------------

/// v2 provider 形状(仅迁移用;api_key 读后上收 keychain,不进 ModelEntry)。
#[derive(Deserialize)]
struct LegacyProvider {
    #[allow(dead_code)] // id 只用于 v1 合并的「先见者」语义,迁移后丢弃换新 m_ id
    id: String,
    name: String,
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    anthropic: Option<ProviderEndpoint>,
    #[serde(default)]
    openai: Option<ProviderEndpoint>,
}

/// v1 条目形状(仅迁移用)。
#[derive(Deserialize)]
struct LegacyV1Provider {
    #[allow(dead_code)]
    id: String,
    name: String,
    base_url: String,
    model: String,
    #[serde(default)]
    api_key: String,
}

/// v1 桶 → 协议端点;固定顺序保证合并时「先见者」确定。
const V1_BUCKETS: [(&str, &str); 3] = [
    ("claude-code", "anthropic"),
    ("kimi-code", "openai"),
    ("opencode", "openai"),
];

/// 解析遗留 agent-providers.json 为 v2 provider 列表;version > 2 / 无
/// version 无已知桶却带 providers 键(手改损坏或外来文件)一律报错,
/// 调用方据此放弃迁移且不动原文件。
fn load_legacy_providers(path: &Path) -> Result<Vec<LegacyProvider>, String> {
    let mut map = read_store(path)?;
    match map.get("version").and_then(|v| v.as_u64()) {
        Some(2) => {}
        Some(v) if v > 2 => {
            return Err(format!(
                "unsupported legacy store version {v} in {} (refusing to import)",
                path.display()
            ));
        }
        // 2026-09-10 评审 R11:1 与非数值/缺失一律按 v1 分桶处理 —— 与原
        // agent_providers::load_store 的 `_ => {}` 完全一致。早先写成
        // `Some(v) => Err`,会把 `{"version":1,"claude-code":[…]}` 这种
        // 文件永久拒掉(用户的 agent 配置再也迁移不过来)。
        _ => {
            // v1 分桶迁移(map 层),逻辑同 agent_providers.rs::load_store。
            let mut providers: Vec<LegacyProvider> = Vec::new();
            let mut found_v1_bucket = false;
            for (bucket, proto) in V1_BUCKETS {
                let Some(v) = map.remove(bucket) else {
                    continue;
                };
                found_v1_bucket = true;
                let Ok(items) = serde_json::from_value::<Vec<LegacyV1Provider>>(v) else {
                    continue; // 形状不符的桶内容丢弃
                };
                for item in items {
                    let endpoint = ProviderEndpoint {
                        base_url: item.base_url,
                        model: item.model,
                        wire: "chat".to_string(),
                        enabled: true,
                    };
                    // 跨桶 (base_url, model, api_key) 全同 → 合并成双端点
                    let hit = providers.iter_mut().find(|p| {
                        p.api_key == item.api_key
                            && [&p.anthropic, &p.openai].into_iter().flatten().any(|e| {
                                e.base_url == endpoint.base_url && e.model == endpoint.model
                            })
                    });
                    match hit {
                        Some(p) => {
                            if proto == "anthropic" {
                                p.anthropic = Some(endpoint);
                            } else {
                                p.openai = Some(endpoint);
                            }
                        }
                        None => {
                            let (anthropic, openai) = if proto == "anthropic" {
                                (Some(endpoint), None)
                            } else {
                                (None, Some(endpoint))
                            };
                            providers.push(LegacyProvider {
                                id: item.id,
                                name: item.name,
                                api_key: item.api_key,
                                anthropic,
                                openai,
                            });
                        }
                    }
                }
            }
            if !found_v1_bucket && map.contains_key("providers") {
                return Err(format!(
                    "{}: no version and no known v1 bucket, but a providers key exists; refusing to import (corrupt or foreign store)",
                    path.display()
                ));
            }
            if !found_v1_bucket {
                // 空文件/纯未知键 = 空库,合法导入(0 条)。
                return Ok(Vec::new());
            }
            return Ok(providers);
        }
    }
    match map.get("providers") {
        None => Ok(Vec::new()),
        Some(v) => serde_json::from_value::<Vec<LegacyProvider>>(v.clone())
            .map_err(|e| format!("corrupt providers key in legacy store: {e}")),
    }
}

// ---------------------------------------------------------------------------
// 迁移:agent-providers.json → model-library.json + keychain
// ---------------------------------------------------------------------------

/// 迁移结果说明,由命令包装层记 app_log(核心层不碰 HOME 下的日志目录,
/// 保持测试可注入、纯文件操作)。
pub struct MigrationNote {
    pub level: &'static str, // "info" | "error"(app_log validate_level 白名单内)
    pub message: String,
    library_written: bool,
}

/// 迁移成功后在库文件里留下的标记键:证明「legacy 内容已经进库」。
/// 有了它,rename 失败(或用户把 .migrated 拷回原名)也不会再次导入 ——
/// 否则下一次调用会按同一个 provider 再生成一批新 m_ id 的重复条目、
/// 重复写 keychain。
const LEGACY_IMPORTED_KEY: &str = "legacy_imported";

/// 把原文件改名到 `<name>.json.migrated`(同名已存在则覆盖 —— Windows 的
/// rename 不覆盖已存在目标,先删再 rename)。
fn rename_migrated(legacy_path: &Path) -> Result<PathBuf, String> {
    let migrated_path = legacy_path.with_extension("json.migrated");
    if migrated_path.exists() {
        std::fs::remove_file(&migrated_path)
            .map_err(|e| format!("remove {}: {e}", migrated_path.display()))?;
    }
    std::fs::rename(legacy_path, &migrated_path).map_err(|e| {
        format!(
            "rename {} -> {}: {e}",
            legacy_path.display(),
            migrated_path.display()
        )
    })?;
    Ok(migrated_path)
}

/// 同协议三元组(trim 后 base_url / model / api_key 全同)判重(2026-10-12
/// 多账号):身份三元组化后「同端点同 key」在任何写入路径都不允许第二条
/// 存在,迁移这个写库漏斗同守。命中即**跳过**该 provider 而非报错 ——
/// 迁移是一次性 best-effort,硬拒会让带重复遗留的文件永远迁不动;库已有
/// 条目与本批已导入条目都在比对范围内(后者的 key 已先写 keychain)。
/// 对方条目 key 的 keychain 读失败 → Err(fail-closed:调用方撤回本批已写
/// key,迁移下次自然重试;错误只带条目 id,不带 key 本体)。
/// 端点不碰撞时一次 keychain 读都没有。
fn legacy_provider_duplicate(
    p: &LegacyProvider,
    entries: &[ModelEntry],
    keys: &dyn KeyStore,
) -> Result<bool, String> {
    let incoming_key = p.api_key.trim();
    for (incoming, proto) in [(&p.anthropic, "anthropic"), (&p.openai, "openai")] {
        let Some(incoming) = incoming else { continue };
        let pair = (incoming.base_url.trim(), incoming.model.trim());
        for e in entries {
            let existing = match proto {
                "anthropic" => e.anthropic.as_ref(),
                _ => e.openai.as_ref(),
            };
            let Some(existing) = existing.filter(|ep| ep.enabled) else {
                continue;
            };
            if (existing.base_url.trim(), existing.model.trim()) != pair {
                continue;
            }
            if !is_valid_entry_id(&e.id) {
                continue;
            }
            let existing_key = keys
                .get(&api_key_name(&e.id))
                .map_err(|err| format!("import dedupe: read keychain key for {}: {err}", e.id))?;
            let existing_key = existing_key.as_deref().map(str::trim).unwrap_or("");
            if existing_key == incoming_key {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// 把 legacy provider 逐条转 entry 追加进 `entries`,key 写 keychain。
/// 写成功的 key 名记进 `written`,供调用方在后续步骤失败时撤回。
/// 返回 (导入条数, 写 key 数)——三元组重复的 provider 被跳过不计。
///
/// key 先写、条目后 push、由调用方统一 persist:keychain 写失败时整批放弃,
/// 库里不会留「以为有 key 实际没有」的条目。
fn import_providers(
    providers: Vec<LegacyProvider>,
    entries: &mut Vec<ModelEntry>,
    keys: &mut dyn KeyStore,
    written: &mut Vec<String>,
) -> Result<(usize, usize), String> {
    let mut imported = 0usize;
    let mut keys_stored = 0usize;
    for p in providers {
        if legacy_provider_duplicate(&p, entries, keys)? {
            continue;
        }
        let id = new_entry_id(entries);
        let key = p.api_key.trim();
        if !key.is_empty() {
            let name = api_key_name(&id);
            keys.set(&name, key)?;
            written.push(name);
            keys_stored += 1;
        }
        // api_key 到此为止:进 keychain,不进 ModelEntry,不落盘。
        entries.push(ModelEntry {
            id,
            name: p.name,
            chat: None,
            anthropic: p.anthropic,
            openai: p.openai,
            vision: None,
            slug: None,
        });
        imported += 1;
    }
    Ok((imported, keys_stored))
}

/// 撤回本次已写入的 keychain key(尽力;失败只是残留一个孤儿 key)。
fn rollback_keys(keys: &mut dyn KeyStore, written: &[String]) {
    for name in written {
        let _ = keys.delete(name);
    }
}

/// 若 legacy 文件存在则导入。提交库之前的失败会撤回新写入的 Keychain key。
/// 库提交后先报告路由输入变化，再尝试 rename。若 rename 失败，下次凭
/// `legacy_imported` 标记补做 rename。
fn maybe_migrate(
    store_path: &Path,
    legacy_path: &Path,
    keys: &mut dyn KeyStore,
    library_written: &mut bool,
) -> Result<Option<String>, String> {
    if !legacy_path.exists() {
        return Ok(None);
    }
    let mut store = load_library(store_path)?;
    if store.get(LEGACY_IMPORTED_KEY).and_then(|v| v.as_bool()) == Some(true) {
        // 已经导入过(上次 rename 失败,或用户把 .migrated 拷回原名):
        // 只补 rename,绝不重复导入。
        rename_migrated(legacy_path)?;
        return Ok(None);
    }
    let providers = load_legacy_providers(legacy_path)?;
    let mut entries = entries_of(&store)?;
    let total = providers.len();
    let mut written: Vec<String> = Vec::new();
    let (imported, keys_stored) =
        match import_providers(providers, &mut entries, keys, &mut written) {
            Ok(n) => n,
            Err(e) => {
                rollback_keys(keys, &written);
                return Err(e);
            }
        };
    store.insert(LEGACY_IMPORTED_KEY.into(), serde_json::Value::Bool(true));
    if let Err(e) = persist(store_path, &store, &entries) {
        rollback_keys(keys, &written);
        return Err(e);
    }
    *library_written = true;
    let migrated_path = rename_migrated(legacy_path)?;
    Ok(Some(format!(
        "imported {imported}/{total} agent-providers entries ({keys_stored} api keys → keychain); legacy file renamed to {}",
        migrated_path.display()
    )))
}

fn migrate_note(
    store_path: &Path,
    legacy_path: &Path,
    keys: &mut dyn KeyStore,
) -> Option<MigrationNote> {
    let mut library_written = false;
    match maybe_migrate(store_path, legacy_path, keys, &mut library_written) {
        Ok(Some(msg)) => Some(MigrationNote {
            level: "info",
            message: msg,
            library_written,
        }),
        Ok(None) => None,
        Err(e) => Some(MigrationNote {
            level: "error",
            message: format!("agent-providers migration failed (legacy file untouched): {e}"),
            library_written,
        }),
    }
}

// ---------------------------------------------------------------------------
// v1 → v2 迁移(2026-10-16,model-provider-hierarchy Task 5,spec §4):
// 「一条 entry = 一个模型 + 三协议切片」→「provider + models 两层」。
//
// 触发点(Task 6 收编):[`mutate_library`] 漏斗在同一把 `STORE_LOCK` 内、
// legacy 导入之后调 `migrate_store_v1_to_v2_locked` —— 各 LibraryOp 命令
// 与 overview 由此共享同一触发点,命令层不再有独立的双重触发。
// ---------------------------------------------------------------------------

/// v1→v2 迁移摘要(日志 / 测试断言用;绝不带 key 本体)。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MigrateOutcome {
    pub providers: usize,
    pub models: usize,
    pub keys_migrated: usize,
    pub bindings_rewritten: usize,
    /// 已完成的 keychain 搬移(旧键名 → 新键名):第一阶段只写新键,供
    /// 写盘失败回滚(删新键)与提交成功后第二阶段删旧键(2026-10-17
    /// PR#105 review C1 重排)。
    moved_keys: Vec<(String, String)>,
}

/// `p_` + 8 位小写 hex(同 `new_entry_id` 先例,前缀区分层级);
/// 与现有 provider 冲突时重新生成。
fn new_provider_id(used: &std::collections::HashSet<String>) -> String {
    loop {
        let id = format!("p_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        if !used.contains(&id) {
            return id;
        }
    }
}

/// v2 providers 读路径(Task 5 新增;Task 6 起是漏斗的唯一生产读路径)。
/// 逐条容错口径同 `entries_of`(单条损坏跳过,providers 键整体非数组才
/// 报错)。v1 文件(无 providers 键)→ 空(漏斗入口的迁移保证正常
/// 路径到不了这种文件;迁移失败的残留由 `ensure_store_writable_v2` 拒写)。
/// 解析库里的 providers 数组。
///
/// review Critical(第 3 轮):**按 id 去重,保留首条**。同一 id 出现两条
/// provider 时,「凭据按 id 取」「endpoint 按行取」会把 A 条的白名单判定
/// 与 B 条的 base_url 拼在一起 —— 真实 OAuth token 可被确定性地发往任意
/// host。读路径统一收口后,装配 / 解析 / sync 看到的都是唯一实例。
pub(crate) fn providers_of(
    store: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<ModelProvider>, String> {
    match store.get("providers") {
        None => Ok(Vec::new()),
        Some(serde_json::Value::Array(items)) => {
            let mut seen = std::collections::HashSet::new();
            Ok(items
                .iter()
                .filter_map(|v| serde_json::from_value::<ModelProvider>(v.clone()).ok())
                .filter(|provider| seen.insert(provider.id.clone()))
                .map(|mut provider| {
                    // 两个 effective 字段都是读路径算出来的有效值,盘上不该有
                    // —— 即便有(手改 / 旧版残留)也在读出口丢掉,绝不被
                    // 「读 → 写」往返带回库里。
                    for model in provider.models.iter_mut() {
                        model.effective_thinking = None;
                        model.effective_thinking_efforts.clear();
                    }
                    // 2026-10-28(OpenAI ChatGPT 订阅固定契约):**读出口内存
                    // 投影** —— 存量库里 ChatGPT 条目的端点被改坏(host 改 /
                    // 三切片停用 / wire=chat)时,所有读路径(list / sync /
                    // 网关装配)都应看到 canonical 契约,不必先等用户手动
                    // 保存一次。**只改内存投影,不写盘**(盘上仍是原值,
                    // 下次写入时才由写盘漏斗落定)。
                    enforce_chatgpt_upstream_contract(&mut provider);
                    provider
                })
                .collect())
        }
        Some(_) => {
            Err("corrupt providers key in model library: providers is not an array".to_string())
        }
    }
}

/// 严格读法(云端用量上传专用,2026-10-26 发版 review 修复):
/// **任一** provider 条目无法解析即报错。
///
/// 上传器按 provider 维度做供应商映射:某条目解析失败却被静默跳过时,
/// 其历史事件会被归到 `custom` 维度上云 —— 映射不确定 ⇒ 必须整轮
/// fail-closed(零摄入、零游标推进),不得用有损投影。逐条容错的一般
/// 读路径仍走 [`providers_of`](同一份判定,口径不漂移)。
pub(crate) fn providers_of_strict(
    store: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<ModelProvider>, String> {
    if !bad_provider_values(store).is_empty() {
        return Err("corrupt provider entry in model library".to_string());
    }
    providers_of(store)
}

/// 无法反序列化为 `ModelProvider` 的原始 provider 值(写回时逐字保留的
/// 依据)。只在 providers 是数组时有意义;非数组由 `providers_of` 报错。
/// (`bad_entry_values` 的 v2 平移,2026-10-16 Task 6。)
fn bad_provider_values(
    store: &serde_json::Map<String, serde_json::Value>,
) -> Vec<serde_json::Value> {
    match store.get("providers") {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter(|v| serde_json::from_value::<ModelProvider>((*v).clone()).is_err())
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

/// 坏 provider 里能解析出的身份 id 集(`corrupt_entry_ids` 的 v2 平移):
/// `adopt_locked` 的 v2 悬空绑定收敛与 `agent_model_sync::sync_agents` 用它
/// 区分「provider 不在库」(un-apply + 清绑定)与「provider 在但读不出」
/// (跳过,等用户修好 JSON)。
/// 2026-10-16(Task 8 review 移交 a):除 `id` 外**同时提取
/// `legacy_entry_id`** —— legacy 载体绑定装的是老 entry id(`m_`…),其
/// 迁移归宿 provider 被手改坏时,守卫必须同样认出「目标在库但读不出」,
/// 否则会被误判悬空(un-apply + 清绑定,用户修好 JSON 也接不回来)。
pub(crate) fn corrupt_provider_ids(
    store: &serde_json::Map<String, serde_json::Value>,
) -> std::collections::HashSet<String> {
    bad_provider_values(store)
        .iter()
        .flat_map(|v| {
            ["id", "legacy_entry_id"]
                .iter()
                .filter_map(|k| v.get(k).and_then(|id| id.as_str()).map(str::to_string))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// providers 里有坏条目 / 重复 id 时的说明,供编排层记 warn 级 app_log
/// (tag "models");全部健康或键不存在 → `None`。(`entries_shape_warning`
/// 的 v2 平移。)
///
/// 重复 id 也在这里报(review round-4 M-6):`providers_of` 静默保留首条,
/// 而 `persist` 按去重后的列表整组重写 —— 任意一次写操作都会把后一份从
/// 库文件里删掉。没有这条 warn,用户拿不到任何信号。
pub(crate) fn providers_shape_warning(
    store: &serde_json::Map<String, serde_json::Value>,
) -> Option<String> {
    let serde_json::Value::Array(items) = store.get("providers")? else {
        return None;
    };
    let mut bad: Vec<String> = Vec::new();
    let mut duplicates: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (i, v) in items.iter().enumerate() {
        match serde_json::from_value::<ModelProvider>(v.clone()) {
            Ok(provider) => {
                if !seen.insert(provider.id.clone()) {
                    duplicates.push(provider.id);
                }
            }
            Err(_) => bad.push(
                v.get("id")
                    .and_then(|id| id.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("#{i}")),
            ),
        }
    }
    if bad.is_empty() && duplicates.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if !bad.is_empty() {
        parts.push(format!(
            "{} corrupt item(s) {bad:?} (skipped on read, preserved verbatim on write)",
            bad.len()
        ));
    }
    if !duplicates.is_empty() {
        parts.push(format!(
            "{} duplicate id(s) {duplicates:?} (later copies skipped on read and dropped on next write)",
            duplicates.len()
        ));
    }
    Some(format!("providers has {}", parts.join("; ")))
}

/// v2 写路径(`persist` 的平移):version 恒 2;providers 整组重写;坏
/// provider(读不进 ModelProvider 的原始 JSON)逐字保留在数组尾部 ——
/// upsert/delete 不得静默丢用户数据。未知顶层键经 read-modify-write 的
/// map 克隆保留(同 v1 约定)。
fn persist_providers(
    path: &Path,
    store: &serde_json::Map<String, serde_json::Value>,
    providers: &[ModelProvider],
) -> Result<(), String> {
    let mut store = store.clone();
    store.insert("version".into(), serde_json::Value::from(2));
    let mut out: Vec<serde_json::Value> =
        match serde_json::to_value(providers).map_err(|e| format!("serialize: {e}"))? {
            serde_json::Value::Array(items) => items,
            // Vec 序列化恒为数组,不可达;不用 unwrap 之外的静默兜底。
            other => unreachable!("Vec<ModelProvider> 序列化必须是数组,得到 {other:?}"),
        };
    out.extend(bad_provider_values(&store));
    store.insert("providers".into(), serde_json::Value::Array(out));
    write_store(path, &store)
}

#[cfg(test)]
pub(crate) fn write_providers_for_test(
    path: &Path,
    providers: &[ModelProvider],
) -> Result<(), String> {
    let mut store = read_store(path).unwrap_or_default();
    store.insert(
        "auto_protocols_migrated".into(),
        serde_json::Value::Bool(true),
    );
    persist_providers(path, &store, providers)
}

/// 回滚本次已写的新 keychain key(尽力;同 `rollback_keys` 先例)。失败
/// 只留孤儿 key,不阻断错误上报。
/// 2026-10-17(PR#105 review C1)安全闸:**只有确认旧键在**才删新键 ——
/// 迁移重排后正常路径旧键在提交前从未被删,这里的「读旧 → 缺失则从新键
/// 恢复」纯防御「外部已丢旧键」情形;恢复失败时新键是最后一份可用凭据,
/// 保留不删(删了即实质丢 key)。
fn rollback_migrated_keys(keys: &mut dyn KeyStore, moved: &[(String, String)]) {
    for (old, new) in moved {
        let old_present = match keys.get(old) {
            Ok(Some(_)) => true,
            _ => match keys.get(new) {
                Ok(Some(value)) => keys.set(old, &value).is_ok(),
                _ => false,
            },
        };
        if old_present {
            if keys.provider_vault().is_some() {
                if let Some(pid) = new
                    .strip_prefix("llm_api_key_")
                    .filter(|id| is_valid_provider_id(id))
                {
                    let _ = keys.replace_credential_pair(pid, [None, None]);
                    continue;
                }
            }
            let _ = keys.delete(new);
        }
    }
}

/// bindings 值改写为新形状 `{provider_id, model_id, ...}`(model_id = 该
/// agent 协议端点的模型;anthropic 不回退,openai 缺 openai 归属模型时回退
/// chat —— 与 `agent_model_sync::resolved_endpoint` 同口径),返回改写条数。
///
/// 解析与生产读写共用同一个 [`binding_pair`](2026-10-17 review M-10 收口;
/// 此前此处另有一个 `BindingV2` 自定义 Deserialize,两解析器形状规则各自
/// 实现易漂移):`legacy == true` 即迁移通道(provider_id 装老 entry id,
/// trim + id 形状校验已做过),本趟必须即读即改写,否则 legacy 信息丢失。
/// 附带语义对齐:kaya_managed 类型非法按 `binding_pair` 口径只丢该字段
/// (视同 None),不再整对跳过 —— 与生产读路径完全一致。
/// 解析不出 / 未知 agent / 悬空(entry 不在库)/ 目标协议无模型的绑定
/// 一律原样保留(悬空收敛是既有 reconcile 的语义,迁移不抢它的活)。
fn rewrite_bindings_v2(
    store: &mut serde_json::Map<String, serde_json::Value>,
    providers: &[ModelProvider],
) -> usize {
    let Some(map) = store.get_mut(BINDINGS_KEY).and_then(|v| v.as_object_mut()) else {
        return 0;
    };
    let mut rewritten = 0;
    for (agent_id, value) in map.iter_mut() {
        let Some(binding) = binding_pair(value) else {
            continue;
        };
        if !binding.legacy {
            continue; // 已是新形状
        }
        let legacy_id = binding.provider_id.as_str();
        let Some(protocol) = crate::agent_model_sync::protocol_for(agent_id) else {
            continue; // 未知 agent 原样保留
        };
        let Some(provider) = providers
            .iter()
            .find(|p| p.legacy_entry_id.as_deref() == Some(legacy_id))
        else {
            continue; // 悬空绑定原样保留
        };
        let model_of = |proto: &str| {
            provider
                .models
                .iter()
                .find(|m| m.protocols.iter().any(|p| p == proto))
        };
        let model = model_of(protocol).or_else(|| {
            if protocol == "openai" {
                model_of("chat")
            } else {
                None
            }
        });
        let Some(model) = model else { continue };
        let Ok(new_value) = serde_json::to_value(BindingV2 {
            provider_id: provider.id.clone(),
            model_id: model.id.clone(),
            via_gateway: binding.via_gateway,
            kaya_managed: binding.kaya_managed,
            only_bound_model: binding.only_bound_model,
            global_takeover: binding.global_takeover,
            legacy_entry_id: None,
        }) else {
            continue;
        };
        *value = new_value;
        rewritten += 1;
    }
    rewritten
}

/// map 级迁移本体(不写盘):`store` 就地改写为 v2。规则(spec §4):
/// 每条 entry → 一个 provider(`p_`+8hex 新 id,旧 id 定格
/// `legacy_entry_id`);三切片去 model 归并为端点;各切片 model 去重合成
/// `models`(`source:"manual"`,按切片归属填 protocols,同 id 只留一行、
/// protocols 合并);首个模型(chat → anthropic → openai 优先级)**原样
/// 继承** entry.slug(含 None —— 无 slug 老 entry 的继承模型由库级
/// `ensure_model_slugs` 在末尾按 model id 派生),库内冲突追加
/// `-<provider_id 后4位>`;其余模型 slug=None,迁移末尾统一 backfill
/// (`ensure_model_slugs`,全库唯一)。keychain 逐条 `llm_api_key_<m_id>` 读旧 → 写
/// `llm_api_key_<p_id>`(**旧键保留**,删旧是调用方提交 v2 文件后的第二
/// 阶段 —— 2026-10-17 PR#105 review C1 重排:崩溃窗口内旧键仍是可用
/// 凭据,重试可再搬);读 / 写失败回滚本次已写的新 key 后报错(调用方
/// 不写盘,下次重试)。bindings 消费 legacy 通道改写(见
/// `rewrite_bindings_v2`)。entries 键移除,version 落 2。
///
/// 已有 providers 键(v1 写路径把 version 写回过 1 的 ping-pong 中间态)
/// 合并而非覆盖;entry id 已命中某 provider 的 `legacy_entry_id` 时跳过
///(那是陈旧投影,不重复建 provider)。损坏读不出的 entries 由调用方的
/// `.migrated-v1-<ts>` 留底兜底(同 v1 写路径「坏条目逐字保留」的精神)。
fn migrate_v1_to_v2(
    store: &mut serde_json::Map<String, serde_json::Value>,
    keys: &mut dyn KeyStore,
) -> Result<MigrateOutcome, String> {
    let entries = entries_of(store)?;
    let mut providers = providers_of(store)?;
    let mut outcome = MigrateOutcome::default();
    if let Some(bad) = entries.iter().find(|e| !is_valid_entry_id(&e.id)) {
        return Err(format!(
            "v1→v2 migration refused: invalid entry id {}",
            clamp_sentinel_payload(&bad.id)
        ));
    }
    let mut used_ids: std::collections::HashSet<String> =
        providers.iter().map(|p| p.id.clone()).collect();
    let mut taken_slugs: std::collections::HashSet<String> = providers
        .iter()
        .flat_map(|p| p.models.iter().filter_map(|m| m.slug.clone()))
        .collect();
    let mut new_providers = Vec::new();
    for e in entries {
        if providers
            .iter()
            .any(|p| p.legacy_entry_id.as_deref() == Some(e.id.as_str()))
        {
            continue;
        }
        let pid = new_provider_id(&used_ids);
        used_ids.insert(pid.clone());
        let ModelEntry {
            id,
            name,
            chat,
            anthropic,
            openai,
            vision,
            slug,
        } = e;
        // 按 chat → anthropic → openai 优先级收集(首个模型继承 slug 的次序
        // 依据);同 id 去重、protocols 合并。
        let mut models: Vec<ProviderModel> = Vec::new();
        for (proto, model_id) in [
            ("chat", chat.as_ref().map(|c| c.model.as_str())),
            ("anthropic", anthropic.as_ref().map(|p| p.model.as_str())),
            ("openai", openai.as_ref().map(|p| p.model.as_str())),
        ] {
            let Some(model_id) = model_id else { continue };
            if let Some(m) = models.iter_mut().find(|m| m.id == model_id) {
                if !m.protocols.iter().any(|p| p == proto) {
                    m.protocols.push(proto.to_string());
                }
            } else {
                models.push(ProviderModel {
                    id: model_id.to_string(),
                    vision: vision.clone(),
                    enabled: true,
                    responses_via_chat: false,
                    source: default_model_source(),
                    protocols: vec![proto.to_string()],
                    slug: None,
                    context_window: None,
                    max_output_tokens: None,
                    display_name: None,
                    capabilities: Vec::new(),
                    // 显式思考声明:迁移来的 v1 条目不带(未声明 = 走兜底链);
                    // 有效值是读路径算的,不落盘。
                    thinking: None,
                    effective_thinking: None,
                    thinking_efforts: Vec::new(),
                    thinking_default: None,
                    effective_thinking_efforts: Vec::new(),
                });
            }
        }
        // 首个模型原样继承 entry.slug;库内唯一闸:冲突追加 -<pid 后4位>。
        if let Some(first) = models.first_mut() {
            let mut inherited = slug.clone();
            if let Some(s) = &inherited {
                if taken_slugs.contains(s) {
                    inherited = Some(format!("{s}-{}", &pid[pid.len() - 4..]));
                }
            }
            if let Some(s) = &inherited {
                taken_slugs.insert(s.clone());
            }
            first.slug = inherited;
        }
        let provider = ModelProvider {
            id: pid.clone(),
            name,
            preset_id: None,
            chat: chat.map(|c| ChatEndpointV2 {
                base_url: c.base_url,
                reasoning_model: c.reasoning_model,
                thinking: c.thinking,
                max_context_messages: c.max_context_messages,
                enabled: c.enabled,
            }),
            anthropic: anthropic.map(|p| ProviderEndpointV2 {
                base_url: p.base_url,
                wire: p.wire,
                enabled: p.enabled,
            }),
            openai: openai.map(|p| ProviderEndpointV2 {
                base_url: p.base_url,
                wire: p.wire,
                enabled: p.enabled,
            }),
            auth_kind: None,
            legacy_entry_id: Some(id.clone()),
            models,
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: BTreeMap::new(),
        };
        // keychain 搬移第一阶段:读旧 → 写新(**旧键保留**,删旧推迟到
        // 调用方提交 v2 文件成功后 —— 2026-10-17 PR#105 review C1 重排);
        // 读 / 写失败回滚本次全部已写新键。
        let old_key = api_key_name(&id);
        match keys.get(&old_key) {
            Ok(Some(value)) => {
                let new_key = api_key_name(&pid);
                let write_res = if let Some(vault) = keys.provider_vault() {
                    match vault.is_backfill_done() {
                        Ok(true) => keys.replace_credential_pair(&pid, [Some(&value), None]),
                        Ok(false) => endpoint_binding(&provider, &value).and_then(|binding| {
                            keys.replace_credential_pair(&pid, [Some(&value), Some(&binding)])
                        }),
                        Err(err) => Err(err),
                    }
                } else {
                    keys.set(&new_key, &value)
                };
                if let Err(err) = write_res {
                    rollback_migrated_keys(keys, &outcome.moved_keys);
                    return Err(format!("v1→v2 keychain write failed: {err}"));
                }
                outcome.moved_keys.push((old_key, new_key));
                outcome.keys_migrated += 1;
            }
            Ok(None) => {}
            Err(err) => {
                rollback_migrated_keys(keys, &outcome.moved_keys);
                return Err(format!("v1→v2 keychain read failed: {err}"));
            }
        }
        outcome.providers += 1;
        outcome.models += provider.models.len();
        new_providers.push(provider);
    }
    providers.extend(new_providers);
    // 库级 slug backfill:迁移产出的 provider 里,只有首个模型继承 entry.slug
    // (含 None —— 无 slug 老 entry 的继承模型此时仍为 None);其余 None 在
    // 这里统一派生(全库唯一 taken 已含既有 slug 与继承值)。已有 slug 一律
    // 原样保留(首次生成即定格);派生为空的 model id 保持 None。
    ensure_model_slugs(&mut providers, &mut taken_slugs);
    outcome.bindings_rewritten = rewrite_bindings_v2(store, &providers);
    // 失败域与调用方的「留底 / 写盘」一致(2026-10-16 fix round 1):
    // keychain 已写新键,序列化失败也要回滚已写新键再报错。
    let providers_value = match serde_json::to_value(&providers) {
        Ok(v) => v,
        Err(e) => {
            rollback_migrated_keys(keys, &outcome.moved_keys);
            return Err(format!("serialize: {e}"));
        }
    };
    store.remove("entries");
    store.insert("providers".into(), providers_value);
    store.insert("version".into(), serde_json::Value::from(2));
    Ok(outcome)
}

/// 把 v1 库文件复制到指定留底路径(同目录)。用 copy 而不是 rename:
/// rename 先把库文件挪走,其后的写盘若中途崩溃,库里就只剩备份(读成
/// 空库);copy 先留底、再由 `write_with_backup` 原子改写,任意时刻盘上
/// 都有一份完整库(与 `rename_migrated` 先例的差异在于那里迁走的是另一份
/// 文件,这里迁的就是库文件本身)。
fn copy_migrated_v1_backup(store_path: &Path, backup: &Path) -> Result<(), String> {
    std::fs::copy(store_path, backup).map_err(|e| {
        format!(
            "backup {} -> {}: {e}",
            store_path.display(),
            backup.display()
        )
    })?;
    Ok(())
}

/// 留底路径:带 epoch 秒时间戳(`<store>.migrated-v1-<ts>`,同目录,
/// 多次留底可共存)。
fn migration_backup_path(store_path: &Path) -> PathBuf {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    PathBuf::from(format!("{}.migrated-v1-{ts}", store_path.display()))
}

/// v1→v2 触发器(测试直调入口;生产触发点已收编进漏斗
/// [`mutate_library`],见 `_locked` 变体注释)。version 2 → no-op(幂等);
/// version 1 → 迁移;无 version 且无 entries → 新鲜 / 空库,不写盘(读
/// 路径不创建库文件);无 version 却有 entries → 同 `load_library` 的
/// 「损坏 / 外来文件」护栏,拒迁;version > 2 → 更新版本写的,拒迁。
/// Ok(Some(msg)) = 本次真的迁了。
#[cfg(test)]
fn migrate_store_v1_to_v2(
    store_path: &Path,
    keys: &mut dyn KeyStore,
) -> Result<Option<String>, String> {
    let backup = migration_backup_path(store_path);
    migrate_store_v1_to_v2_with_backup(store_path, &backup, keys)
}

/// 一次真实 v1→v2 迁移的回报(2026-10-17 PR#105 review C1):人读消息 +
/// 第二阶段(提交后删旧键)的降级警告 —— 删旧失败不阻断迁移,warn 级
/// LogNote 由编排层落 app_log。
struct MigrationV2Report {
    message: String,
    warnings: Vec<LogNote>,
}

/// 迁移第二阶段:v2 库文件**提交成功后**删除旧 keychain 键(2026-10-17
/// PR#105 review C1 重排 —— 旧序「写新 → 删旧 → 提交文件」在删旧后、
/// 提交前崩溃会让重试铸新 provider id,已删的旧键无从恢复,新键永久
/// 孤儿 = key 实质丢失;重排后任意崩溃窗口都至少留一份可用凭据)。
/// 安全闸:先确认新键可读回再删旧 —— 新键读不出时旧键是最后一份凭据,
/// 保留并 warn。删除失败不阻断(孤儿旧键是卫生问题,与
/// `delete_provider_locked` 的 keychain 降级口径一致;payload 只带 key
/// 名与错误,绝不带值)。
fn delete_migrated_old_keys(keys: &mut dyn KeyStore, moved: &[(String, String)]) -> Vec<LogNote> {
    let mut notes = Vec::new();
    for (old, new) in moved {
        let valid_old = old
            .strip_prefix("llm_api_key_")
            .is_some_and(is_valid_entry_id);
        if !valid_old {
            notes.push(LogNote::warn(serde_json::json!({
                "event": "model_keychain_delete_failed",
                "message": format!(
                    "v1→v2 migration: refuse to delete non-entry key {}",
                    clamp_sentinel_payload(old)
                ),
            })));
            continue;
        }
        if !matches!(keys.get(new), Ok(Some(_))) {
            notes.push(LogNote::warn(serde_json::json!({
                "event": "model_keychain_delete_failed",
                "message": format!("v1→v2 migration: keep old key {old} (new key {new} not readable)"),
            })));
            continue;
        }
        if let Err(e) = keys.delete(old) {
            notes.push(LogNote::warn(serde_json::json!({
                "event": "model_keychain_delete_failed",
                "message": format!("v1→v2 migration: delete old key {old} failed: {e}"),
            })));
        }
    }
    notes
}

/// 触发器本体的**临界区版本**(2026-10-16 Task 6):漏斗在同一把
/// `STORE_LOCK` 内调它(legacy 导入之后、adopt / CRUD 之前),保证
/// 「库里看到的世界」与「写回的世界」同一次迁移后的形态。
fn migrate_store_v1_to_v2_locked(
    store_path: &Path,
    backup: &Path,
    keys: &mut dyn KeyStore,
) -> Result<Option<MigrationV2Report>, String> {
    let mut store = read_store(store_path)?;
    match store.get("version").and_then(|v| v.as_u64()) {
        Some(2) => return Ok(None),
        Some(1) => {}
        None => {
            if !store.contains_key("entries") {
                return Ok(None);
            }
            return Err(format!(
                "{}: no version but an entries key exists; refusing to migrate (corrupt or foreign store)",
                store_path.display()
            ));
        }
        Some(v) => {
            return Err(format!(
                "unsupported store version {v} in {} (written by a newer kaya; refusing to migrate)",
                store_path.display()
            ));
        }
    }
    let outcome = migrate_v1_to_v2(&mut store, keys)?;
    // 迁移 + 留底 + 落盘全程一个失败域(2026-10-16 fix round 1,review
    // Important):任一失败都回滚已写的新 keychain key 再返回 ——
    // (2026-10-17 PR#105 review C1 重排:此时旧键尚未删除,回滚只需清
    // 新键;`rollback_migrated_keys` 另有「旧键不在则先恢复、恢复失败不删
    // 新键」的安全闸。)
    if let Err(e) =
        copy_migrated_v1_backup(store_path, backup).and_then(|()| write_store(store_path, &store))
    {
        rollback_migrated_keys(keys, &outcome.moved_keys);
        return Err(e);
    }
    // 第二阶段:v2 文件已提交,删旧键(见 `delete_migrated_old_keys`)。
    let warnings = delete_migrated_old_keys(keys, &outcome.moved_keys);
    Ok(Some(MigrationV2Report {
        message: format!(
            "migrated {} v1 entries to {} providers ({} models, {} api keys → keychain, {} bindings rewritten); v1 file backed up to {}",
            outcome.providers,
            outcome.providers,
            outcome.models,
            outcome.keys_migrated,
            outcome.bindings_rewritten,
            backup.display()
        ),
        warnings,
    }))
}

/// 漏斗外的轻量迁移触发(2026-10-17 PR#105 review N-1):
/// remote_enable 等不走 [`mutate_library`] 的纯读路径,升级后首次执行时
/// 库文件可能仍是 v1,直读 v2 providers 会拿到空表、把「迁移还没跑」误报
/// 成「未配置模型」。失败不阻断(eprintln 留痕,读路径按库现状降级 ——
/// 与漏斗「迁移失败不阻断命令,下次自然重试」的口径一致)。
///
/// 2026-10-28:同款触发点带上一次性 protocols 迁移(自动发现行的
/// protocols 恢复「继承 Provider 端点」)—— 漏斗外的读路径同样不能旁路
/// 旧形态,否则同一台机器上「设置页看到继承、别的读口看到白名单」。
pub(crate) fn ensure_migrated_v2(store_path: &Path, keys: &mut dyn KeyStore) {
    let _guard = STORE_LOCK.lock();
    let backup = migration_backup_path(store_path);
    match migrate_store_v1_to_v2_locked(store_path, &backup, keys) {
        Ok(Some(report)) => {
            eprintln!("[model_library] v1→v2 migration: {}", report.message);
            for w in &report.warnings {
                eprintln!("[model_library] v1→v2 migration warning: {}", w.payload);
            }
        }
        Ok(None) => {}
        Err(e) => eprintln!("[model_library] v1→v2 migration failed (degraded read): {e}"),
    }
    // 一次性 protocols 迁移(与 v1→v2 同一临界区,顺序在后)。
    let protocols_backup = auto_protocols_backup_path(store_path);
    log_auto_protocols_migration(
        store_path,
        migrate_auto_protocols_locked(store_path, &protocols_backup),
    );
    if let Some(note) =
        backfill_endpoint_bindings_note(backfill_legacy_endpoint_bindings_locked(store_path, keys))
    {
        eprintln!("[model_library] {}", note.payload);
    }
}

/// auto protocols 迁移的降级留痕(**不阻断**,与既有迁移口径一致)。
fn log_auto_protocols_migration(
    source: &Path,
    result: Result<Option<AutoProtocolsMigrationReport>, String>,
) {
    for note in migration_auto_protocols_note(source, result) {
        eprintln!("[model_library] {}", note.payload);
    }
}

/// 触发器的自取锁包装(测试注入留底路径用;生产只有漏斗的 `_locked`
/// 调用)。
#[cfg(test)]
fn migrate_store_v1_to_v2_with_backup(
    store_path: &Path,
    backup: &Path,
    keys: &mut dyn KeyStore,
) -> Result<Option<String>, String> {
    let _guard = STORE_LOCK.lock();
    migrate_store_v1_to_v2_locked(store_path, backup, keys).map(|r| r.map(|report| report.message))
}

/// 迁移结果 → 日志 note(漏斗与 overview 命令共用):Ok(Some) = 本次真迁
/// 了(info + 第二阶段降级警告逐条带出);Err = 失败不阻断命令(error 级
/// note,命令按库现状继续,下次命令自然重试 —— 与 legacy import 的降级
/// 口径一致)。
fn migration_v2_note(result: Result<Option<MigrationV2Report>, String>) -> Vec<LogNote> {
    match result {
        Ok(Some(report)) => std::iter::once(LogNote::info(serde_json::json!({
            "event": "model_library_v2_migration",
            "message": report.message,
        })))
        .chain(report.warnings)
        .collect(),
        Ok(None) => Vec::new(),
        Err(e) => vec![LogNote::failure(
            "model_library_v2_migration",
            format!("v1→v2 migration failed (library file not rewritten): {e}"),
        )],
    }
}

// ---------------------------------------------------------------------------
// 一次性迁移:自动发现行的 protocols 恢复「继承 Provider 端点」(2026-10-28)
//
// 旧在线发现把「本次抓取走哪条协议」写成了模型级 protocols 白名单:Provider
// 明明配了 anthropic 端点,auto 行却只认 chat → Claude Code 选不到那些模型。
// 缺省(空 protocols)= 继承 Provider 的全部启用端点(`model_protocol_covers`
// 的缺省口径),那才是自动发现应有的语义。
//
// 一次性:完成标记写在库文件顶层,存在即 no-op —— 迁移之后用户再显式设置
// auto 行的 protocols,不会被后续命令反复清除(当前没有模型协议编辑 UI,
// 但库里可能有历史/手工写入的显式值,不能被后台命令静默抹掉)。
// ---------------------------------------------------------------------------

/// 完成标记(库文件顶层键):本次一次性迁移已跑过。存在即 no-op。
const AUTO_PROTOCOLS_MIGRATION_KEY: &str = "auto_protocols_migrated";

/// 一次性迁移的回报:清掉的 auto 行数 + 留底路径(日志只带这两项,零内容;
/// 没有实际清理 ⇒ 没有留底 ⇒ 日志不带备份路径)。
#[derive(Debug)]
struct AutoProtocolsMigrationReport {
    cleared: usize,
    /// 专用整库留底路径;`None` = 本次**没有清理任何行** ⇒ 未留专用副本
    /// (模型行未改动，库文件仍因完成标记及 JSON 重排而重写,不必在磁盘上多留一份整库副本)。
    backup: Option<PathBuf>,
}

/// 留底路径:独立于 v1 迁移的 `.migrated-v1-<ts>`(两个迁移各留各的底,
/// 互不覆盖);同目录、带 epoch 秒时间戳,多次留底可共存。
///
/// **只在真的清理了行时才会真的产出这个文件**(零匹配 ⇒ 不 copy,见
/// [`migrate_auto_protocols_locked`]);路径本身总是先算出来备用。
fn auto_protocols_backup_path(store_path: &Path) -> PathBuf {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    PathBuf::from(format!("{}.migrated-protocols-{ts}", store_path.display()))
}

/// 一次性迁移本体(**调用方必须已持有 `STORE_LOCK`**)。
///
/// 只动 `source == "auto"` 且 `protocols` 是**旧代码真正写下的单元素形状**
/// (`["chat"]` / `["openai"]` / `["anthropic"]`,即旧在线发现的
/// `protocols:[probed_protocol]`)的模型行:多元素显式数组、单元素但值不在
/// 已知协议集合里的数组一律保留(那些不是「确定是旧产物」的形状);
/// `manual` 行与其它 source 一律保留(用户的显式协议归属不能被后台迁移
/// 抹掉)。`source` 是现有唯一可用的来源边界(当前没有模型协议编辑 UI)。
///
/// 直接操作原始 JSON map / array:未知顶层键、provider 字段、模型字段的
/// **值**与坏条目逐字保留,不经 normalize upsert(归一化会顺手改写用户的
/// 其它值,例如 slug / thinking 的三态语义);但整份文件经 `write_store`
/// 的 JSON 重排落盘 ⇒ **键序 / 空白可能被改写**(不是「整份文件逐字保留」)。
///
/// **留底只在真的清理了行时做**:零匹配 ⇒ 模型行未改动，库文件仍因完成标记及 JSON 重排而重写 ⇒ 不 copy 整库
/// 副本(`write_store` 自身的原子写与 `.bak` 不变),但**完成标记照写**
/// (迁移只跑一次)。清理发生 ⇒ 先 copy 再写。
///
/// 失败不部分提交:留底 → `write_store` 原子写,任一失败都返回 Err 且原库
/// 字节不变。写库失败时**本次新建的留底会被清理** —— 同一次迁移反复失败
/// (磁盘故障 / 写盘被占)不该每次在 `~/.kaya/` 多留一份整库副本;留底路径
/// 上本来就有的文件 / 目录一律不动(只回删自己这一次写下的那份)。
fn migrate_auto_protocols_locked(
    store_path: &Path,
    backup: &Path,
) -> Result<Option<AutoProtocolsMigrationReport>, String> {
    let mut store = read_store(store_path).map_err(|e| {
        format!(
            "auto_protocols_read_failed:{}:{e}",
            if e.starts_with("read ") {
                "io"
            } else {
                "corrupt"
            }
        )
    })?;
    // 完成标记存在 → 本次已迁过,后续命令不得再清 auto 行的显式 protocols。
    if store.contains_key(AUTO_PROTOCOLS_MIGRATION_KEY) {
        return Ok(None);
    }
    // **只认精确 version 2**:version 1 由 v1→v2 迁移负责(本迁移在它之后
    // 跑);version > 2 是更新版本写的库 —— 降级共享 ~/.kaya/ 时不碰。无
    // version 则是手改 / 外来文件(`load_library` 甚至可能整体拒收,例如
    // 带 entries 键时),迁移不该按自己的形状重排重写它。
    if store.get("version").and_then(|v| v.as_u64()) != Some(2) {
        return Ok(None);
    }
    let Some(serde_json::Value::Array(providers)) = store.get("providers").cloned() else {
        // providers 键形状损坏:不猜、不改(读路径按库现状报错)。
        return Ok(None);
    };
    let mut cleared = 0usize;
    let mut next_providers = Vec::with_capacity(providers.len());
    for provider in providers {
        let serde_json::Value::Object(mut provider) = provider else {
            next_providers.push(provider);
            continue;
        };
        let Some(serde_json::Value::Array(models)) = provider.get("models").cloned() else {
            next_providers.push(serde_json::Value::Object(provider));
            continue;
        };
        let before = cleared;
        let mut next_models = Vec::with_capacity(models.len());
        for model in models {
            let serde_json::Value::Object(mut model) = model else {
                next_models.push(model);
                continue;
            };
            if legacy_auto_protocol_row(&model) {
                model.remove("protocols");
                cleared += 1;
            }
            next_models.push(serde_json::Value::Object(model));
        }
        if cleared != before {
            if let Some(id) = provider.get("id").and_then(|id| id.as_str()) {
                edits::advance_existing(&mut store, id)?;
            }
        }
        provider.insert("models".into(), serde_json::Value::Array(next_models));
        next_providers.push(serde_json::Value::Object(provider));
    }
    store.insert("providers".into(), serde_json::Value::Array(next_providers));
    store.insert(
        AUTO_PROTOCOLS_MIGRATION_KEY.into(),
        serde_json::Value::Bool(true),
    );
    // 留底只在**真的清理了行**时做:零匹配时模型行未改动，库文件仍因完成标记及 JSON 重排而重写,不必在磁盘上
    // 多留一份整库副本(`write_store` 自身的原子写与 `.bak` 不变)。清理发生
    // ⇒ 先 copy 再写,copy 失败即原库字节不变(失败原子性不变)。
    let backup_path = if cleared > 0 {
        Some(create_unique_migration_backup(store_path, backup)?)
    } else {
        None
    };
    if let Err(e) = write_store(store_path, &store) {
        // 只回删本次新建的留底:否则反复失败会每次多留一份整库副本。留底
        // 路径上本来就有的文件不误删(copy 到目录本就会先失败,走不到这里)。
        // 清理失败只是退回旧行为(多一份副本),不得盖掉原始写盘错误。
        if let Some(path) = &backup_path {
            let _ = std::fs::remove_file(path);
        }
        return Err(format!("auto_protocols_write_failed:{e}"));
    }
    Ok(Some(AutoProtocolsMigrationReport {
        cleared,
        backup: backup_path,
    }))
}

/// 排他创建留底:同秒重试或并发实例不能覆盖旧证据。
fn create_unique_migration_backup(source: &Path, base: &Path) -> Result<PathBuf, String> {
    use std::io::Write;
    let bytes = std::fs::read(source).map_err(|e| format!("backup read: {e}"))?;
    for seq in 0..1000 {
        let path = if seq == 0 {
            base.to_path_buf()
        } else {
            PathBuf::from(format!("{}.{}", base.display(), seq))
        };
        // 目录表示无效留底目标,不当作文件重名绕过。
        if path.is_dir() {
            return Err("backup target is a directory".into());
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(mut file) => {
                if let Err(e) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
                    let _ = std::fs::remove_file(&path);
                    return Err(format!("backup write: {e}"));
                }
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("backup create: {e}")),
        }
    }
    Err("backup name exhausted".into())
}

/// 一次性迁移的日志 note(漏斗 / overview / ensure 三处共用):成功只记
/// **迁移数量与留底路径**(零内容;没有实际清理 ⇒ 不带备份路径,不输出虚假
/// 路径);失败记 error 级 note，普通 List 按库现状继续，显式 Sync/SyncScoped
/// 同时返回 Err；下次命令自然重试。
fn migration_auto_protocols_note(
    source: &Path,
    result: Result<Option<AutoProtocolsMigrationReport>, String>,
) -> Vec<LogNote> {
    static FAILURES: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, &'static str>>,
    > = std::sync::LazyLock::new(Default::default);
    let mut failures = FAILURES.lock().unwrap_or_else(|e| e.into_inner());
    let category = result.as_ref().err().map(|e| {
        if e.starts_with("auto_protocols_read_failed:") {
            if e.starts_with("auto_protocols_read_failed:io:") {
                "read_io"
            } else {
                "read_corrupt"
            }
        } else {
            "write"
        }
    });
    if let Some(category) = category {
        if failures.insert(source.to_path_buf(), category) == Some(category) {
            return Vec::new();
        }
    } else {
        failures.remove(source);
    }
    match result {
        Ok(Some(report)) => {
            let mut payload = serde_json::json!({
                "event": "model_library_auto_protocols_migration",
                "cleared": report.cleared,
            });
            // 没有实际清理 ⇒ 没有专用备份 ⇒ **不带 backup 键**(不输出虚假路径)。
            if let Some(backup) = &report.backup {
                payload["backup"] = serde_json::Value::String(backup.display().to_string());
            }
            vec![LogNote::info(payload)]
        }
        Ok(None) => Vec::new(),
        Err(e) => vec![LogNote::failure(
            "model_library_auto_protocols_migration",
            format!("auto protocols migration failed (library file not rewritten); 请备份并修复本机模型库后重试: {e}"),
        )],
    }
}

/// 一次性迁移的测试入口(注入留底路径用;生产只走漏斗 / overview / ensure
/// 的 `_locked` 调用)。
#[cfg(test)]
fn migrate_auto_protocols_with_backup(
    store_path: &Path,
    backup: &Path,
) -> Result<Option<AutoProtocolsMigrationReport>, String> {
    let _guard = STORE_LOCK.lock();
    migrate_auto_protocols_locked(store_path, backup)
}

// ---------------------------------------------------------------------------
// CRUD 核心 v2(provider 语义,2026-10-16 model-provider-hierarchy Task 6)
//
// v1 的条目级 CRUD(normalize_entry / upsert_entry_locked / delete_entry_locked
// / duplicate_endpoint_protocol / ensure_slugs)已随本任务退役:漏斗只读写
// providers。v1 类型与 `entries_of` 仅保留给 v1→v2 迁移的读侧
// (agent_model_sync / gateway 快照 / model_usage / remote_config 已分别由
// Task 8/9/10/11 收编 v2;remote_config 2026-10-17 起经
// `ensure_migrated_v2` 自带迁移触发,见 PR#105 review N-1)。
// ---------------------------------------------------------------------------

/// 库文件是否已是 v2 形态(version == 2,或无 version 但已有 providers 键的
/// 手写文件)。漏斗入口的 v1→v2 迁移之后恒为 true;false 只剩「迁移失败的
/// v1 文件」与「全新空库」两种。2026-10-16(Task 8)起 adopt / sync 引擎
/// 只认 v2:迁移失败的 v1 文件(version == 1)在 adopt_locked / sync_locked
/// 里显式跳过,全新空库按空 providers 正常走 v2 引擎。
fn store_is_v2(store: &serde_json::Map<String, serde_json::Value>) -> bool {
    match store.get("version").and_then(|v| v.as_u64()) {
        Some(1) => false,
        Some(_) => true,
        None => store.contains_key("providers"),
    }
}

/// 写路径守卫:v1 文件(漏斗入口迁移失败的残留)一律拒绝 CRUD ——
/// 在 v1 文件上写 providers 键会产出 v1/v2 混杂文件(sentinel 报错,
/// 下一次命令自然重试迁移)。全新库(无 version)放行,落盘时补 version 2。
fn ensure_store_writable_v2(
    store: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    if store_is_v2(store) || store.get("version").is_none() {
        return Ok(());
    }
    Err("model_library_migration_pending".to_string())
}

fn legacy_auto_protocol_row(model: &serde_json::Map<String, serde_json::Value>) -> bool {
    model.get("source").and_then(|v| v.as_str()) == Some("auto")
        && model
            .get("protocols")
            .and_then(|v| v.as_array())
            .is_some_and(|items| {
                items.len() == 1
                    && matches!(items[0].as_str(), Some("chat" | "openai" | "anthropic"))
            })
}

fn read_editable_store(
    store_path: &Path,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let store =
        validate_library_version(store_path, read_store_with_permissions(store_path, false)?)?;
    ensure_store_writable_v2(&store)?;
    if !store.contains_key(AUTO_PROTOCOLS_MIGRATION_KEY)
        && store
            .get("providers")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .flat_map(|p| {
                p.get("models")
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
            })
            .filter_map(|m| m.as_object())
            .any(legacy_auto_protocol_row)
    {
        return Err("model_library_migration_pending".into());
    }
    Ok(store)
}

fn editor_snapshot_locked(
    store: &serde_json::Map<String, serde_json::Value>,
    id: &str,
) -> Result<ModelProviderEditorSnapshot, String> {
    let provider = providers_of(store)?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or(edits::CONFLICT)?;
    let record = edits::record(store, id)?;
    Ok(ModelProviderEditorSnapshot {
        provider,
        revision: record.revision,
        excluded_model_ids: record.excluded_model_ids.into_iter().collect(),
    })
}

pub(crate) fn read_editor_snapshot(
    path: &Path,
    id: &str,
) -> Result<ModelProviderEditorSnapshot, String> {
    let _guard = STORE_LOCK.lock();
    editor_snapshot_locked(&read_editable_store(path)?, id)
}

/// 发现只读：库版本与认证都从一份短锁内快照取得。不要在锁内调用再次取锁的凭据入口。
pub(crate) fn read_discovery_snapshot(
    path: &Path,
    id: &str,
    keys: &dyn KeyStore,
) -> Result<(ModelProviderEditorSnapshot, Option<String>), String> {
    let _guard = STORE_LOCK.lock();
    let store = read_editable_store(path)?;
    let snapshot = editor_snapshot_locked(&store, id)?;
    let credential = if provider_is_chatgpt_flavor(&snapshot.provider) {
        None
    } else {
        if credential_pending(&store, id) {
            return Err("model_fetch_keychain_failed".into());
        }
        if provider_auth_kind(&snapshot.provider) == "oauth" {
            keys.oauth_access_token(id)
        } else {
            keys.get_for_provider_locked(&snapshot.provider)
        }
        .map_err(|_| "model_fetch_keychain_failed")?
    };
    Ok((snapshot, credential))
}

/// [`list_providers`] 的临界区版本 —— **调用方必须已持有 `STORE_LOCK`**,
/// 且已跑过迁移。所有可复用的内部逻辑都按这个约定命名(`_locked`),好让
/// 编排层把多步操作收进一次临界区(2026-09-10 评审 M3)。
fn list_providers_locked(store_path: &Path) -> Result<Vec<ModelProvider>, String> {
    let store = load_library(store_path)?;
    providers_of(&store)
}

/// 只读列举库 provider(不做迁移 / 登记 / 收敛,也不取 `STORE_LOCK` ——
/// 单次读文件本身是原子的)。`read_entries` 的 v2 对应物;损坏的库照样报错
///(与 list 命令同口径,调用方自行决定降级策略)。Task 10 起是
/// model_usage 用量探测的生产读口。
pub(crate) fn read_providers(store_path: &Path) -> Result<Vec<ModelProvider>, String> {
    let store = load_library(store_path)?;
    providers_of(&store)
}

fn is_valid_entry_id(id: &str) -> bool {
    let Some(hex) = id.strip_prefix("m_") else {
        return false;
    };
    hex.len() == 8
        && hex
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// `p_` + 8 位小写 hex(`is_valid_entry_id` 同形状,前缀区分层级)。
pub(crate) fn is_valid_provider_id(id: &str) -> bool {
    let Some(hex) = id.strip_prefix("p_") else {
        return false;
    };
    hex.len() == 8
        && hex
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// `m_` + 8 位小写 hex(uuid v4 simple 取前 8 位)。
/// 2026-10-16(Task 6):只剩 legacy agent-providers 导入(`import_providers`)
/// 还在铸 v1 entry id —— 导入产物随即被同一临界区内的 v1→v2 迁移换成
/// `p_` provider,该 id 定格进 `legacy_entry_id`。
fn new_entry_id(existing: &[ModelEntry]) -> String {
    loop {
        let id = format!("m_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        if !existing.iter().any(|e| e.id == id) {
            return id;
        }
    }
}

/// spec §3.3:别名 slug 派生(纯函数)。name → 小写 → 非 [a-z0-9] 折 '-' →
/// 折叠、去首尾 '-';空 → None(调用方回退 `kaya/<id>` 形态);
/// 含 claude/anthropic 子串或与 taken 冲突 → 追加 `-<id>` 后缀;最终候选
/// 仍冲突则从 `-2` 递增,不再重复追加 provider id。
/// Task 6 起同时服务 v1 条目(迁移遗留路径)与 v2 模型(name = model id,
/// id = provider id)。
pub fn derive_slug(
    name: &str,
    entry_id: &str,
    taken: &std::collections::HashSet<String>,
) -> Option<String> {
    let mut s = String::new();
    let mut last_dash = false;
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            s.push(c);
            last_dash = false;
        } else if !last_dash && !s.is_empty() {
            s.push('-');
            last_dash = true;
        }
    }
    let s = s.trim_end_matches('-').to_string();
    if s.is_empty() {
        return None;
    }
    // 闸:含 claude/anthropic 子串会被 claude-code 误解析成内置模型(spec §3.3)
    let base = if s.contains("claude") || s.contains("anthropic") || taken.contains(&s) {
        format!("{s}-{entry_id}")
    } else {
        s
    };
    let mut candidate = base.clone();
    let mut suffix = 2;
    while taken.contains(&candidate) {
        candidate = format!("{base}-{suffix}");
        suffix += 1;
    }
    Some(candidate)
}

/// spec §3.3 别名 slug 派生的**库级 backfill**:已有的 slug 原样保留(首次
/// 生成即定格,绝不重算),缺失的按 [`derive_slug`] 派生(model id 为
/// name,provider id 为后缀锚)。`taken` 由调用方从全库已有 slug 构建,
/// 本函数先把入参里已有的 slug 全部计入,再逐个补 None —— 因此跨 provider
/// 的唯一性全局成立。纯 CJK / 符号 model id 派生为空时保持 None(别名
/// 回退 `kaya/<id>` 形态)。
pub fn ensure_model_slugs(
    providers: &mut [ModelProvider],
    taken: &mut std::collections::HashSet<String>,
) {
    for provider in providers.iter_mut() {
        for model in provider.models.iter() {
            if let Some(slug) = &model.slug {
                taken.insert(slug.clone());
            }
        }
        for model in provider.models.iter_mut() {
            if model.slug.is_some() {
                continue;
            }
            if let Some(slug) = derive_slug(&model.id, &provider.id, taken) {
                model.slug = Some(slug.clone());
                taken.insert(slug);
            }
        }
    }
}

/// (provider, model) 的对外别名(2026-10-16 Task 8,v2 语义):model 级
/// slug 优先;slug 缺失回退 legacy 形态 `kaya/<legacy_entry_id>`(迁移来的
/// provider,legacy 别名永久连续);全新 provider 无 slug 再回退
/// `kaya/<provider_id>`。sync 期望形态 / adoption 认领 / 扩列目录共用这
/// 一份拼装(单一来源;Task 9 起网关路由快照的别名段也取自它)。
/// (v1 `entry_alias` 已于 Task 9 随网关路由 v2 化删除。)
pub fn provider_model_alias(provider: &ModelProvider, model: &ProviderModel) -> String {
    match (&model.slug, &provider.legacy_entry_id) {
        (Some(s), _) => format!("kaya/{s}"),
        (None, Some(m_id)) => format!("kaya/{m_id}"),
        (None, None) => format!("kaya/{}", provider.id),
    }
}

/// sentinel 插值负载钳制(2026-10-07 发版 review M3):id / wire / thinking /
/// vision 是 IPC 入参里的用户输入,无长度上限,异常 client 可让超长串进
/// toast / app_log;统一钳到 64 字符(chars 不切半个字符)。
/// `pub(crate)`:model_discovery 的 `model_provider_not_found` 同形复用。
pub(crate) fn clamp_sentinel_payload(s: &str) -> String {
    s.chars().take(64).collect()
}

/// 「空 api_key」的归一化:`trim` 后为空一律按没有 key(旧语义 = 保留现有
/// key,`clear_api_key` 见 [`upsert_provider_locked`])。
fn normalize_api_key(api_key: Option<String>) -> Option<String> {
    api_key
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
}

/// provider 级 extra_headers **归一 + 校验**(spec 2026-10-20 批次一 Task 1):
///   - 头名:`trim` + `to_ascii_lowercase`;空名丢弃;
///   - 头名:RFC 7230 tchar + 长度上限(64);非 ASCII / 分隔符拒;
///   - 头名落入 [`kaya_core::gateway::upstream::is_reserved_extra_header_name`]
///     保留名表(鉴权两兄弟 + 逐跳头 + host + proxy-* 前缀)拒 —— 这些头
///     由网关重写或逐跳剥离,允许用户注入只会被静默吞掉或串鉴权;
///   - 头值:≤512 字节 + 不含控制字符(动态哨兵 `$KAYA_SESSION_FINGERPRINT`
///     走单独的注入期求值,值校验仅做字符集合与长度,不在此处展开);
///   - **归一后同名视为同一头**:重复(用户提交 `"x-foo"` + `"X-Foo"` 被归一
///     到同 key)以 `model_provider_extra_header_duplicate` 哨兵拒 —— 防止
///     Task 2 网关注入时双发不同大小写头。
/// 错误一律 sentinel 形态 `model_provider_extra_header_*`,payload 只带头名。
fn normalize_extra_headers(
    headers: &mut std::collections::BTreeMap<String, String>,
) -> Result<(), String> {
    let mut normalized: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    for (raw_name, value) in headers.iter() {
        let n = raw_name.trim().to_ascii_lowercase();
        // 空名丢弃(允许:用户清空条目 → drop,不入库)。
        if n.is_empty() {
            continue;
        }
        // RFC 7230 tchar + 长度上限。归一后字母只会是 a..=z,A..=Z 不可达;
        // 保留它仅做防御性兜底,跟 7230 字符集合表述一致。
        let name_ok = n.len() <= 64
            && n.bytes().all(|b| {
                matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                        | b'0'..=b'9'
                        | b'a'..=b'z'
                        | b'A'..=b'Z'
                )
            });
        if !name_ok {
            return Err(format!(
                "model_provider_extra_header_name_invalid:{}",
                clamp_sentinel_payload(&n)
            ));
        }
        if kaya_core::gateway::upstream::is_reserved_extra_header_name(&n) {
            return Err(format!(
                "model_provider_extra_header_reserved:{}",
                clamp_sentinel_payload(&n)
            ));
        }
        if value.len() > 512 || value.chars().any(char::is_control) {
            return Err(format!(
                "model_provider_extra_header_value_invalid:{}",
                clamp_sentinel_payload(&n)
            ));
        }
        // 2026-10-21(final fix wave · review M3):值里的**占位符形态**
        // (占位 token `kayagw_` / 网关别名 `kaya/`)在落库时就拒 —— 网关
        // 的占位符硬断言(request 期)会让该 provider 的**每个**请求都
        // 502(opaque)。fail-closed 是对的,但要**早且精确**:落库期拒 +
        // 固定哨兵,而不是等到请求期炸出一个不透明的 502。
        if kaya_core::gateway::upstream::value_has_placeholder_shape(value) {
            return Err(format!(
                "model_provider_extra_header_value_placeholder:{}",
                clamp_sentinel_payload(&n)
            ));
        }
        // 归一后已存在同名 → 重复,拒(防止 Task 2 注入时双发不同大小写头)。
        if normalized.contains_key(&n) {
            return Err(format!(
                "model_provider_extra_header_duplicate:{}",
                clamp_sentinel_payload(&n)
            ));
        }
        normalized.insert(n, value.clone());
    }
    *headers = normalized;
    Ok(())
}

/// kimi-code 官方能力词表(spec 2026-10-20 §7.1)子集;空表 = 「派生规则
/// 全权」(投影时与「恒含 tool_use + vision 有效 on 追加 image_in」的派生
/// 规则并入)。
const KIMI_CAPABILITY_WORDS: [&str; 6] = [
    "thinking",
    "always_thinking",
    "image_in",
    "video_in",
    "audio_in",
    "tool_use",
];

/// 模型级 capabilities 校验:取自 [`KIMI_CAPABILITY_WORDS`] 闭集合。
/// 错误一律 sentinel 形态 `model_provider_model_capability_invalid`。
fn validate_model_capabilities(capabilities: &[String]) -> Result<(), String> {
    for c in capabilities {
        if !KIMI_CAPABILITY_WORDS.contains(&c.as_str()) {
            return Err(format!(
                "model_provider_model_capability_invalid:{}",
                clamp_sentinel_payload(c)
            ));
        }
    }
    Ok(())
}

/// 思考词条判定(单一来源):`capabilities` 词表里的思考词。
fn is_thinking_capability(c: &str) -> bool {
    c == "thinking" || c == "always_thinking"
}

/// 模型思考能力的统一判定(2026-10-22,Thinking Effort 可见性;
/// 2026-10-22 review 修复:三态化 —— 显式声明可表达**否定**)。
///
/// 优先级链(自上而下,首个命中即返回):
/// 1. `model.thinking` —— **用户显式声明**。`Some(true)` / `Some(false)`
///    都直接生效(显式 false = 用户说「这个模型不支持思考」,压过目录
///    蒸馏的 reasoning 标记 —— 渠道实况与官方标记可能不同,用户既然
///    显式关掉了,兜底不得再把它推回 true);
/// 2. `capabilities` 含 `thinking` / `always_thinking` —— 显式声明
///    (kimi 词表);
/// 3. `thinking_efforts` 非空 —— 用户手填了档位即声明该模型能思考
///    (2026-10-24,与 models.dev「有 reasoning_options 即 reasoning」同口径);
/// 4. 目录蒸馏的 `reasoning` 标记(`catalog_provider_for` = preset 优先、
///    端点反查兜底,provider 级,与 context_window 回填同口径);
/// 5. false。
///
/// 消费方:网关目录行「思考」徽标(`gateway_tauri::catalog_row_meta`)、
/// 配置优化事实底座(`agent_config_optimize_tauri::resolve_model_metadata`)、
/// kimi 条目投影(`agent_model_sync::projection_capabilities`)。三处共用
/// 同一推导,避免「徽标说支持、分析说不知道、写进 kimi 的条目又没有」的
/// 三面漂移。
#[cfg(test)]
pub(crate) fn model_supports_thinking(provider: &ModelProvider, model: &ProviderModel) -> bool {
    model_supports_thinking_with_catalog(
        model,
        crate::model_discovery::catalog_provider_for(provider),
    )
}

/// 与 [`model_supports_thinking`] 同语义,但接受**已解析的目录条目**。
///
/// 2026-10-22 review S1-2:目录反查(`catalog_provider_for`)对没有
/// `preset_id` 的 provider 要走 `catalog::match_by_base_url` —— 对整份
/// 目录逐条归一化 base_url(内含 `Url::parse`),单次约 200-400 次 URL
/// 解析。逐模型重复反查会把这条热路径放大一个数量级。调用方在
/// **provider 级**解析一次目录条目后,把结果传下来即可。
pub(crate) fn model_supports_thinking_with_catalog(
    model: &ProviderModel,
    catalog: Option<&'static kaya_core::catalog::CatalogProvider>,
) -> bool {
    // 1. 显式声明(可表达否定)—— 最高优先级。
    if let Some(v) = model.thinking {
        return v;
    }
    // 2. capabilities 词表。
    if model.capabilities.iter().any(|c| is_thinking_capability(c)) {
        return true;
    }
    // 3. 显式声明的思考档位(2026-10-24):用户手填了档位 = 声明这个模型
    //    能思考(与 models.dev「有 reasoning_options 即 reasoning」同口径)。
    //    `thinking = Some(false)` 已在第 1 步返回,不会被这里推翻。
    if !model.thinking_efforts.is_empty() {
        return true;
    }
    // 4. 目录蒸馏兜底。
    catalog.is_some_and(|cp| cp.thinking_for_model(&model.id))
}

/// 思考档位闭集合(2026-10-24):kimi `support_efforts` / codex
/// `model_reasoning_effort` / claude `effort` 三家词表的并集,按**由弱到强**
/// 定序(写库时按此顺序归一,UI 与投影共用同一顺序)。
///
/// `none` / `default` 这类「非档位」值在蒸馏期就丢弃
/// (`scripts/fetch-provider-catalog.mjs`),进不了本词表。
pub(crate) const THINKING_EFFORT_WORDS: [&str; 7] =
    ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

/// 模型级思考档位归一 + 校验(写盘漏斗用,`normalize_provider` 内调):
/// 小写 + trim + 去空 + 按 [`THINKING_EFFORT_WORDS`] 定序去重;词表外一律
/// 拒绝(`model_provider_model_thinking_effort_invalid:<word>`)。
///
/// `thinking = Some(false)` 时档位整体清空 —— 显式关闭思考却留着档位是
/// 自相矛盾行,投影侧也不该再写档位键。
///
/// `thinking_default` 必须落在归一后的档位集合内
/// (`model_provider_model_thinking_default_invalid:<value>`);空串归一为
/// None(未指定)。
fn normalize_thinking_efforts(model: &mut ProviderModel) -> Result<(), String> {
    if model.thinking == Some(false) {
        model.thinking_efforts.clear();
        model.thinking_default = None;
        return Ok(());
    }
    let mut declared: Vec<String> = model
        .thinking_efforts
        .iter()
        .map(|e| e.trim().to_lowercase())
        .filter(|e| !e.is_empty())
        .collect();
    for e in &declared {
        if !THINKING_EFFORT_WORDS.contains(&e.as_str()) {
            return Err(format!(
                "model_provider_model_thinking_effort_invalid:{}",
                clamp_sentinel_payload(e)
            ));
        }
    }
    declared.sort_by_key(|e| {
        THINKING_EFFORT_WORDS
            .iter()
            .position(|w| w == e)
            .unwrap_or(usize::MAX)
    });
    declared.dedup();
    model.thinking_default = model
        .thinking_default
        .take()
        .map(|d| d.trim().to_lowercase())
        .filter(|d| !d.is_empty());
    if let Some(default) = &model.thinking_default {
        if !declared.iter().any(|e| e == default) {
            return Err(format!(
                "model_provider_model_thinking_default_invalid:{}",
                clamp_sentinel_payload(default)
            ));
        }
    }
    model.thinking_efforts = declared;
    Ok(())
}

/// 有效思考档位(读路径):思考能力无效 → 空;显式声明非空 → 显式;否则
/// 回退目录蒸馏的 `thinking_efforts`(models.dev `reasoning_options`)。
///
/// 与 [`model_supports_thinking_with_catalog`] 同一条纪律 —— 未知 ≠ 不支持:
/// 两侧都空只表示「不知道这个模型认哪些档位」,投影侧不写任何档位键。
pub(crate) fn effective_thinking_efforts_with_catalog(
    model: &ProviderModel,
    catalog: Option<&'static kaya_core::catalog::CatalogProvider>,
) -> Vec<String> {
    if !model_supports_thinking_with_catalog(model, catalog) {
        return Vec::new();
    }
    if !model.thinking_efforts.is_empty() {
        return model.thinking_efforts.clone();
    }
    catalog
        .map(|cp| cp.thinking_efforts_for_model(&model.id))
        .unwrap_or_default()
}

/// 读路径收口:给每个模型行填上 `effective_thinking`(有效值)。
///
/// **只用于返回给前端的路径** —— 写盘路径一律走 `providers_of` +
/// `normalize_provider`(后者强制把 `effective_thinking` 置 None,
/// 保证算出来的副本永不落盘)。
pub(crate) fn fill_effective_thinking(providers: &mut [ModelProvider]) {
    for provider in providers.iter_mut() {
        // 每个 provider 只反查一次目录条目(2026-10-22 review S1-2)。
        let catalog = crate::model_discovery::catalog_provider_for(provider);
        // 先按不可变引用一次算完全部有效值,再整体写回 —— 推导要读
        // model、写回又要可变借用,分两趟避免逐模型 clone(读路径在每次
        // 库列表 / 每个 LibraryOp 都跑,分配不该白花)。
        let computed: Vec<(bool, Vec<String>)> = provider
            .models
            .iter()
            .map(|model| {
                (
                    model_supports_thinking_with_catalog(model, catalog),
                    effective_thinking_efforts_with_catalog(model, catalog),
                )
            })
            .collect();
        for (model, (effective, efforts)) in provider.models.iter_mut().zip(computed) {
            model.effective_thinking = Some(effective);
            model.effective_thinking_efforts = efforts;
        }
    }
}

/// 读路径收口(按值版):返回填好 `effective_thinking` 的 provider 列表。
pub(crate) fn providers_for_read(mut providers: Vec<ModelProvider>) -> Vec<ModelProvider> {
    fill_effective_thinking(&mut providers);
    providers
}

/// 显式关闭思考时,`capabilities` 里的思考词条必须摘掉。
///
/// `capabilities` 是**投影产物**(在线发现按目录蒸馏预填),它不能推翻
/// 用户在详情页的显式关闭 —— 否则「控件显示未勾选、但 kimi 条目仍声明
/// thinking、状态栏仍显示思考档位」,正是 2026-10-22 review 要修的矛盾。
/// 显式 `Some(true)` / `None` 时原样返回(词表是合法的显式声明通道)。
pub(crate) fn capabilities_without_thinking(model: &ProviderModel) -> Vec<String> {
    if model.thinking == Some(false) {
        model
            .capabilities
            .iter()
            .filter(|c| !is_thinking_capability(c))
            .cloned()
            .collect()
    } else {
        model.capabilities.clone()
    }
}

/// 就地版(写盘漏斗用):与 [`capabilities_without_thinking`] 同规则 ——
/// 显式关闭思考(`thinking = Some(false)`)时摘掉 `capabilities` 里的
/// 思考词条,库里不留「thinking=false 但 capabilities 声明 thinking」的
/// 自相矛盾行(2026-10-22 review S1-3)。
fn strip_thinking_capabilities_in_place(model: &mut ProviderModel) {
    if model.thinking == Some(false) {
        model.capabilities.retain(|c| !is_thinking_capability(c));
    }
}

/// 2026-10-28(OpenAI ChatGPT 订阅固定契约):ChatGPT provider 的**固定协议契约** ——
/// 三端点规范为目录 preset 的 canonical base_url、enabled = true,openai
/// 切片 wire 恒 "responses"(ChatGPT 上游只说 Responses;四家 Agent 的
/// Chat / Anthropic 入站经适配转成 Responses)。
///
/// 写盘漏斗强制这条契约:草稿把端点改坏(改 base_url / 停用 / wire 改
/// chat)后保存,必须被规范回 canonical —— 否则 IPC 手工草稿 / 前端漂移能
/// 把「四家 Agent 经网关适配」的前提改坏(路由 404 / 协议 400)。
///
/// 事实源 = 目录 preset 的三端点(overlay 声明);core **不按 host 猜** ——
/// 只有目录**显式**声明 ChatGPT upstream flavor 的 preset 走这条(判据 =
/// [`provider_is_chatgpt_flavor`])。openai API Key preset 与普通 Responses
/// provider 一概不受影响。
///
/// 只规范端点契约本身:chat extras(thinking / 上下文条数 / reasoning_model)
/// 与用户其它 provider / model 字段原样保留。
///
/// `pub(crate)`:网关目录投影侧的测试也走这条(「草稿改坏 → 漏斗规范 →
/// 投影仍服务四家 Agent」是同一条链)。
pub(crate) fn enforce_chatgpt_upstream_contract(provider: &mut ModelProvider) {
    if !provider_is_chatgpt_flavor(provider) {
        return;
    }
    let Some(preset) = provider
        .preset_id
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    else {
        return;
    };
    let Some(entry) = kaya_core::catalog::find(preset) else {
        return;
    };
    let (Some(chat_ep), Some(anthropic_ep), Some(openai_ep)) = (
        entry.endpoints.chat.as_ref(),
        entry.endpoints.anthropic.as_ref(),
        entry.endpoints.openai.as_ref(),
    ) else {
        // 目录缺端点(不该发生)→ 无 canonical 可依,保持草稿原样。
        return;
    };
    let chat = provider.chat.get_or_insert_with(|| ChatEndpointV2 {
        base_url: String::new(),
        reasoning_model: None,
        thinking: "auto".to_string(),
        max_context_messages: None,
        enabled: true,
    });
    chat.base_url = chat_ep.base_url.clone();
    chat.enabled = true;
    // 2026-11-21(Responses→Chat):ChatGPT 固定契约恒走原生 Responses ——
    // 模型级「Responses 走 Chat」偏好对 ChatGPT **无效**,写盘漏斗复位
    // 该键(保存成功、键不落盘),选路永不把 ChatGPT 改向 Chat 适配。
    for m in &mut provider.models {
        m.responses_via_chat = false;
    }
    let anthropic = provider
        .anthropic
        .get_or_insert_with(|| ProviderEndpointV2 {
            base_url: String::new(),
            wire: "chat".to_string(),
            enabled: true,
        });
    anthropic.base_url = anthropic_ep.base_url.clone();
    anthropic.enabled = true;
    let openai = provider.openai.get_or_insert_with(|| ProviderEndpointV2 {
        base_url: String::new(),
        wire: "chat".to_string(),
        enabled: true,
    });
    openai.base_url = openai_ep.base_url.clone();
    openai.enabled = true;
    // ChatGPT 上游只说 Responses:wire 恒 "responses"(协议契约常量 —— 目录
    // 条目声明的也是这个值)。
    openai.wire = "responses".to_string();
}

/// 校验 + 归一化一个 provider(trim / id 形状 / legacy_entry_id 形状 /
/// 端点非空 / thinking、wire、vision、protocols 取值集合 / 模型级查重 /
/// 垃圾输入闸)。
/// `normalize_entry` 的 v2 平移(编排层 `mutate_library` 在 STORE_LOCK 临界区
/// 内调它)。
///
/// 错误一律 sentinel 形态 `model_provider_*`,前端经 `localizeAgentError`
/// 映射 i18n;**不带** base_url / key 等用户输入本体,只带协议名 / 字段名 /
/// 非法枚举值。
fn normalize_provider(mut provider: ModelProvider) -> Result<ModelProvider, String> {
    provider.name = provider.name.trim().to_string();
    provider.preset_id = provider
        .preset_id
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());
    // ChatGPT 订阅的固定协议契约(2026-10-28):在**端点完整性 / 语法校验
    // 之前**规范回 canonical —— 草稿把 base_url 改坏(空串 / 非法 URL)或
    // 停用切片时,应当被纠正而不是被拒(契约固定,不存在「配错」这一说)。
    enforce_chatgpt_upstream_contract(&mut provider);
    // legacy_entry_id 形状闸(2026-10-18 发版 review B-I-1):该字段只应是
    // v1 迁移定格的 `m_`+8hex 形态 —— 任意值(如 "deepseek")会在网关
    // legacy 解析(先于 slug 分支)遮蔽同字面 slug 的别名空间,空串会铸出
    // 畸形别名 `kaya/`;非法值一律滤为 None(前端 legacy 草稿路径发的合法
    // m_ id 不受影响)。更新分支对存量值定格保留(见 upsert),本闸只收
    // upsert 入库形态。
    provider.legacy_entry_id = provider
        .legacy_entry_id
        .take()
        .filter(|v| is_valid_entry_id(v));
    // slug 由服务端定格(upsert 时保留既有值 / 为新模型派生),客户端入参
    // 一律忽略 —— 否则 wire 入参可绕过 §3.3 的闸词 / 去重规则注入任意别名。
    for m in &mut provider.models {
        m.id = m.id.trim().to_string();
        m.slug = None;
        // `effective_thinking` 是**读路径算出来的有效值**(见
        // `model_supports_thinking`),写盘漏斗强制清空 —— 库里只留用户
        // 显式声明的 `thinking`,算出来的副本永不落盘(否则用户改了显式
        // 声明后,库里那份副本就是脏数据)。
        m.effective_thinking = None;
        // 有效档位同样是读路径算出来的(见 `effective_thinking_efforts_with_catalog`)
        // —— 与 `effective_thinking` 同一条纪律,永不落盘。
        m.effective_thinking_efforts.clear();
        // 显式关闭思考时,`capabilities` 里的思考词条一并摘掉
        // (2026-10-22 review S1-3:写盘漏斗单点收口,库里不留
        // 「thinking=false 但 capabilities 声明 thinking」的自相矛盾行)。
        strip_thinking_capabilities_in_place(m);
        // 上下文窗口防呆(2026-10-21 review M-C):< 1K 的值必然是误输
        // (真实上下文窗口没有 < 1K 的;前端编辑控件同口径拒绝),归一为
        // None(未知 = 下游回退缺省常量)—— 不让 0 / 小值经
        // `max_context_size` 写进 agent 配置。
        if m.context_window.is_some_and(|v| v < 1024) {
            m.context_window = None;
        }
        // 输出上限防呆(2026-10-21 review 阻塞修复):0 是「未知」被误填的
        // 形态(opencode `limit.output` 写 0 会被当 max_tokens clamp 掐死
        // 生成),归一为 None(下游回退保守缺省)。
        if m.max_output_tokens == Some(0) {
            m.max_output_tokens = None;
        }
    }
    if let Some(chat) = &mut provider.chat {
        chat.base_url = chat.base_url.trim().to_string();
        chat.thinking = chat.thinking.trim().to_string();
        if let Some(r) = &mut chat.reasoning_model {
            *r = r.trim().to_string();
        }
    }
    for ep in [&mut provider.anthropic, &mut provider.openai]
        .into_iter()
        .flatten()
    {
        ep.base_url = ep.base_url.trim().to_string();
        ep.wire = ep.wire.trim().to_lowercase();
        // 空串 = 未声明(旧前端 / 手工编辑)→ 落定到缺省值。
        if ep.wire.is_empty() {
            ep.wire = "chat".to_string();
        }
    }
    // anthropic 不消费 wire:不落盘(序列化时 chat 本就跳过)。
    if let Some(ep) = &mut provider.anthropic {
        ep.wire = "chat".to_string();
    }
    if let Some(ep) = &provider.openai {
        if !matches!(ep.wire.as_str(), "chat" | "responses" | "both") {
            return Err(format!(
                "model_provider_wire_invalid:{}",
                clamp_sentinel_payload(&ep.wire)
            ));
        }
    }
    // auth_kind 三态取值锁死(2026-10-17 review I-3 的 Task 3 三态化,
    // 与 wire / thinking / vision / protocols 同口径):None = 未声明;
    // Some 空白 = 未声明(同前「空白 = 缺省」口径);其余非法值拒绝 ——
    // 手改 / 异常 client 落的任意串会让 Phase 3 的 OAuth 消费方踩到未
    // 定义分支。归一后**保留** Some("api_key"):显式切换语义在
    // `upsert_provider_locked` 的三态合并里消费,持久化前才落回 None。
    provider.auth_kind = provider
        .auth_kind
        .map(|kind| kind.trim().to_lowercase())
        .filter(|kind| !kind.is_empty());
    if let Some(kind) = provider.auth_kind.as_deref() {
        if !matches!(kind, "api_key" | "oauth") {
            return Err(format!(
                "model_provider_auth_kind_invalid:{}",
                clamp_sentinel_payload(kind)
            ));
        }
    }
    if !provider.id.is_empty() && !is_valid_provider_id(&provider.id) {
        return Err(format!(
            "model_provider_id_invalid:{}",
            clamp_sentinel_payload(&provider.id)
        ));
    }
    if provider.name.is_empty() {
        return Err("model_provider_name_empty".into());
    }
    // 启用切片的 base_url 语法校验(同 v1:scheme 限 http/https 且必须有
    // host);停用切片保留原值不验(E53 同口径)。
    fn check_base_url(proto: &str, base_url: &str) -> Result<(), String> {
        let ok = url::Url::parse(base_url)
            .map(|u| {
                matches!(u.scheme(), "http" | "https")
                    && u.host_str().is_some_and(|h| !h.is_empty())
            })
            .unwrap_or(false);
        if !ok {
            return Err(format!("model_provider_invalid_base_url:{proto}"));
        }
        Ok(())
    }
    if let Some(chat) = &provider.chat {
        if chat.enabled {
            if chat.base_url.is_empty() {
                return Err("model_provider_endpoint_incomplete:chat:base_url".into());
            }
            check_base_url("chat", &chat.base_url)?;
        }
        if !matches!(chat.thinking.as_str(), "auto" | "on" | "off") {
            return Err(format!(
                "model_provider_thinking_invalid:{}",
                clamp_sentinel_payload(&chat.thinking)
            ));
        }
    }
    for (proto, ep) in [
        ("anthropic", &provider.anthropic),
        ("openai", &provider.openai),
    ] {
        let Some(ep) = ep else { continue };
        if !ep.enabled {
            continue; // 停用切片:保留原值,不做完整性校验(同 chat)
        }
        if ep.base_url.is_empty() {
            return Err(format!(
                "model_provider_endpoint_incomplete:{proto}:base_url"
            ));
        }
        check_base_url(proto, &ep.base_url)?;
    }
    // 模型级校验:id 非空 + 同 provider 内按 id 查重(唯一的模型级查重面);
    // vision 三态与 protocols 取值集合锁死(同 v1 thinking/wire 先例)。
    let mut seen_models = std::collections::HashSet::new();
    // 「Responses 走 Chat」偏好(2026-11-21):普通供应商显式 `true`
    // 必须有可服务的 Chat 切片且模型覆盖 openai 协议,否则保存拒绝 —
    // 否则库里会落下一个选路必然 400 的非法组合(选路侧对绕过漏斗的
    // 手改库按「无切片」fail-closed,不回原生)。ChatGPT 订阅的偏好键
    // 已在上方契约规范化复位,不参与本闸。provider 级判定在循环外先取
    // 值(循环内对 models 持有可变借用)。
    let is_chatgpt = provider_is_chatgpt_flavor(&provider);
    let chat_slice_available = crate::agent_model_sync::gateway_chat_base_url(&provider).is_some();
    for m in &mut provider.models {
        if m.id.is_empty() {
            return Err("model_provider_model_id_empty".into());
        }
        if !seen_models.insert(m.id.clone()) {
            return Err(format!(
                "model_provider_duplicate_model:{}",
                clamp_sentinel_payload(&m.id)
            ));
        }
        m.vision = m
            .vision
            .take()
            .map(|v| v.trim().to_lowercase())
            .filter(|v| !v.is_empty());
        if let Some(v) = &m.vision {
            if !matches!(v.as_str(), "auto" | "on" | "off") {
                return Err(format!(
                    "model_provider_vision_invalid:{}",
                    clamp_sentinel_payload(v)
                ));
            }
        }
        for proto in &m.protocols {
            if !matches!(proto.as_str(), "chat" | "anthropic" | "openai") {
                return Err(format!(
                    "model_provider_model_protocol_invalid:{}",
                    clamp_sentinel_payload(proto)
                ));
            }
        }
        // capabilities:trim + 空过滤 + 排序去重 + 取值集合锁死(同 vision /
        // protocols 先例)。sort + dedup 给定稳定的顺序,跨 Task 2+ 投影避免
        // 「同输入不同顺序」类假象;词表本身闭集合,顺序无语义。
        let mut caps: Vec<String> = m
            .capabilities
            .iter()
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .collect();
        caps.sort();
        caps.dedup();
        validate_model_capabilities(&caps)?;
        m.capabilities = caps;
        // 思考档位归一 + 校验(2026-10-24):闭集合 + 按强度定序;
        // `thinking = Some(false)` 时整体清空,`thinking_default` 必须在
        // 归一后的集合内。
        normalize_thinking_efforts(m)?;
        // 「Responses 走 Chat」偏好(2026-11-21)写入闸:普通供应商显式
        // `true` 必须有可服务的 Chat 切片且模型覆盖 openai 协议,否则
        // 保存拒绝(见循环前注释)。
        if m.responses_via_chat
            && !is_chatgpt
            && (!model_protocol_covers(m, "openai") || !chat_slice_available)
        {
            return Err("model_provider_responses_via_chat_unavailable".into());
        }
    }
    // provider 级 extra_headers 归一 + 校验(spec 2026-10-20 批次一 Task 1):
    // 头名 trim + 小写 + 保留名 + 头值三轮闸;归一后同名重复拒;空表合法
    // (序列化跳过,读回 undefined)。
    normalize_extra_headers(&mut provider.extra_headers)?;
    // 垃圾输入闸(Task 6,Task 5 review 移交项 b):零模型 **且** 零启用端点
    // 的 provider 没有可用出口也没有可绑定对象,是垃圾输入,拒。
    // 有启用端点但零模型 = 「模型清单尚未拉取」的中间态
    // (models_fetched_at / models_fetch_error 字段为此而存在),放行;
    // 有模型但零启用端点 = 端点待补,同样放行(绑定校验会拦)。
    let any_enabled = provider.chat.as_ref().is_some_and(|c| c.enabled)
        || provider.anthropic.as_ref().is_some_and(|e| e.enabled)
        || provider.openai.as_ref().is_some_and(|e| e.enabled);
    if provider.models.is_empty() && !any_enabled {
        return Err("model_provider_empty".into());
    }
    Ok(provider)
}

/// keychain 读失败的降级留痕(fail-closed 查重的配套):事件名与 sentinel
/// 前缀同名,payload 只带 provider id 与错误消息,绝不带 key 本体。
fn key_unverifiable_note(notes: &mut Vec<LogNote>, provider_id: &str, err: &str) {
    notes.push(LogNote::warn(serde_json::json!({
        "event": "model_provider_key_unverifiable",
        "provider_id": provider_id,
        "message": format!("read keychain key failed: {err}"),
    })));
}

/// provider 启用切片的 trim 后 base_url 集(查重比较键;停用切片不参与,
/// 与 normalize_provider 的完整性校验口径一致)。
fn provider_base_url_set(p: &ModelProvider) -> std::collections::BTreeSet<String> {
    let mut set = std::collections::BTreeSet::new();
    if let Some(c) = p.chat.as_ref().filter(|c| c.enabled) {
        set.insert(c.base_url.trim().to_string());
    }
    for ep in [&p.anthropic, &p.openai].into_iter().flatten() {
        if ep.enabled {
            set.insert(ep.base_url.trim().to_string());
        }
    }
    set
}

/// upsert 查重(provider 级,2026-10-16 Task 6;2026-10-19 多账号放开):
/// 1. ~~preset 碰撞~~(已删除):preset 只是目录来源标记,同一供应商的多个
///    账号可以各加一条(preset_id 相同不再拒);
/// 2. **base_url 集 + key 碰撞**:另一条 provider 的启用切片 base_url 集与
///    本条全同(**且非空** —— 两条都没启用端点的中间态不算重复)、且 trim 后
///    keychain key 也相同(两侧皆空视为相同)→ 拒。key 不同 = 同供应商的
///    不同账号,放行(2026-10-12 多账号语义平移到 provider 级)。
/// 3. **OAuth 条目不参与本查重**(2026-10-28):生效 auth_kind = oauth 时
///    直接放行 —— OAuth 的 token / account_id 按 provider id 隔离,写锁内
///    没有可安全比较的**账号身份**,「双方都无 API key」不等于同账号。
///    ChatGPT 订阅尤其如此:固定契约让每个账号的端点集完全相同,不跳过
///    查重就等于第二个账号永远存不进去。
///
/// 本 provider 侧比对的 key 是「**写入生效后**的值」:`api_key` 非空 = 新值;
/// `clear_api_key` = 空;否则 = keychain 里的现状值 —— 于是「事后只改 key
/// 把两条拉平」也在同一闸内被拦,不存在绕过 upsert 的改 key 旁路。
///
/// **生效 auth_kind** 的取法(与 `upsert_provider_locked` 的三态合并同口径):
/// 入参 `Some(kind)` = 用户显式切换;入参 `None` = 前端草稿未回传 → 从**同 id
/// 既有 provider** 保留值补齐;都没有 = 读侧缺省 api_key。判定**不读
/// token、不做 keychain I/O**(OAuth 分支在读 keychain 之前就早退)。
///
/// keychain 读失败 → Err(fail-closed:sentinel `model_provider_key_unverifiable`;
/// 读不出对方 key 就无法证明不是同账号;错误绝不带 key 本体;根因留痕见
/// `key_unverifiable_note`)。无 base_url 集碰撞时**一次 keychain 读都没有**
///(常见路径零新增失败面)。
///
/// 坏 provider(读不进 ModelProvider,见 `providers_of`)不参与比较 ——
/// 解析不出端点值,无从判重。
fn duplicate_provider(
    provider: &ModelProvider,
    providers: &[ModelProvider],
    provider_id: &str,
    api_key: Option<&str>,
    clear_api_key: bool,
    keys: &dyn KeyStore,
    notes: &mut Vec<LogNote>,
) -> Result<Option<String>, String> {
    // ① preset_id 碰撞闸已删除(2026-10-19 多账号):同供应商多账号是
    //    一等用例,真·重复完全由 ②③(base_url 集 + key)兜底。
    // ①' OAuth 条目直接放行(2026-10-28):账号身份不可比,不做同账号去重。
    if effective_auth_kind(provider, providers, provider_id) == "oauth" {
        return Ok(None);
    }
    // ② base_url 集碰撞;空集不参与(两条无启用端点的中间态不算重复)。
    let new_set = provider_base_url_set(provider);
    if new_set.is_empty() {
        return Ok(None);
    }
    let collides = providers
        .iter()
        .any(|p| p.id != provider_id && provider_base_url_set(p) == new_set);
    if !collides {
        return Ok(None);
    }
    // ③ 写入生效后的本条 key(碰撞判定的第三元)。
    let new_key = match (api_key, clear_api_key) {
        (Some(k), _) => Some(k.to_string()),
        (None, true) => None,
        (None, false) => keys.get(&api_key_name(provider_id)).map_err(|e| {
            key_unverifiable_note(notes, provider_id, &e);
            "model_provider_key_unverifiable".to_string()
        })?,
    };
    let new_key = new_key.as_deref().map(str::trim).filter(|k| !k.is_empty());
    for other in providers
        .iter()
        .filter(|p| p.id != provider_id && provider_base_url_set(p) == new_set)
    {
        let other_key = keys.get(&api_key_name(&other.id)).map_err(|e| {
            key_unverifiable_note(notes, &other.id, &e);
            "model_provider_key_unverifiable".to_string()
        })?;
        let other_key = other_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty());
        if new_key == other_key {
            return Ok(Some("model_provider_duplicate_base_urls".to_string()));
        }
    }
    Ok(None)
}

/// 本次写入**生效后**的 auth_kind(2026-10-28):入参 `Some(kind)` = 用户
/// 显式切换;入参 `None` = 前端草稿未回传(前端只在用户显式切换时才回传)
/// → 从**同 id 既有 provider** 保留值补齐;都没有 = 读侧缺省 `api_key`。
///
/// 与 `upsert_provider_locked` 里的三态合并**同口径**(同一处语义的两个
/// 消费者:查重闸与持久化归一),避免「查重按 api_key 判、落盘按 oauth 存」
/// 的错位。纯内存读,零 keychain I/O。
fn effective_auth_kind(
    provider: &ModelProvider,
    providers: &[ModelProvider],
    provider_id: &str,
) -> String {
    let norm = |kind: Option<&str>| -> Option<String> {
        kind.map(str::trim)
            .filter(|k| !k.is_empty())
            .map(|k| k.to_lowercase())
    };
    norm(provider.auth_kind.as_deref())
        .or_else(|| {
            providers
                .iter()
                .find(|p| p.id == provider_id)
                .and_then(|p| norm(p.auth_kind.as_deref()))
        })
        .unwrap_or_else(|| "api_key".to_string())
}

/// 显式切到 oauth 的落库校验(Phase 3 Task 3):入参 `Some("oauth")` 必须
/// 带 preset_id,且目录条目声明 oauth 块、未 coming;否则拒(零网络)。
/// 自定义 provider 第一期只支持 api_key(端点白名单化,防任意 URL 诱导
/// 授权,spec §6)。
///
/// 只查「入参显式声明 oauth」的路径:既有 oauth 的**保留**(入参 None)
/// 不重验 —— 目录条目将来标 coming 不该锁死用户已有配置与编辑。
fn validate_oauth_switch(provider: &ModelProvider) -> Result<(), String> {
    if provider.auth_kind.as_deref() != Some("oauth") {
        return Ok(());
    }
    let supported = provider
        .preset_id
        .as_deref()
        .map(str::trim)
        .filter(|preset| !preset.is_empty())
        .and_then(kaya_core::catalog::find)
        .and_then(|entry| entry.oauth.as_ref())
        .is_some_and(|oauth| !oauth.coming);
    if !supported {
        return Err(format!(
            "model_provider_oauth_unsupported:{}",
            clamp_sentinel_payload(&provider.id)
        ));
    }
    Ok(())
}

/// 目录事实:该 preset 是否**只支持 OAuth**(声明了 `oauth` 且**明确不含**
/// `api_key`)。
///
/// 判据取编译期目录(`catalog::find`),与 `validate_oauth_switch` /
/// `provider_upstream_flavor` 同源;缺 preset / 目录缺项 / 双认证条目一律
/// `false`(不猜)。用户作用:`oauth-only` 的 provider 不得落成 api_key
/// (见 `upsert_provider_locked`)。
fn preset_is_oauth_only(provider: &ModelProvider) -> bool {
    provider
        .preset_id
        .as_deref()
        .map(str::trim)
        .filter(|preset| !preset.is_empty())
        .and_then(kaya_core::catalog::find)
        .is_some_and(|entry| {
            let has = |kind: &str| entry.auth_kinds.iter().any(|k| k == kind);
            has("oauth") && !has("api_key")
        })
}

/// 新增 / 更新一个 provider(临界区版本 —— 调用方必须已持有 `STORE_LOCK`
/// 且已跑过迁移;编排层 [`mutate_library`] 就是这条路)。凭据更新与库写
/// 通过持久化 pending 标记闭合失败路径;无法确认回滚时出站拒读。
///
/// `clear_api_key`(2026-09-10 agent 绑定 spec §4.3,语义不变):**仅当**
/// 有效 api_key(trim 后)为空且它为真时,删掉 keychain 里的
/// `llm_api_key_<p_id>`。api_key 非空时本参数被忽略。
///
/// **模型行的 `thinking`(用户显式声明)整行替换**(2026-10-22 裁决):
/// 入参 `None`(wire 上键不在)= 该行**没有显式声明**,既有行的显式声明
/// 被清除;入参 `Some(v)` = 用户显式声明 v。**不做**「未回传 ⇒ 保留
/// 既有」的三态合并 —— 详见函数体内 `thinking` 段的注释(前端「清除
/// 声明」按钮靠摘键表达「回到未声明」,三态合并会让它变成空操作)。
/// 与之相对,`slug` / `legacy_entry_id` / `auth_kind` 仍是三态合并
/// (前端草稿从不回传这三个字段)。
fn upsert_provider_locked(
    store_path: &Path,
    mut provider: ModelProvider,
    api_key: Option<String>,
    clear_api_key: bool,
    edit: &ModelProviderEdit,
    keys: &mut dyn KeyStore,
    notes: &mut Vec<LogNote>,
) -> Result<Vec<ModelProvider>, String> {
    // 防御直调:空串 / 空白 api_key 归一为「不动 keychain」(漏斗已归一,
    // 这里幂等)。
    let api_key = normalize_api_key(api_key);
    let store = read_editable_store(store_path)?;
    let mut providers = providers_of(&store)?;
    let was_empty_id = provider.id.is_empty();
    if was_empty_id {
        let used: std::collections::HashSet<String> = providers
            .iter()
            .map(|p| p.id.clone())
            .chain(corrupt_provider_ids(&store))
            .collect();
        provider.id = new_provider_id(&used);
    }
    // 目标 provider id 先定下来:下面每个分支都会 move provider,而
    // clear_api_key 的 keychain 删除与写入都要按 id 取 key 名。
    let provider_id = provider.id.clone();
    let old = providers.iter().find(|p| p.id == provider_id).cloned();
    let edit_record = edits::plan(&store, old.as_ref(), &provider, edit)?;
    // 显式切到 oauth 的目录校验(Phase 3 Task 3):在任何 keychain 写 /
    // 落盘之前拒(哨兵 `model_provider_oauth_unsupported:<id>`)。
    validate_oauth_switch(&provider)?;
    // 查重闸:在任何 keychain 写 / 落盘之前拒掉「preset 重复」与「base_url
    // 集 + key 全同」的 upsert(sentinel 形态错误,前端 localizeAgentError
    // 式映射由调用侧处理)。
    if let Some(sentinel) = duplicate_provider(
        &provider,
        &providers,
        &provider_id,
        api_key.as_deref(),
        clear_api_key,
        keys,
        notes,
    )? {
        return Err(sentinel);
    }
    // legacy_entry_id 全库唯一闸(2026-10-17 PR#105 review I-2):它是
    // legacy 网关别名(`kaya/<m_id>`)与 legacy binding 解析的锚,重复值
    // 会让两条 provider 抢同一个 legacy 身份。更新分支下面会定格保留原值,
    // 这里拦「新增自带撞车」与「更新试图改成与别人撞车」两种;sentinel
    // 形态错误(前端 localizeAgentError 映射),不带其它用户输入。
    if let Some(legacy) = provider.legacy_entry_id.as_deref() {
        if providers
            .iter()
            .any(|p| p.id != provider_id && p.legacy_entry_id.as_deref() == Some(legacy))
        {
            return Err(format!(
                "model_provider_duplicate_legacy_entry_id:{}",
                clamp_sentinel_payload(legacy)
            ));
        }
    }
    // spec §3.3(slug 定格)+ 库级 backfill(`ensure_model_slugs`):
    // 既有 provider(同 id)里同 model id 的 slug **原样保留**(首次生成即
    // 定格 —— 改名 / 改端点不重派生);`normalize_provider` 已把入参 slug
    // 全部清空(客户端不可注入),所以先按 model id 把库值放回,再让
    // backfill 补齐所有仍为 None 的模型(model id 派生,`taken` 含全库
    // 其它 provider 的既有 slug + 本次保留值 → 跨 provider 唯一)。
    // 迁移遗留的无 slug 模型在此被补齐(别名从 `kaya/<legacy_id>` 收敛到
    // `kaya/<slug>`,网关 legacy 形态仍永久可解析)。
    {
        let mut taken: std::collections::HashSet<String> = providers
            .iter()
            .filter(|p| p.id != provider_id)
            .flat_map(|p| p.models.iter().filter_map(|m| m.slug.clone()))
            .collect();
        let existing_slugs: std::collections::HashMap<String, Option<String>> = providers
            .iter()
            .find(|p| p.id == provider_id)
            .map(|p| {
                p.models
                    .iter()
                    .map(|m| (m.id.clone(), m.slug.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for m in &mut provider.models {
            if let Some(slug) = existing_slugs.get(&m.id) {
                m.slug = slug.clone();
            }
        }
        ensure_model_slugs(std::slice::from_mut(&mut provider), &mut taken);
    }
    // `thinking`(用户显式声明)**全量替换**,不做「未回传 ⇒ 保留既有」
    // 的三态合并(2026-10-22 裁决:采纳前端契约,放弃 Rust 侧三态合并)。
    //
    // 语义:**键不在 = 该模型行没有显式声明**(未声明 ⇒ 走
    // `model_supports_thinking` 的兜底链:capabilities 词表 → 目录蒸馏)。
    // 与 `capabilities` / `vision` / `display_name` 同款「整行替换」字段
    // —— 前端每次 upsert 都从库读回的**完整行**构造载荷(有值就带、
    // 用户点「清除声明」就不带),前端持有完整真相,Rust 不猜。
    //
    // 曾经的替代方案(已废弃):把「键不在」读作「客户端未回传」→ 保留
    // 既有行的显式声明。那会让前端「清除声明」按钮(靠**摘掉 thinking
    // 键**表达「回到未声明」)变成无反应的空操作 —— 当前 wire 契约下
    // 「显式清除」与「未回传」不可区分。要区分就得把 wire 升到
    // `Option<Option<bool>>` + serde double_option,复杂度与收益不匹配。
    //
    // 注意:与 `slug` / `legacy_entry_id` / `auth_kind` 的三态合并**不同**
    // —— 那几个字段前端草稿**从不回传**(回传也无效,库侧权威),所以
    // 「未回传」必须保留既有;`thinking` 前端每次都回传全量行,「未回传」
    // 就是「用户清掉了」。

    // auth_kind 三态合并 + 持久化归一(Phase 3 Task 3):
    //   - 入参 None = 未提供(前端草稿不回传)→ 保留既有(含 oauth);
    //     无既有(新增)即 None,读侧 api_key 语义;
    //   - 入参 Some = 显式切换(`validate_oauth_switch` 已在上方校验
    //     Some("oauth") 的目录可支持性);
    //   - 持久化前 Some("api_key") → None(文件形态与缺省一致,不落盘)。
    if provider.auth_kind.is_none() {
        if let Some(existing) = providers.iter().find(|p| p.id == provider_id) {
            provider.auth_kind = existing.auth_kind.clone();
        }
    }
    if provider.auth_kind.as_deref() == Some("api_key") {
        provider.auth_kind = None;
    }
    // oauth-only 目录条目不得落为 api_key(2026-10-28,review M2)。
    //
    // 判据 = 目录 `auth_kinds` **明确**声明 oauth 且**明确不含** api_key
    // (单一事实源 `catalog::find`;当前只有 `openai-chatgpt`)。伪装 IPC /
    // 手工草稿把 auth_kind 写回 `api_key`(或缺省 —— 读侧同样视同 api_key)
    // 会得到一个**永远登录不了**的形态:该 preset 的模型只在 OAuth 下可取,
    // API Key 输入框拿不到任何可用凭据。
    //
    // 位置在三态合并**之后**:入参 None 已从同 id 既有条目补齐 —— 既存 oauth
    // 条目「不回传 auth_kind」的编辑照常通过(不会被误判成 api_key);
    // 双认证条目(如 Kimi Coding Plan)、无 preset 的自定义供应商、目录
    // 缺项一律不受影响(不猜)。
    if provider_auth_kind(&provider) == "api_key" && preset_is_oauth_only(&provider) {
        return Err(format!(
            "model_provider_api_key_unsupported:{}",
            clamp_sentinel_payload(&provider_id)
        ));
    }
    // 端点白名单(Phase 3 review C-1):**生效值**(auth_kind 未显式回传时
    // 合并后的值)为 oauth 时,每个启用端点必须与目录 preset 声明的端点
    // 同 origin —— 否则真实 access token 会被发往用户可编辑的任意
    // base_url。落盘前 fail-closed(零网络);解析侧 `resolve_bearer` 有
    // 同一判据兜住手改库 / 备份恢复。
    if provider_auth_kind(&provider) == "oauth"
        && !crate::provider_auth::oauth_endpoints_allowlisted(&provider)
    {
        return Err(format!(
            "model_provider_oauth_endpoint_not_allowlisted:{}",
            clamp_sentinel_payload(&provider_id)
        ));
    }
    if let Some(existing) = &old {
        provider.legacy_entry_id = existing.legacy_entry_id.clone();
        provider.models_fetched_at = existing.models_fetched_at.clone();
        provider.models_fetch_error = existing.models_fetch_error.clone();
    }
    let changed = old.as_ref() != Some(&provider);
    let endpoints_changed = old
        .as_ref()
        .is_some_and(|prev| endpoint_binding_inputs_changed(prev, &provider));
    let is_oauth = provider_auth_kind(&provider) == "oauth";
    if old.is_none() {
        // 2026-09-10 评审 R11 的「采纳客户端自带 id」语义平移:前端两条
        // 写入路径都可能自带 id(新增先铸 id 再 upsert / 一次性上推须沿用
        // 旧 id 保住 keychain 键名);id 形状已在 normalize 校验。
        providers.push(provider);
    } else if let Some(existing) = providers.iter_mut().find(|p| p.id == provider_id) {
        // legacy_entry_id 定格保留(2026-10-17 PR#105 review I-2,与 slug /
        // auth_kind 同口径):整体替换不得洗掉 / 改写迁移定格的旧 entry id
        // —— 前端草稿不回传该字段时入参是 None,直接替换会让 legacy 网关
        // 别名与 legacy binding 解析瞬间断锚。auth_kind 已在上方按三态
        // 合并,不在此重复覆盖。
        *existing = provider;
    }
    let mut next_store = store.clone();
    next_store.insert(
        AUTO_PROTOCOLS_MIGRATION_KEY.into(),
        serde_json::Value::Bool(true),
    );
    if changed || api_key.is_some() || clear_api_key {
        edits::advance(&mut next_store, &provider_id, edit_record);
    }
    if api_key.is_some() || clear_api_key {
        commit_provider_credential(
            store_path,
            &store,
            next_store,
            &providers,
            &provider_id,
            api_key.as_deref(),
            keys,
            notes,
        )?;
    } else {
        // 普通模型/名称更新不能把未提交的凭据事务当成功重试而清标记。
        if credential_pending(&store, &provider_id) {
            return Err(format!(
                "model_provider_credential_update_incomplete:{}",
                clamp_sentinel_payload(&provider_id)
            ));
        }
        if changed {
            if !is_oauth && endpoints_changed && keys.provider_vault().is_some() {
                let (existing_key, existing_binding, backfill_done) =
                    keys.credential_state(&provider_id)?;
                if let Some(existing_key) = existing_key.filter(|k| !k.trim().is_empty()) {
                    let old_provider = old
                        .as_ref()
                        .ok_or_else(|| "model_provider_configuration_changed".to_string())?;
                    let confirmed = existing_binding
                        .as_deref()
                        .map(|bound| {
                            Ok::<bool, String>(
                                bound == endpoint_binding(old_provider, &existing_key)?.as_str(),
                            )
                        })
                        .transpose()?
                        .unwrap_or(!backfill_done);
                    if !confirmed {
                        return Err(format!(
                            "model_provider_endpoint_unconfirmed:{}",
                            clamp_sentinel_payload(&provider_id)
                        ));
                    }
                    commit_provider_credential(
                        store_path,
                        &store,
                        next_store,
                        &providers,
                        &provider_id,
                        Some(&existing_key),
                        keys,
                        notes,
                    )?;
                    return Ok(providers);
                }
            }
            persist_providers(store_path, &next_store, &providers)?;
        }
    }
    Ok(providers)
}

/// JSON 与 keychain 无共享原子提交:先落无内容的持久化拒读标记,再改 key,
/// 最后一次原子写同时提交 provider 与清标记。写 key 报错也可能已产生
/// 副作用,只有旧 key 读回一致且旧库恢复成功,才可解除失败闭合。
#[allow(clippy::too_many_arguments)]
fn commit_provider_credential(
    path: &Path,
    before_store: &serde_json::Map<String, serde_json::Value>,
    mut next_store: serde_json::Map<String, serde_json::Value>,
    providers: &[ModelProvider],
    id: &str,
    next_key: Option<&str>,
    keys: &mut dyn KeyStore,
    notes: &mut Vec<LogNote>,
) -> Result<(), String> {
    let _version_guard = LibraryConfigVersionGuard::begin(path);
    let old = keys.credential_pair(id)?;
    let next_binding = match (keys.provider_vault(), next_key) {
        (Some(_), Some(value)) => {
            let provider = providers
                .iter()
                .find(|p| p.id == id)
                .ok_or("model_provider_configuration_changed")?;
            Some(endpoint_binding(provider, value)?)
        }
        _ => None,
    };
    let next = [next_key, next_binding.as_deref()];
    let mut pending_store = before_store.clone();
    set_credential_pending(&mut pending_store, id, true)?;
    write_store(path, &pending_store)?; // 失败则绝不触碰凭据。
    let result = (|| {
        if let Err(e) = keys.replace_credential_pair(id, next) {
            if next_key.is_none() {
                notes.push(LogNote::warn(serde_json::json!({
                    "event": "model_keychain_delete_failed",
                    "provider_id": id,
                })));
            }
            return Err(e);
        }
        if keys.credential_pair(id)?.each_ref().map(Option::as_deref) != next {
            return Err("model_credential_write_unverified".to_string());
        }
        set_credential_pending(&mut next_store, id, false)?;
        persist_providers(path, &next_store, providers)
    })();
    if result.is_err() {
        // set/delete 的 Err 不证明「没写过」,最终以读回为准。
        let _ = keys.replace_credential_pair(id, old.each_ref().map(Option::as_deref));
        let restored = matches!(keys.credential_pair(id), Ok(actual) if actual == old);
        if !restored || write_store(path, before_store).is_err() {
            notes.push(LogNote::warn(serde_json::json!({
                "event": "model_credential_rollback_pending",
                "provider_id": id,
            })));
            return Err(format!(
                "model_provider_credential_update_incomplete:{}",
                clamp_sentinel_payload(id)
            ));
        }
    }
    result
}

/// 删除一个 provider(临界区版本,调用方必须已持有 `STORE_LOCK` 且已跑过
/// 迁移)。非致命降级(keychain 删除失败)经 `notes` 带出。
/// 绑定清理与 agent 配置 un-apply 由编排层(`mutate_library` 的 Delete 臂)
/// 负责 —— 那需要 home 与审计日志,不在纯 CRUD 层。
fn delete_provider_locked(
    store_path: &Path,
    id: &str,
    expected_revision: &str,
    keys: &mut dyn KeyStore,
    notes: &mut Vec<LogNote>,
) -> Result<Vec<ModelProvider>, String> {
    let _version_guard = LibraryConfigVersionGuard::begin(store_path);
    let mut store = read_editable_store(store_path)?;
    let mut providers = providers_of(&store)?;
    edits::require_revision(
        &store,
        providers.iter().find(|p| p.id == id),
        expected_revision,
    )?;
    providers.retain(|p| p.id != id);
    edits::remove(&mut store, id);
    persist_providers(store_path, &store, &providers)?;
    if keys.replace_credential_pair(id, [None, None]).is_err() {
        notes.push(LogNote::warn(serde_json::json!({
            "event": "model_keychain_delete_failed",
            "provider_id": id,
        })));
    }
    Ok(providers)
}

/// v2 绑定校验用的端点可用性(协议族映射与 v1 `endpoint_for` /
/// `resolved_endpoint` 同口径):claude-code → anthropic 切片(**不回退**);
/// openai 族(kimi-code / opencode / codex)→ openai 切片,缺失 / 停用时
/// 回退 chat 切片(chat 端点本身就是 OpenAI 兼容 chat-completions 语义)。
/// 可用 = 切片存在 + enabled + base_url trim 后非空。
fn provider_endpoint_available(provider: &ModelProvider, agent_id: &str) -> bool {
    match crate::agent_model_sync::protocol_for(agent_id) {
        Some("anthropic") => provider
            .anthropic
            .as_ref()
            .is_some_and(|e| e.enabled && !e.base_url.trim().is_empty()),
        Some("openai") => {
            provider
                .openai
                .as_ref()
                .is_some_and(|e| e.enabled && !e.base_url.trim().is_empty())
                || provider
                    .chat
                    .as_ref()
                    .is_some_and(|c| c.enabled && !c.base_url.trim().is_empty())
        }
        _ => false,
    }
}

/// model 的 protocols 是否覆盖该协议:空 = 缺省(全部启用端点);openai 族
/// 协议接受 "chat" 归属(与端点的 chat 回退同口径 —— chat-only 归属的模型
/// 对 kimi-code / opencode / codex 可绑定)。
/// `pub(crate)`:agent_model_sync 的绑定目标解析 / adoption 认领用同一口径。
pub(crate) fn model_protocol_covers(model: &ProviderModel, protocol: &str) -> bool {
    if model.protocols.is_empty() {
        return true;
    }
    model.protocols.iter().any(|p| p == protocol)
        || (protocol == "openai" && model.protocols.iter().any(|p| p == "chat"))
}

/// [`LibraryOp::Bind`] 的临界区版本 —— **调用方必须已持有 `STORE_LOCK` 且已
/// 跑过迁移**。只做「校验 + 登记绑定 + 落盘」;写 agent 配置文件由编排随后
/// 跑的 sync 负责(`sync_locked`,force = 目标 agent,收敛失败冒到命令层 ——
/// 绑定与收敛同生共死)。
///
/// 校验(全部在锁内、任何写盘之前):agent 受支持 + provider 存在 +
/// provider 具备本 agent 协议的启用端点 + model 在 provider.models 里且
/// enabled 且 protocols 覆盖该协议(原计划的 Task 7 校验在本任务一并落地:
/// Bind 的 {provider_id, model_id} 语义一次换完,不留半态)。任一不满足 →
/// Err,不落任何绑定。
fn bind_provider_locked(
    store_path: &Path,
    agent_id: &str,
    provider_id: &str,
    model_id: &str,
) -> Result<Vec<ModelProvider>, String> {
    let provider_id = provider_id.trim();
    let model_id = model_id.trim();
    if !crate::agent_config::SUPPORTED_AGENT_IDS.contains(&agent_id) {
        return Err(format!(
            "model_agent_unsupported:{}",
            clamp_sentinel_payload(agent_id)
        ));
    }
    let mut store = load_library(store_path)?;
    ensure_store_writable_v2(&store)?;
    let providers = providers_of(&store)?;
    let provider = providers
        .iter()
        .find(|p| p.id == provider_id)
        .ok_or_else(|| {
            format!(
                "model_provider_not_found:{}",
                clamp_sentinel_payload(provider_id)
            )
        })?;
    let protocol = crate::agent_model_sync::protocol_for(agent_id).ok_or_else(|| {
        format!(
            "model_agent_unsupported:{}",
            clamp_sentinel_payload(agent_id)
        )
    })?;
    if !provider_endpoint_available(provider, agent_id) {
        return Err(format!("model_provider_no_endpoint:{protocol}"));
    }
    let model = provider
        .models
        .iter()
        .find(|m| m.id == model_id)
        .ok_or_else(|| {
            format!(
                "model_provider_model_not_found:{}",
                clamp_sentinel_payload(model_id)
            )
        })?;
    if !model.enabled {
        return Err(format!(
            "model_provider_model_disabled:{}",
            clamp_sentinel_payload(model_id)
        ));
    }
    if !model_protocol_covers(model, protocol) {
        return Err(format!(
            "model_provider_model_protocol:{}",
            clamp_sentinel_payload(model_id)
        ));
    }
    // codex 生产门(2026-11-21 Responses→Chat 契约):可服务 = 该
    // (provider, model) 在 codex 精确入站协议(OpenAiResponses)有切片
    // —— 原生、或 Chat-only 经 ResponsesToChat 适配;显式
    // `responses_via_chat` 但无 Chat 切片(手改库非法组合)按「无切片」
    // fail-closed,**不得**偷偷回原生。哨兵沿用端点族固定形态。
    if agent_id == "codex"
        && !crate::agent_model_sync::bound_slice_servable(provider, model, "codex")
    {
        return Err("model_provider_no_endpoint:responses".into());
    }
    // §17.2(2026-10-14 严格边界改义):新绑定落 `via_gateway = true` ——
    // 默认经网关接入;网关未启用时期望态自然落 Revoke(不写任何 kaya 配置)。
    // 2026-10-15 发版 review round-1 A1 平移:重绑**同一 provider+model**
    // 保留既有 via_gateway;换成别的 provider / model 仍按新绑定默认 true。
    let via = match bindings_detail_of(&store).get(agent_id) {
        Some(existing)
            if !existing.legacy
                && existing.provider_id == provider_id
                && existing.model_id.as_deref() == Some(model_id) =>
        {
            existing.via_gateway.unwrap_or(true)
        }
        _ => true,
    };
    if set_binding_v2(&mut store, agent_id, provider_id, model_id, via) {
        persist_store(store_path, &store)?;
    }
    Ok(providers)
}

/// [`LibraryOp::Unbind`] 的临界区版本。语义:
/// - agent 不受支持 → Err(与 Bind 同款校验);
/// - 无绑定 → 幂等 no-op:不读不写 agent 配置文件,返回 `None`;
/// - 有绑定 → 先 `unapply_agent`(**失败保留绑定**,下次可重试;与
///   悬空收敛同序),成功再清绑定 + 落盘,返回被解绑的目标 id(`Some`)。
/// provider 与其它 agent 的绑定不受影响;编排随后的 `sync_locked` 看到
/// 「无绑定 → Skipped」且刻意不记日志,所以调用方(`mutate_library`)用
/// 返回的目标 id 补一条与 sync 同形状的 `agent_model_sync` / `unapplied`
/// 审计记录。
/// 返回三元组的第三个元素是 spec §4.3 快照恢复的 sentinel 警告,由调用方记
/// warn 级 app_log。
fn unbind_provider_locked(
    store_path: &Path,
    home: &Path,
    agent_id: &str,
) -> Result<(Vec<ModelProvider>, Option<String>, Vec<String>), String> {
    if !crate::agent_config::SUPPORTED_AGENT_IDS.contains(&agent_id) {
        return Err(format!(
            "model_agent_unsupported:{}",
            clamp_sentinel_payload(agent_id)
        ));
    }
    let mut store = load_library(store_path)?;
    let providers = providers_of(&store)?;
    let Some(target_id) = bindings_of(&store).get(agent_id).cloned() else {
        return Ok((providers, None, Vec::new()));
    };
    let (_, warnings) = crate::agent_model_sync::unapply_agent(agent_id, home)?;
    if clear_binding(&mut store, agent_id) {
        persist_store(store_path, &store)?;
    }
    // 2026-10-21 review Important-2(a):解绑后 sync_agent 再也不会为该
    // agent 跑,陈旧投影诊断随绑定一并摘除(幂等,纯内存)。
    crate::agent_model_sync::clear_projection_diag(agent_id);
    Ok((providers, Some(target_id), warnings))
}

/// [`LibraryOp::SetViaGateway`] 的临界区版本(§17.3)—— **调用方必须已持有
/// `STORE_LOCK` 且已跑过迁移 / 登记**。只做「校验 + 翻转开关 + 落盘」;
/// 配置形态迁移由编排紧接着跑的 `sync_locked`(force = 目标 agent)完成。
/// 无绑定 → Err(sentinel,前端本地化):没有绑定就没有开关可扳。
fn set_via_gateway_locked(
    store_path: &Path,
    agent_id: &str,
    via_gateway: bool,
) -> Result<Vec<ModelProvider>, String> {
    if !crate::agent_config::SUPPORTED_AGENT_IDS.contains(&agent_id) {
        return Err(format!(
            "model_agent_unsupported:{}",
            clamp_sentinel_payload(agent_id)
        ));
    }
    let mut store = load_library(store_path)?;
    let providers = providers_of(&store)?;
    if !bindings_of(&store).contains_key(agent_id) {
        return Err(format!(
            "model_agent_not_bound:{}",
            clamp_sentinel_payload(agent_id)
        ));
    }
    if set_via_gateway(&mut store, agent_id, via_gateway) {
        persist_store(store_path, &store)?;
    }
    Ok(providers)
}

/// [`LibraryOp::SetModelScope`] 的临界区版本(2026-10-19,全量模型目录
/// Task 2)—— **调用方必须已持有 `STORE_LOCK` 且已跑过迁移 / 登记**。
/// 只做「校验 + 置位 + 落盘」;picker / catalog 的重写由编排紧接着跑的
/// `sync_locked`(force = 目标 agent)完成。
///
/// 无绑定 → Err(`model_agent_not_bound` sentinel,与 `SetViaGateway` 同
/// 口径);legacy 载体同样拒绝 —— 它没有可收敛的模型目标,且 legacy 写回
/// 形状不带本键(静默 Ok 会让 UI 显示已开而盘上什么都没有)。
fn set_model_scope_locked(
    store_path: &Path,
    agent_id: &str,
    only_bound_model: bool,
) -> Result<Vec<ModelProvider>, String> {
    if !crate::agent_config::SUPPORTED_AGENT_IDS.contains(&agent_id) {
        return Err(format!(
            "model_agent_unsupported:{}",
            clamp_sentinel_payload(agent_id)
        ));
    }
    let mut store = load_library(store_path)?;
    let providers = providers_of(&store)?;
    match bindings_detail_of(&store).get(agent_id) {
        Some(binding) if !binding.legacy => {}
        _ => {
            return Err(format!(
                "model_agent_not_bound:{}",
                clamp_sentinel_payload(agent_id)
            ))
        }
    }
    if set_model_scope(&mut store, agent_id, only_bound_model) {
        persist_store(store_path, &store)?;
    }
    Ok(providers)
}

/// [`LibraryOp::SetGlobalTakeover`] 的临界区版本(2026-10-19,全量模型
/// 目录 Task 13)—— **调用方必须已持有 `STORE_LOCK` 且已跑过迁移 /
/// 登记**。只做「校验 + 翻转开关 + 落盘」;base `config.toml` 的网关形态
/// 写入 / 恢复由编排紧接着跑的 `sync_locked`(force = codex)完成。
///
/// 只对 codex 生效:其它 agent → Err(`model_agent_unsupported` sentinel);
/// 无绑定 / legacy 载体(写回形状不带本键,置了也读不回)→ Err
/// (`model_agent_not_bound` sentinel,与 `SetModelScope` 同口径)。
fn set_global_takeover_locked(
    store_path: &Path,
    agent_id: &str,
    enabled: bool,
) -> Result<Vec<ModelProvider>, String> {
    if agent_id != "codex" {
        return Err(format!(
            "model_agent_unsupported:{}",
            clamp_sentinel_payload(agent_id)
        ));
    }
    let mut store = load_library(store_path)?;
    let providers = providers_of(&store)?;
    match bindings_detail_of(&store).get(agent_id) {
        Some(binding) if !binding.legacy => {}
        _ => {
            return Err(format!(
                "model_agent_not_bound:{}",
                clamp_sentinel_payload(agent_id)
            ))
        }
    }
    if set_global_takeover(&mut store, agent_id, enabled) {
        persist_store(store_path, &store)?;
    }
    Ok(providers)
}

// ---------------------------------------------------------------------------
// Tauri 命令包装层
// ---------------------------------------------------------------------------

/// home 不可解析时返回 Err,绝不退回空 PathBuf(相对路径会把库写到
/// 进程 CWD)。
pub(crate) fn store_path() -> Result<PathBuf, String> {
    let home = kaya_core::pty::env::get_home_dir().ok_or_else(|| {
        "$HOME (nor %USERPROFILE%) is not set; cannot resolve model library path".to_string()
    })?;
    Ok(home.join(".kaya").join("model-library.json"))
}

pub(crate) fn legacy_path() -> Result<PathBuf, String> {
    let home = kaya_core::pty::env::get_home_dir().ok_or_else(|| {
        "$HOME (nor %USERPROFILE%) is not set; cannot resolve legacy provider store path"
            .to_string()
    })?;
    Ok(home.join(".kaya").join("agent-providers.json"))
}

// ---------------------------------------------------------------------------
// app_log 记录 + 登记 / 收敛编排(agent 绑定 spec §4.3)
//
// 编排为什么放在命令层而不是核心 CRUD 里:核心层的入口 `home` 必须可注入
// (测试 tempdir),而 app_log 是 async + 走真实 HOME 下的目录 —— 核心层保持
// 「纯文件操作 + 可注入」,日志由命令层统一写。
// ---------------------------------------------------------------------------

/// 一条 app_log 记录(`append_line` 是 async,而编排都在 spawn_blocking 的
/// 同步代码里,所以先收集、回到 async 上下文再落盘)。
///
/// 构造函数是**纯构造**,不落盘 —— 落盘只经 `log_notes`。`#[must_use]`
/// 防「裸语句构造后丢弃」类死代码(2026-10-21 review 阻塞修复:
/// `gateway_projection_excluded` 曾因此永远不落盘)。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LogNote {
    level: &'static str,
    payload: serde_json::Value,
}

impl LogNote {
    #[must_use]
    pub(crate) fn info(payload: serde_json::Value) -> Self {
        Self {
            level: "info",
            payload,
        }
    }
    /// 事件名匹配(网关 T11:boot 对账 / 退出写回要从 notes 里数
    /// 「迁移了几个 agent」,只暴露判定,不暴露 payload 本体)。
    pub(crate) fn event_is(&self, name: &str) -> bool {
        self.payload
            .get("event")
            .and_then(serde_json::Value::as_str)
            == Some(name)
    }
    /// 载荷本体(命令层测试锁事件字段用;不含 level)。
    #[cfg(test)]
    pub(crate) fn payload(&self) -> &serde_json::Value {
        &self.payload
    }
    /// 日志级别(命令层测试锁级别用)。
    #[cfg(test)]
    pub(crate) fn level(&self) -> &str {
        self.level
    }
    /// 降级 / 可疑(库还能用,但用户该知道)。
    #[must_use]
    pub(crate) fn warn(payload: serde_json::Value) -> Self {
        Self {
            level: "warn",
            payload,
        }
    }
    /// 失败(登记 / 收敛没做成)。绝不阻断命令,但必须留痕 ——
    /// 「改了不生效却查不到为什么」正是本日志要回答的问题。
    #[must_use]
    pub(crate) fn failure(event: &'static str, message: String) -> Self {
        Self {
            level: "error",
            payload: serde_json::json!({ "event": event, "message": message }),
        }
    }
    fn migration(note: MigrationNote) -> Self {
        // level 由迁移层给出("info" | "error",在 validate_level 白名单内)。
        Self {
            level: match note.level {
                "error" => "error",
                _ => "info",
            },
            payload: serde_json::json!({
                "event": "agent_providers_migration",
                "message": note.message,
            }),
        }
    }
}

/// 逐条写 app_log(tag "models")。写日志失败静默 —— 日志不该影响命令结果。
pub(crate) async fn log_notes(notes: Vec<LogNote>) {
    for note in notes {
        let _ = kaya_core::app_log::io::append_line("models", note.level, note.payload).await;
    }
}

/// 命令包装层一次调用的结果:日志 + 命令结果分开带出,好让**错误路径也
/// 落日志**(「库报错了,但同步走到哪一步」本身就是排查信息)。
pub(crate) struct Outcome<T> {
    pub(crate) notes: Vec<LogNote>,
    pub(crate) result: Result<T, String>,
    /// List 没有写入路由输入时保留网关启动预载。主动编辑仍按原路径刷新。
    pub(crate) route_inputs_changed: bool,
    /// 收敛出的**非致命警告**,随命令返回上屏(2026-10-07 review P2:codex
    /// 模型 catalog 生成失败等此前只落 warn 级 app_log,面板显示「使用中」
    /// 而模型实际找不到,用户没有任何可见信号)。`LibraryOp::Bind` 带目标
    /// agent 的警告;`LibraryOp::Upsert` 带绑了该 provider
    /// 的全部 agent 的警告合集;其余 op / 失败路径恒空。
    pub(crate) warnings: Vec<String>,
}

/// agent 配置目录的基准 home(生产 = $HOME / %USERPROFILE%)。agent 侧的
/// KIMI_CODE_HOME / CODEX_HOME 覆盖与 `~/.codex` 语义由 agent_model_sync 在
/// 此之上应用。
pub(crate) fn agent_base_home() -> Result<PathBuf, String> {
    kaya_core::pty::env::get_home_dir().ok_or_else(|| {
        "$HOME (nor %USERPROFILE%) is not set; cannot resolve agent config path".to_string()
    })
}

// ① 迁移在最外层编排里就地跑([`mutate_library`]),不再是独立步骤 ——
// 2026-09-10 评审 M3 之前它单独占一次临界区,与后续步骤之间的窗口允许别的
// 调用插进来。

/// ② §3.2 身份登记 + §M3 悬空绑定收敛。`only` = 只看一个 agent
/// (`agents_model_config_get`),`None` = 四个受支持 agent 全跑。
///
/// 用**变更前**的条目:upsert / delete 编排里本步排在 CRUD 之前 —— 这正是
/// 「改一条正在用的条目」能被认出来的关键(改完再登记,旧值已经消失,
/// 配置文件反而匹配不上任何条目)。悬空绑定收敛排在登记**之后**(见
/// `reconcile_dangling_binding` 的注释:顺序反了会把陈旧配置认领到别的条目)。
///
/// **调用方必须已持有 `STORE_LOCK`**(M3:编排全程一个临界区)。
/// `keys` 供登记的三元组 key 比对读 keychain(2026-10-12 多账号)。
///
/// `mode`(§14.5,T10 review 收口):`ForeignOwned` 时**跳过悬空绑定收敛**
/// —— 它会 un-apply agent 配置(写配置文件),而活异 variant 持有时本进程
/// 不参与写配置;绑定保留,归 owner 的循环收敛。登记(只读配置、写
/// bindings)与陈旧检测(只记日志)不受影响。
///
/// 返回 (日志, bindings 是否有改动):改动 = 登记认领了新绑定或悬空收敛
/// 清了绑定。调用方据此决定是否向网关重推路由快照(T11 review M-b:
/// 读路径上的 adopt 绑定变更此前不推快照,新绑定要等下一个 LibraryOp
/// 才投影进网关路由)。
fn adopt_locked(
    store_path: &Path,
    home: &Path,
    only: Option<&str>,
    keys: &dyn KeyStore,
    mode: &GatewaySyncMode,
) -> (Vec<LogNote>, bool) {
    let mut notes = Vec::new();
    let mut store = match load_library(store_path) {
        Ok(store) => store,
        Err(e) => {
            notes.push(LogNote::failure("agent_binding_adopt_failed", e));
            return (notes, false);
        }
    };
    if let Some(msg) = bindings_shape_warning(&store) {
        notes.push(LogNote::warn(serde_json::json!({
            "event": "agent_bindings_ignored",
            "message": msg,
        })));
    }
    // 2026-10-16(Task 8):adopt / 悬空收敛 / 陈旧检测全部换 v2
    // (provider+model)语义,v1/v2 分叉删除。**迁移失败的 v1 残留文件
    // (version == 1)是唯一例外**:v2 引擎读不出 v1 entries(providers 按
    // 空读),放任跑下去会把所有 legacy 绑定误判悬空而 un-apply —— 整段
    // 跳过,等下一条命令重试迁移(漏斗入口同一临界区)后自然恢复。
    let migration_pending = store.get("version").and_then(|v| v.as_u64()) == Some(1);
    // 2026-10-07 逐条容错的 v2 平移:坏 provider 不进 providers(读侧跳过、
    // 写侧逐字保留,见 `providers_of` / `persist_providers`),但必须留痕。
    if !migration_pending {
        if let Some(msg) = providers_shape_warning(&store) {
            notes.push(LogNote::warn(serde_json::json!({
                "event": "model_providers_ignored",
                "message": msg,
            })));
        }
    } else if let Some(msg) = entries_shape_warning(&store) {
        notes.push(LogNote::warn(serde_json::json!({
            "event": "model_entries_ignored",
            "message": msg,
        })));
    }
    // §17.2(2026-10-14):via_gateway 一次性回填 —— via 未落定的绑定(裸
    // 字符串 / 缺字段的老形状,与 Task 5 迁移改写后 via_gateway 缺省的新
    // 形状)在 migrate 同段按「网关 enabled || 磁盘网关形态」回填并落盘
    // (随下方 changed 闸)。幂等:没有 None 就零改动零写盘。只写库文件,
    // 不碰 agent 配置,ForeignOwned 下同样允许(§14.5:CRUD 与 bindings
    // 落盘照常)。
    let backfilled = crate::agent_model_sync::backfill_via_gateway(home, &mut store);
    if !backfilled.is_empty() {
        notes.push(LogNote::info(serde_json::json!({
            "event": "gateway_via_backfill",
            "agents": backfilled.iter()
                .map(|(agent, via)| serde_json::json!({ "agent_id": agent, "via_gateway": via }))
                .collect::<Vec<_>>(),
            "message": "legacy bindings backfilled with via_gateway (gateway enabled || on-disk gateway form)",
        })));
    }
    let mut changed = !backfilled.is_empty();
    // 本轮要看的 agent 集合(登记产物 + 悬空收敛 + 陈旧检测共用一份)。
    let agent_ids: Vec<&str> = match only {
        Some(agent_id) => vec![agent_id],
        None => crate::agent_config::SUPPORTED_AGENT_IDS.to_vec(),
    };
    // §14.5:ForeignOwned 时悬空收敛整段跳过(un-apply 是写 agent 配置,
    // 本进程不参与;绑定保留,归 owner 的循环收敛)。
    let skip_reconcile = matches!(mode, GatewaySyncMode::ForeignOwned);
    if migration_pending {
        return finish_adopt(store_path, store, notes, changed);
    }
    let providers = match providers_of(&store) {
        Ok(providers) => providers,
        Err(e) => {
            notes.push(LogNote::failure("agent_binding_adopt_failed", e));
            return (notes, false);
        }
    };
    // §3.2 身份登记(配置 → 绑定的反认,provider+model 语义)。
    let (outcomes, adopted) =
        crate::agent_model_sync::adopt_bindings(home, only, &providers, &mut store, keys);
    for outcome in &outcomes {
        if let Some(message) = outcome.error() {
            notes.push(LogNote::failure(
                "agent_binding_adopt_agent_failed",
                message.to_string(),
            ));
        }
    }
    changed = changed || adopted;
    // 2026-10-07 发版 review R1 的 v2 平移(+ 2026-10-16 Task 8 review
    // 移交 a 补强):坏 provider(读不进 ModelProvider、被 providers_of
    // 跳过)**若正被绑定**,不能按「目标不在库」走下方的悬空收敛 —— 那会
    // un-apply agent 配置 + 清绑定,用户修好 JSON 后 provider 回来了,绑定
    // 与 kaya 托管配置却已消失。「在但读不出」≠「不存在」:跳过 reconcile,
    // 只 warn 留痕(修复路径 = 手工修正 JSON 后自然恢复)。
    // `corrupt_provider_ids` 同时收坏 provider 的 `id` 与 `legacy_entry_id`
    // —— legacy 载体绑定(装 `m_` id)的迁移归宿 provider 被手改坏时同样
    // 被护住(移交项 a 的钉死点)。id 都解析不出的坏 provider 无从保护
    // (绑定无法指向一个读不出任何 id 的 provider 还能被区分),维持原语义。
    let corrupt_ids = corrupt_provider_ids(&store);
    // M3:绑定目标不可收敛(provider 不在库 / 绑定模型被摘掉或停用 / 协议
    // 不再覆盖 / legacy 载体无唯一服务模型 —— `reconcile_dangling_binding`
    // 内经 `resolve_binding_target` 判定,含 2026-10-16 review 移交 b 的
    // 模型级悬空)→ 该 agent 不再是任何 (provider, model) 的投影,对它
    // un-apply + 清绑定(读路径同样会走到这里)。
    for agent_id in &agent_ids {
        if skip_reconcile {
            break;
        }
        // 绑定指向坏 provider → 跳过悬空收敛(见上方 review R1 注释)。
        let guarded = bindings_of(&store)
            .get(*agent_id)
            .is_some_and(|id| corrupt_ids.contains(id));
        if guarded {
            // warn 留痕只在全量扫描时记(2026-10-07 发版 review round-2 M2):
            // 单卡 status 读(agents_model_config_get)每次开面板都走这里,
            // 坏绑定存续期间逐卡记会变成噪音;跳过行为本身不受门控。
            if only.is_none() {
                notes.push(LogNote::warn(serde_json::json!({
                    "event": "agent_binding_reconcile_skipped_corrupt_entry",
                    "agent_id": agent_id,
                    "message": "binding points to a corrupt provider (unreadable JSON); kept as-is instead of un-applying",
                })));
            }
            continue;
        }
        match crate::agent_model_sync::reconcile_dangling_binding(
            agent_id, home, &providers, &mut store,
        ) {
            Ok((cleared, warnings)) => {
                // spec §4.3:快照恢复 sentinel 与 sync 路径同一 logging 口径
                // (2026-10-15 round-2:共用 sync_sentinel_event_name 归桶)。
                for warning in &warnings {
                    notes.push(LogNote::warn(serde_json::json!({
                        "event": sync_sentinel_event_name(warning),
                        "agent_id": agent_id,
                        "message": warning,
                    })));
                }
                if cleared {
                    changed = true;
                    notes.push(LogNote::info(serde_json::json!({
                        "event": "agent_binding_reconciled",
                        "agent_id": agent_id,
                        "message": "binding target is no longer resolvable; un-applied and cleared",
                    })));
                }
            }
            Err(e) => notes.push(LogNote::failure("agent_binding_reconcile_failed", e)),
        }
    }
    // MAJOR-1(2026-09-10 复审):配置文件里留着 kaya 写过的东西、库里却没有
    // 任何 provider 与之对应、也没有绑定 —— 升级前删掉的条目留下的存量残迹。
    // **不自动清理**(没有绑定就没有「这是 kaya 写的」的证据,自动 un-apply
    // 会误删用户自己的配置),只记一条可排查日志,用户点一次「使用」即可
    // 重新收敛。
    //
    // 排在悬空收敛**之后**是刻意的:刚被 un-apply 的 agent 标记已消失,
    // un-apply 失败的 agent 绑定还在 → 两种情况都不会重复报。payload 只带
    // agent_id,不含端点值或 key。
    //
    // 只在全量扫描(`only.is_none()`)时做:它是**库级**诊断(「库里没有任何
    // provider 对应这份配置」),单卡读取(`agents_model_config_get`)每次开
    // 面板都会重跑一遍,逐卡上报会变成噪音。
    if only.is_none() {
        for agent_id in &agent_ids {
            if crate::agent_model_sync::stale_kaya_config(agent_id, home, &providers, &store, keys)
            {
                notes.push(LogNote::warn(serde_json::json!({
                    "event": "agent_binding_stale",
                    "agent_id": agent_id,
                    "message": "kaya-written agent config has no matching library entry; click Use to re-converge",
                })));
            }
        }
    }
    finish_adopt(store_path, store, notes, changed)
}

/// `adopt_locked` 的收尾:有改动才落盘(bindings / 回填),失败记 note。
fn finish_adopt(
    store_path: &Path,
    store: serde_json::Map<String, serde_json::Value>,
    mut notes: Vec<LogNote>,
    changed: bool,
) -> (Vec<LogNote>, bool) {
    if changed {
        if let Err(e) = persist_store(store_path, &store) {
            notes.push(LogNote::failure("agent_binding_adopt_failed", e));
            return (notes, false);
        }
    }
    (notes, changed)
}
/// 收敛结果里的非致命警告 → warn 级 app_log(`log_notes` 以 tag "models"
/// 落盘)。2026-09-12:codex 的模型 catalog 生成失败此前静默 —— 面板显示
/// 「使用中」而模型找不到,日志里没有任何信号;现在按 agent 逐条留痕,
/// 失败原因(二进制缺失 / 输出非 JSON / donor 缺失 / 写入失败)一并带出。
///
/// 事件名分流(agent-52 复审 Minor-1):catalog 警告保持
/// `agent_model_catalog_warning`(与 sentinel 前缀同名);网关类警告
/// (`gateway_*` / `drift_conflict:*` sentinel,如 `gateway_no_key_revoked`)
/// 记 `agent_model_sync_warning` —— 非 catalog 语义不混进 catalog 检索口径。
/// 2026-10-14(§17.4):`gateway_via_revoked:*`(用户完整移除 kaya 标记 =
/// 主动取消网关接入)是**状态迁移通告**而非警告 —— 记 **info** 级、独立
/// 事件名 `gateway_via_revoked`(用户自己做的取消不该以 warn 面目出现,
/// 排查时也要能和「出了问题」的 warn 区分开)。
/// 2026-10-15(快照接线收尾):`agent_config_snapshot_taken:*` 是每次接管
/// 都会发生的**正常留痕** —— 记 **info** 级、独立事件名
/// `agent_config_snapshot_taken`(对齐 spec §161),不再错落 catalog 桶、
/// 不再以 warn 面目出现;snapshot 的 warn 类 sentinel(`snapshot_missing` /
/// `snapshot_capture_failed` / `snapshot_restore_failed` /
/// `snapshot_path_moved`)归 `agent_model_sync_warning` 桶。
/// 2026-10-19(Task 17 sentinel 收口):`snapshot_merge_kept_current:*`
/// (恢复合并「当前优先」的如实留痕)按 spec §12 定级移入 info 桶,独立
/// 事件名 `snapshot_merge_kept_current`(见 `is_info_only_sync_sentinel`)。
/// sync / 快照 sentinel 的 app_log 事件名归桶(2026-10-15 发版 review
/// round-2 收口):sync 路径、reconcile 路径、Unbind 路径共用同一口径,
/// 同一 sentinel 不因触发路径落不同事件桶。
fn sync_sentinel_event_name(warning: &str) -> &'static str {
    if warning.starts_with("gateway_via_revoked:") {
        "gateway_via_revoked"
    } else if warning.starts_with("agent_config_snapshot_taken:") {
        "agent_config_snapshot_taken"
    } else if warning.starts_with("snapshot_merge_kept_current:") {
        // 2026-10-19(Task 17 sentinel 收口,spec §12 定级):当前优先合并是
        // §8.5 拍板的正常恢复语义,info 级独立事件名(与上方两条 info
        // sentinel 同口径)。
        "snapshot_merge_kept_current"
    } else if warning.starts_with("gateway_")
        || warning.starts_with("drift_conflict:")
        || warning.starts_with("snapshot_")
    {
        "agent_model_sync_warning"
    } else {
        "agent_model_catalog_warning"
    }
}

fn sync_warning_notes(
    outcomes: &[crate::agent_model_sync::AgentSyncOutcome],
    bindings: &BTreeMap<String, String>,
) -> Vec<LogNote> {
    let mut notes = Vec::new();
    for outcome in outcomes {
        for warning in &outcome.warnings {
            let payload = serde_json::json!({
                "event": sync_sentinel_event_name(warning),
                "agent_id": outcome.agent_id,
                "entry_id": bindings.get(&outcome.agent_id).cloned().unwrap_or_default(),
                "message": warning,
            });
            if warning.starts_with("gateway_via_revoked:")
                || warning.starts_with("agent_config_snapshot_taken:")
                || warning.starts_with("snapshot_merge_kept_current:")
            {
                notes.push(LogNote::info(payload));
            } else {
                notes.push(LogNote::warn(payload));
            }
        }
    }
    notes
}

/// 只落 app_log、不上屏的 info 类 sentinel(2026-10-15):快照留痕是每次
/// 接管的正常行为;`gateway_via_revoked` 是「用户主动取消」的状态通告
/// (SettingsAgents 口径:主动取消不弹 toast,徽标随 status 消失);
/// `snapshot_merge_kept_current` 是恢复合并的「当前优先」如实留痕
/// (2026-10-19 Task 17 收口,spec §12 定级 info)。三类经
/// `sync_warning_notes` 记 info 级 app_log,但从 wire warnings 里摘掉,
/// 不再以「配置已生效,但有警告」的面目弹出。
fn is_info_only_sync_sentinel(warning: &str) -> bool {
    warning.starts_with("agent_config_snapshot_taken:")
        || warning.starts_with("gateway_via_revoked:")
        || warning.starts_with("snapshot_merge_kept_current:")
}

enum SyncedBindings {
    Unchanged,
    Saved,
    SaveFailed,
}

/// ③ §3.3 收敛(在读-改-写之后跑)。已删条目 / 摘掉的协议端点会清绑定,
/// 所以可能写盘;Applied / Unapplied / Failed 逐条记 app_log(排查入口),
/// Unchanged / Skipped 不记(噪音);apply 带回的非致命警告逐条记 warn
///(catalog 警告 `agent_model_catalog_warning`,网关类 `gateway_*`
/// 警告记 `agent_model_sync_warning`,agent-52 复审 Minor-1 分流)。
///
/// **调用方必须已持有 `STORE_LOCK`**(M3:编排全程一个临界区)。
///
/// 2026-09-10:返回值增加逐 agent 结果 —— `LibraryOp::Bind` 的目标 agent 收敛
/// 失败时命令必须报错(绑定已落、配置没跟上),而不是像其它 op 那样只记日志。
///
/// `mode`(模型网关 §15.3/§14.5):网关 sync 三态,由命令层在**锁外**
/// 装配后传入(锁序不变量:锁内只用快照值,不回读网关状态);
/// `ForeignOwned` 时逐 agent 收敛整个跳过(零配置写、零 sync 侧绑定
/// 变更)。
///
/// `force_apply`(§17.4,2026-10-14):`LibraryOp::Bind` 的目标 agent ——
/// 绑定是显式用户动作,其收敛绕过「kaya 痕迹不在 → Skipped」落点与漂移
/// 三态裁决,直接按期望形态写配置(否则全新 agent 首次绑定 —— 无标记无
/// 配置 —— 会被跳过,绑定永远落不到配置)。
///
/// 2026-10-16(Task 8):sync 引擎已换 provider+model 语义,Task 6 的
/// 「v2 库整段跳过」过渡态闸随之拆除。**迁移失败的 v1 残留文件
/// (version == 1)仍跳过收敛**:v2 引擎读不出 v1 entries(providers 按空
/// 读),放任跑下去会把所有 legacy 绑定误判悬空而 un-apply + 清绑定
/// (毁灭性误判);下一条命令重试迁移成功后收敛自然恢复。
fn sync_locked(
    store_path: &Path,
    home: &Path,
    keys: &mut dyn KeyStore,
    mode: &GatewaySyncMode,
    force_apply: Option<&str>,
) -> (
    Vec<crate::agent_model_sync::AgentSyncOutcome>,
    Vec<LogNote>,
    SyncedBindings,
) {
    let mut notes = Vec::new();
    let mut store = match load_library(store_path) {
        Ok(store) => store,
        Err(e) => {
            notes.push(LogNote::failure("agent_model_sync_failed", e));
            return (Vec::new(), notes, SyncedBindings::Unchanged);
        }
    };
    if store.get("version").and_then(|v| v.as_u64()) == Some(1) {
        return (Vec::new(), notes, SyncedBindings::Unchanged);
    }
    // bindings 形状降级的 warn **不在这里记**:`sync_locked` 只被
    // `mutate_library` 调用,而它一定先跑 `adopt_locked`,那里已经记过一次
    // (2026-09-10 复审 n6 之前这里重复推同一条 `agent_bindings_ignored`)。
    let providers = match providers_of(&store) {
        Ok(providers) => providers,
        Err(e) => {
            notes.push(LogNote::failure("agent_model_sync_failed", e));
            return (Vec::new(), notes, SyncedBindings::Unchanged);
        }
    };
    // 绑定在生产「谁在用哪条」—— 收敛结果里只有 agent_id + 动作,目标 id
    // 得在 sync 清掉绑定之前读出来(目标不可解析的 Unapplied 分支会清绑定)。
    let bindings = bindings_of(&store);
    let (mut outcomes, bindings_changed) =
        crate::agent_model_sync::sync_agents(home, &providers, &mut store, keys, mode, force_apply);
    let saved_bindings = match bindings_changed.then(|| persist_store(store_path, &store)) {
        None => SyncedBindings::Unchanged,
        Some(Ok(())) => SyncedBindings::Saved,
        Some(Err(error)) => {
            notes.push(LogNote::failure("agent_model_sync_failed", error));
            SyncedBindings::SaveFailed
        }
    };
    // sync 内部产出的结构化 notes(2026-10-21:`gateway_projection_excluded`
    // 等)随既有管道一起落盘 —— 在 outcomes 被消费前逐 agent 抽干。
    for outcome in &mut outcomes {
        notes.append(&mut outcome.notes);
    }
    notes.extend(sync_warning_notes(&outcomes, &bindings));
    for outcome in &outcomes {
        if let Some(message) = outcome.error() {
            // M1:单个 agent 失败不影响其它 agent,但要留痕(带 agent id)。
            notes.push(LogNote::failure(
                "agent_model_sync_agent_failed",
                message.to_string(),
            ));
            continue;
        }
        if !matches!(
            outcome.action,
            crate::agent_model_sync::SyncAction::Applied
                | crate::agent_model_sync::SyncAction::Unapplied
        ) {
            continue;
        }
        notes.push(LogNote::info(serde_json::json!({
            "event": "agent_model_sync",
            "agent_id": outcome.agent_id,
            "provider_id": bindings.get(&outcome.agent_id).cloned().unwrap_or_default(),
            "action": outcome.action.label(),
        })));
    }
    (outcomes, notes, saved_bindings)
}

// ---------------------------------------------------------------------------
// 编排(M3 / M4):migrate → adopt(**变更前**的条目)→ CRUD → sync
//
// 2026-09-10 评审 M3 之前,这四步**各自**取一次 `STORE_LOCK`:两段临界区之间
// 的窗口里别的调用可以插进来,于是可能留下「绑定指向已删条目」这种再没有
// 路径自愈的状态。现在整条编排在一个临界区内完成,并且读路径
// (`agents_model_config_get` / `model_library_list`)顺带收敛悬空绑定。
//
// M4:编排本身是**不依赖 `tauri::State` 的纯函数**([`mutate_library`] +
// [`LibraryOp`])—— 命令层只负责解析真实路径与 `spawn_blocking`,于是接线
// 写反(顺序、漏步骤)能被 tempdir 单测直接抓到,不必等 e2e。
// ---------------------------------------------------------------------------

/// 模型库的一次变更操作(命令层 1:1 对应)。
pub enum LibraryOp {
    /// 只读列举(启动 / 打开面板):做迁移 + 登记 + 悬空绑定收敛,**也跑
    /// 一次收敛**(`sync_locked`,与另外两个 op 同一条编排)。
    ///
    /// 收敛逐项比对(端点值 + key 存在性),**全同即一个字都不写盘** ——
    /// 所以日常启动 / 开面板不会改写 agent 配置文件;只有「绑定仍在、而
    /// agent 配置已被外部改过」这类确需纠正的状态下才写,这正是 spec §2
    /// 「启动不改写 agent 配置文件」的成立口径(agent 配置是库的投影,
    /// 书与投影不一致时按书纠正)。
    List,
    /// 显式全量同步:复用 List 的迁移、登记与收敛编排，但任一 Agent
    /// 收敛失败都冒到命令层，供“配置优化”等用户动作如实报错。
    Sync,
    /// 针对单个 Agent 的显式同步(「配置优化」只应用当前 agent 的提案):
    /// 编排仍全量收敛,但只有目标 agent 的收敛失败冒到命令层 —— 其它
    /// agent 的历史冲突不该让当前 agent 永远无法应用。
    SyncScoped { agent_id: String },
    /// 把 agent 绑定到库 provider 的某个模型(2026-10-16 Task 6:
    /// `{provider_id, model_id}` 语义)。**调用方只传选择,不传值** ——
    /// base_url / model / api_key 全部由编排从库 + keychain 解析。
    ///
    /// 与其他 op 一样跑完整的 `mutate_library` 编排:同一把 `STORE_LOCK` 内
    /// migrate(legacy 导入 + v1→v2)→ adopt → 本步 → sync。
    ///
    /// 校验(全部在锁内、任何写盘之前):agent 受支持 + provider 存在 +
    /// provider 具备本 agent 协议的启用端点 + model 存在且 enabled 且
    /// protocols 覆盖该协议;任一不满足 → Err,不落任何绑定。
    Bind {
        agent_id: String,
        provider_id: String,
        model_id: String,
    },
    Upsert {
        provider: Box<ModelProvider>,
        api_key: Option<String>,
        clear_api_key: bool,
        edit: ModelProviderEdit,
    },
    Delete {
        id: String,
        expected_revision: String,
    },
    /// 显式解绑:把 agent 从当前绑定目标上摘下来 —— un-apply 该 agent 的
    /// kaya 配置 + 清绑定;provider 本身与其它 agent 一律不动。未绑定 →
    /// 幂等 no-op(不读不写 agent 配置)。
    Unbind { agent_id: String },
    /// §17.3(2026-10-14):翻转该 agent 的 per-agent 网关开关
    /// (`via_gateway`)。与 Bind 同款的「显式用户动作」语义:编排里的 sync
    /// 对它 force(绕过漂移裁决与 Skipped 落点,直接按期望形态写配置),
    /// 收敛失败冒到命令层。无绑定 → Err(没有绑定就没有开关可扳)。
    SetViaGateway { agent_id: String, via_gateway: bool },
    /// 2026-10-19(全量模型目录 Task 2):翻转该 agent 的「只显示绑定模型」
    /// 开关(`only_bound_model`)。与 `SetViaGateway` 同款的「显式用户动作」
    /// 语义:落盘后 force sync 该 agent(picker / catalog 立即按新口径
    /// 重写),收敛失败冒到命令层。无绑定 / legacy 载体(没有可收敛的模型
    /// 目标)→ Err。
    SetModelScope {
        agent_id: String,
        only_bound_model: bool,
    },
    /// 2026-10-19(全量模型目录 Task 13,spec §7.4):翻转 codex 的「全局
    /// 接管」开关(`global_takeover`)。与 `SetViaGateway` 同款的「显式
    /// 用户动作」语义:落盘后 force sync codex(base `config.toml` 立即按
    /// 开关写入 / 恢复);只对 codex 生效,其它 agent →
    /// `model_agent_unsupported`;无绑定 / legacy 载体 →
    /// `model_agent_not_bound`。
    SetGlobalTakeover { agent_id: String, enabled: bool },
}

impl LibraryOp {
    /// CRUD 失败时的 app_log 事件名(保持既有取值 —— 排查脚本按它 grep)。
    fn failure_event(&self) -> &'static str {
        match self {
            LibraryOp::List => "model_library_list_failed",
            LibraryOp::Sync | LibraryOp::SyncScoped { .. } => "model_library_sync_failed",
            LibraryOp::Bind { .. } => "model_library_bind_failed",
            LibraryOp::Upsert { .. } => "model_library_upsert_failed",
            LibraryOp::Delete { .. } => "model_library_delete_failed",
            LibraryOp::Unbind { .. } => "model_library_unbind_failed",
            LibraryOp::SetViaGateway { .. } => "model_library_set_via_gateway_failed",
            LibraryOp::SetModelScope { .. } => "model_library_set_model_scope_failed",
            LibraryOp::SetGlobalTakeover { .. } => "model_library_set_global_takeover_failed",
        }
    }
}

/// 模型库的一次完整操作:**整个编排在一个 `STORE_LOCK` 临界区内**完成
/// (migrate → adopt(变更前) → CRUD → sync),返回 (要记的 app_log, 命令结果
/// (收敛后的完整 provider 列表), 上屏警告(Bind 目标 agent / Upsert 的 provider 绑定的全部 agent,其余恒空))。
///
/// - 迁移与登记 / 收敛失败都不阻断命令(与既有策略一致),失败都进 notes;
///   2026-10-16(Task 6):v1→v2 库迁移收编进漏斗(legacy 导入之后、adopt
///   之前,同一临界区),命令层的独立触发点已撤除;
///   2026-10-28:一次性 protocols 迁移(自动发现行的 protocols 恢复「继承
///   Provider 端点」)同样收编进漏斗(v1→v2 之后、adopt 之前),完成标记
///   写在库文件顶层 ⇒ 迁移后用户显式设置的 auto 行 protocols 不会被后续
///   命令反复清除;
/// - adopt 用的是 **CRUD 之前**的库内容 —— 这正是「改一条正在用的
///   provider」能被认出来的关键(改完再登记,旧值已经消失,配置文件反而
///   匹配不上任何 provider);
/// - sync 无条件跑(即使 CRUD 报错):not-found 删除场景下那条绑定同样得让
///   agent 退出 kaya 配置(2026-10-16 Task 8 起 sync 引擎恢复 v2 收敛,
///   删除 / 摘模型的悬空清理由 sync 的悬空分支统一负责);
/// - 单个 agent 的登记 / 收敛失败只记一条 note(M1),其余 agent 照常 ——
///   **唯一例外是 `Bind` 的目标 agent**:它的收敛失败会冒到命令层(见 match
///   之后的 override),理由见那段注释。
///
/// `mode`(模型网关 §15.3/§14.5):固定三态的测试入口。运行中的调用
/// 在 `STORE_LOCK` 内采样，避免排队时使用旧监听或归属；重建路由仍在锁外。
/// `ForeignOwned` 时收敛与悬空绑定收敛整个跳过(不参与写配置),CRUD 与
/// bindings 落盘照常。
#[cfg(test)]
pub fn mutate_library(
    store_path: &Path,
    legacy_path: &Path,
    home: &Path,
    op: LibraryOp,
    keys: &mut dyn KeyStore,
    mode: &GatewaySyncMode,
) -> (
    Vec<LogNote>,
    Result<Vec<ModelProvider>, String>,
    Vec<String>,
) {
    let (notes, result, warnings, _) =
        mutate_library_with_mode(store_path, legacy_path, home, op, keys, &mut || {
            mode.clone()
        });
    (notes, result, warnings)
}

fn mutate_library_with_mode(
    store_path: &Path,
    legacy_path: &Path,
    home: &Path,
    op: LibraryOp,
    keys: &mut dyn KeyStore,
    read_mode: &mut dyn FnMut() -> GatewaySyncMode,
) -> (
    Vec<LogNote>,
    Result<Vec<ModelProvider>, String>,
    Vec<String>,
    bool,
) {
    if let LibraryOp::SyncScoped { agent_id } = &op {
        if !crate::agent_config::SUPPORTED_AGENT_IDS.contains(&agent_id.as_str()) {
            return (
                Vec::new(),
                Err(format!(
                    "model_agent_unsupported:{}",
                    clamp_sentinel_payload(agent_id)
                )),
                Vec::new(),
                false,
            );
        }
    }
    let _guard = STORE_LOCK.lock();
    let mut notes = Vec::new();
    let is_list = matches!(&op, LibraryOp::List);
    let is_editor_write = matches!(&op, LibraryOp::Upsert { .. } | LibraryOp::Delete { .. });
    let op = if is_editor_write {
        let preflight = (|| {
            if legacy_path.exists() {
                return Err("model_library_migration_pending".into());
            }
            let store = read_editable_store(store_path)?;
            let providers = providers_of(&store)?;
            match op {
                LibraryOp::Upsert {
                    provider,
                    api_key,
                    clear_api_key,
                    edit,
                } => {
                    let provider = normalize_provider(*provider)?;
                    let old = providers.iter().find(|p| p.id == provider.id);
                    edits::plan(&store, old, &provider, &edit)?;
                    if api_key.as_deref().is_none_or(|key| key.trim().is_empty())
                        && !clear_api_key
                        && credential_pending(&store, &provider.id)
                    {
                        return Err(format!(
                            "model_provider_credential_update_incomplete:{}",
                            provider.id
                        ));
                    }
                    Ok(LibraryOp::Upsert {
                        provider: Box::new(provider),
                        api_key,
                        clear_api_key,
                        edit,
                    })
                }
                LibraryOp::Delete {
                    id,
                    expected_revision,
                } => {
                    edits::require_revision(
                        &store,
                        providers.iter().find(|p| p.id == id),
                        &expected_revision,
                    )?;
                    Ok(LibraryOp::Delete {
                        id,
                        expected_revision,
                    })
                }
                _ => unreachable!(),
            }
        })();
        match preflight {
            Ok(op) => op,
            Err(e) => return (notes, Err(e), Vec::new(), false),
        }
    } else {
        op
    };
    let migration = (!is_editor_write)
        .then(|| migrate_note(store_path, legacy_path, keys))
        .flatten();
    let legacy_migration_failed = migration.as_ref().is_some_and(|note| note.level == "error");
    let legacy_library_written = migration.as_ref().is_some_and(|note| note.library_written);
    // Task 6:v1→v2 库迁移收编进漏斗(同一临界区,legacy 导入之后、任何
    // 读写之前)。失败不阻断:记 error 级 note,按库现状继续(v1 残留
    // 文件上的 CRUD 由 `ensure_store_writable_v2` 拒写,读路径按空 provider
    // 列表降级,下次命令自然重试)。
    let backup = migration_backup_path(store_path);
    let v2_migration = if is_editor_write {
        Ok(None)
    } else {
        migrate_store_v1_to_v2_locked(store_path, &backup, keys)
    };
    let v2_migration_failed = v2_migration.is_err();
    let v2_library_written = matches!(&v2_migration, Ok(Some(_)));
    notes.extend(migration_v2_note(v2_migration));
    // 2026-10-28:一次性 protocols 迁移(自动发现行的 protocols 恢复「继承
    // Provider 端点」)—— 同一临界区、v1→v2 之后、adopt / CRUD / sync
    // 之前:迁移后 adopt 与 sync 看到的已是继承语义,投影自然落进 agent
    // 配置(否则「库里已继承、agent 配置还按旧白名单」会分叉)。
    let protocols_backup = auto_protocols_backup_path(store_path);
    let auto_protocols_migration = if is_editor_write {
        Ok(None)
    } else {
        migrate_auto_protocols_locked(store_path, &protocols_backup)
    };
    let auto_protocols_migration_failed = auto_protocols_migration.is_err();
    let auto_protocols_changed =
        matches!(&auto_protocols_migration, Ok(Some(report)) if report.cleared > 0);
    notes.extend(migration_auto_protocols_note(
        store_path,
        auto_protocols_migration,
    ));
    if !is_editor_write {
        if let Some(note) = backfill_endpoint_bindings_note(
            backfill_legacy_endpoint_bindings_locked(store_path, keys),
        ) {
            notes.push(note);
        }
    }

    // §3.2 身份登记(变更前的库内容)+ §M3 悬空绑定收敛(两者都在
    // adopt_locked 内,顺序:先登记、后收敛 —— 反过来的话一条悬空绑定会
    // 先被清掉,登记可能按配置文件当前值把它认领到另一条上)。绑定变更标记
    // 用于判断 List 是否真的改变过启动预载使用的库内容。
    let (adopt_notes, adopted_bindings) = adopt_locked(store_path, home, None, keys, &read_mode());
    notes.extend(adopt_notes);

    // Bind / SetViaGateway 的目标 agent:收敛失败要冒到命令层(见下方
    // override),所以先取出 agent id(后面 `op` 会被 match 消费)。
    // SetViaGateway 同 Bind 的「显式用户动作」语义(§17.3):force 收敛 +
    // 失败上冒 + 上屏警告携带。
    let bind_target: Option<String> = match &op {
        LibraryOp::Bind { agent_id, .. } => Some(agent_id.clone()),
        LibraryOp::SetViaGateway { agent_id, .. } => Some(agent_id.clone()),
        LibraryOp::SetModelScope { agent_id, .. } => Some(agent_id.clone()),
        LibraryOp::SetGlobalTakeover { agent_id, .. } => Some(agent_id.clone()),
        _ => None,
    };
    let strict_sync = matches!(&op, LibraryOp::Sync | LibraryOp::SyncScoped { .. });
    let strict_agent = match &op {
        LibraryOp::SyncScoped { agent_id } => Some(agent_id.clone()),
        _ => None,
    };
    // Upsert 落定后的目标 provider id(上屏警告归属判定用,
    // 见下方 upsert_target_warnings):Upsert 自带 id 直接取用,空 id(新增)从结果反解。
    let mut upsert_provider_id: Option<String> = None;
    let mut result = match op {
        LibraryOp::List | LibraryOp::Sync | LibraryOp::SyncScoped { .. } => {
            list_providers_locked(store_path)
        }
        LibraryOp::Bind {
            agent_id,
            provider_id,
            model_id,
        } => bind_provider_locked(store_path, &agent_id, &provider_id, &model_id),
        LibraryOp::Upsert {
            provider,
            api_key,
            clear_api_key,
            edit,
        } => {
            let requested_id = provider.id.clone();
            upsert_provider_locked(
                store_path,
                *provider,
                api_key,
                clear_api_key,
                &edit,
                keys,
                &mut notes,
            )
            .inspect(|providers| {
                upsert_provider_id = upsert_target_id_of(&requested_id, providers);
            })
        }
        LibraryOp::Delete {
            id,
            expected_revision,
        } => delete_provider_locked(store_path, &id, &expected_revision, keys, &mut notes),
        LibraryOp::SetViaGateway {
            agent_id,
            via_gateway,
        } => set_via_gateway_locked(store_path, &agent_id, via_gateway),
        LibraryOp::SetModelScope {
            agent_id,
            only_bound_model,
        } => set_model_scope_locked(store_path, &agent_id, only_bound_model),
        LibraryOp::SetGlobalTakeover { agent_id, enabled } => {
            set_global_takeover_locked(store_path, &agent_id, enabled)
        }
        LibraryOp::Unbind { agent_id } => {
            // 2026-09-13 review:成功解绑的 un-apply 发生在 `sync_locked` 之前,
            // 后者看到「无绑定 → Skipped」且刻意不记日志 —— 用返回的目标 id
            // 在这里补一条与 sync 同形状的审计记录(`mutate_library` 是唯一能
            // 把「谁被解绑」写下来的位置)。幂等 no-op 无记录,后续 sync 仍是
            // Skipped,不产生第二条。
            unbind_provider_locked(store_path, home, &agent_id).map(
                |(providers, unbound, restore_warnings)| {
                    if let Some(target_id) = unbound {
                        notes.push(LogNote::info(serde_json::json!({
                            "event": "agent_model_sync",
                            "agent_id": agent_id,
                            "provider_id": target_id,
                            "action": "unapplied",
                        })));
                    }
                    // spec §4.3:快照恢复 sentinel 与 sync 路径同一 logging 口径
                    // (2026-10-15 round-2:共用 sync_sentinel_event_name 归桶)。
                    for warning in &restore_warnings {
                        notes.push(LogNote::warn(serde_json::json!({
                            "event": sync_sentinel_event_name(warning),
                            "agent_id": agent_id,
                            "message": warning,
                        })));
                    }
                    providers
                },
            )
        }
    };
    // §3.3 收敛:CRUD 出错(例如 not-found)时绑定同样可能已经陈旧。
    // Bind 例外:M1 的「单 agent 失败不阻断命令」对**目标 agent 自己**不适用
    // —— 「我让你用这条,你却没用上」必须让用户看见(静默 Ok 会让面板显示
    // 「使用中」而配置一个字没变);其余 agent 仍按 M1 只记日志。
    // Bind 目标同时是 §17.4 的 force_apply:绑定是显式用户动作,收敛绕过
    // 「kaya 痕迹不在 → Skipped」与漂移裁决,直接按期望形态写配置。
    let mode = &read_mode();
    let (sync_outcomes, sync_notes, synced_bindings) =
        sync_locked(store_path, home, keys, mode, bind_target.as_deref());
    notes.extend(sync_notes);
    if let (Some(agent_id), Ok(_)) = (bind_target.as_deref(), &result) {
        if let Some(message) = sync_outcomes
            .iter()
            .find(|o| o.agent_id == agent_id)
            .and_then(|o| o.error())
        {
            result = Err(message.to_string());
        }
    }
    if strict_sync && result.is_ok() {
        let strict_outcomes: Vec<_> = sync_outcomes
            .iter()
            .filter(|o| {
                strict_agent
                    .as_deref()
                    .is_none_or(|agent_id| o.agent_id == agent_id)
            })
            .collect();
        if matches!(mode, GatewaySyncMode::ForeignOwned) {
            result = Err("agent_model_sync_foreign_owned".to_string());
        } else if legacy_migration_failed || v2_migration_failed || auto_protocols_migration_failed
        {
            result = Err("model_library_migration_pending".to_string());
        } else if matches!(synced_bindings, SyncedBindings::SaveFailed) {
            result = Err("agent_model_sync_persist_failed".to_string());
        } else if let Some(message) = strict_outcomes.iter().find_map(|o| o.error()) {
            result = Err(message.to_string());
        } else if let Some(message) = strict_outcomes.iter().find_map(|o| {
            o.warnings.iter().find(|warning| {
                [
                    "takeover_not_restorable:",
                    "verify_failed:",
                    "snapshot_restore_failed:",
                    "snapshot_capture_failed:",
                    "snapshot_v1_no_sections:",
                ]
                .iter()
                .any(|prefix| warning.starts_with(prefix))
                    // 缺条目数 >0 才是此前漏掉的严格失败;0 + kaya 痕迹
                    // 未清仍由既有 verify_failed 通道收口,不改变错误优先级。
                    || warning
                        .strip_prefix("snapshot_restore_mismatch:")
                        .and_then(|rest| rest.rsplit_once(':'))
                        .and_then(|(_, count)| count.parse::<usize>().ok())
                        .is_some_and(|count| count > 0)
            })
        }) {
            result = Err(message.clone());
        } else if let Some(agent_id) = strict_outcomes.iter().find_map(|o| {
            matches!(o.action, crate::agent_model_sync::SyncAction::Conflict)
                .then_some(o.agent_id.as_str())
        }) {
            result = Err(format!("agent_model_sync_conflict:{agent_id}"));
        }
    }
    // 收敛出的非致命警告随命令带出上屏(2026-10-07 review P2):warn 级
    // app_log 之外,用户也该当场看到「配置生效了但 catalog 没刷新」这类
    // 非致命降级。Bind = 目标 agent 一个(语义不变);Upsert =
    // 绑了本次变更 provider 的**全部** agent 的合集。失败路径恒空:错误本身
    // 已说明问题,不重复带警告。
    // (Task 6 过渡态:v2 库上 sync 跳过、outcomes 为空,两类警告自然为空;
    // (2026-10-16 Task 8:sync 引擎已恢复 v2 收敛,两类警告随 outcomes 正常产出。)
    let warnings = if bind_target.is_some() {
        bind_target_warnings(bind_target.as_deref(), &result, &sync_outcomes)
    } else if upsert_provider_id.is_some() && result.is_ok() {
        // 「谁绑了这条」用**变更后**的 bindings 判定(仍在 STORE_LOCK 临界
        // 区内重读;provider 被删时 sync 的悬空分支已清绑定,必须读最新值)。
        let bindings = load_library(store_path)
            .map(|store| bindings_of(&store))
            .unwrap_or_default();
        upsert_target_warnings(upsert_provider_id.as_deref(), &bindings, &sync_outcomes)
    } else {
        Vec::new()
    };
    if let Some(note) = migration {
        notes.push(LogNote::migration(note));
    }
    let route_inputs_changed = !is_list
        || legacy_library_written
        || v2_library_written
        || auto_protocols_changed
        || adopted_bindings
        || matches!(synced_bindings, SyncedBindings::Saved);
    (notes, result, warnings, route_inputs_changed)
}

/// `LibraryOp::Bind` 目标 agent 的收敛警告提取(2026-10-07 review P2):
/// 只有 Bind 且绑定成功时才带警告上屏;其余 op / 失败路径恒空。
/// info 类 sentinel(快照留痕 / 主动取消通告)只落 app_log 不上屏
/// (2026-10-15,`is_info_only_sync_sentinel`)。
fn bind_target_warnings(
    bind_target: Option<&str>,
    result: &Result<Vec<ModelProvider>, String>,
    sync_outcomes: &[crate::agent_model_sync::AgentSyncOutcome],
) -> Vec<String> {
    match bind_target {
        Some(agent_id) if result.is_ok() => sync_outcomes
            .iter()
            .find(|o| o.agent_id == agent_id)
            .map(|o| {
                o.warnings
                    .iter()
                    .filter(|w| !is_info_only_sync_sentinel(w))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Upsert 落定后的 provider id:自带 id 直接取用(更新 / 采纳客户端 id 同
/// 口径);空 id(新增)时最终 id 由 `upsert_provider_locked` 在临界区内
/// 铸成并 push 到 providers 末尾,从结果反解。
fn upsert_target_id_of(requested_id: &str, providers: &[ModelProvider]) -> Option<String> {
    if requested_id.is_empty() {
        providers.last().map(|p| p.id.clone())
    } else {
        Some(requested_id.to_string())
    }
}

/// `LibraryOp::Upsert` 的上屏警告提取:绑了本次变更
/// provider 的**全部** agent 的收敛警告合集(保持 outcome 顺序,按 agent_id
/// 去重)。`bindings` 必须是**变更后**的(编排层在锁内重读);调用方已保证只在
/// 变更成功时进来(失败路径错误本身已说明问题)。
fn upsert_target_warnings(
    provider_id: Option<&str>,
    bindings: &BTreeMap<String, String>,
    sync_outcomes: &[crate::agent_model_sync::AgentSyncOutcome],
) -> Vec<String> {
    let Some(provider_id) = provider_id else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    let mut warnings = Vec::new();
    for outcome in sync_outcomes {
        if bindings.get(&outcome.agent_id).map(String::as_str) != Some(provider_id) {
            continue;
        }
        // 一个 agent 理论上一个 outcome;防御重复(去重口径 = agent_id)。
        if seen.insert(outcome.agent_id.clone()) {
            warnings.extend(
                outcome
                    .warnings
                    .iter()
                    .filter(|w| !is_info_only_sync_sentinel(w))
                    .cloned(),
            );
        }
    }
    warnings
}
fn edit_failure_reason(error: &str) -> &'static str {
    if matches!(
        error,
        "model_provider_edit_conflict" | "model_provider_configuration_changed"
    ) {
        "edit_conflict"
    } else if error.contains("keychain") || error.contains("credential") {
        "credential_failed"
    } else if error.starts_with("agent_model_sync_") || error.starts_with("gateway_route_snapshot_")
    {
        "sync_failed"
    } else if error.starts_with("model_provider_") || error == "model_library_migration_pending" {
        "edit_rejected"
    } else {
        "storage_failed"
    }
}

/// 命令层薄包装:把 [`mutate_library`] 的结果补上失败事件名与 app_log。
/// `gateway` 透传收敛(见 mutate_library);**pub(crate)**(2026-10-13,
/// 模型网关 §15.3):gateway_tauri 的启停翻转触发点复用同一条编排
/// (`LibraryOp::List` 带翻转后的快照跑全量 sync)。
pub(crate) fn run_library_op(
    store_path: &Path,
    legacy_path: &Path,
    home: &Path,
    op: LibraryOp,
    keys: &mut dyn KeyStore,
    mode: &GatewaySyncMode,
) -> Outcome<Vec<ModelProvider>> {
    run_library_op_with_mode(store_path, legacy_path, home, op, keys, || mode.clone())
}

/// 持有 STORE_LOCK 时，在登记和同步配置前读取网关模式。读取只触及设置与
/// 运行态，不重建路由，也不调用 Keychain。
pub(crate) fn run_library_op_with_mode(
    store_path: &Path,
    legacy_path: &Path,
    home: &Path,
    op: LibraryOp,
    keys: &mut dyn KeyStore,
    mut read_mode: impl FnMut() -> GatewaySyncMode,
) -> Outcome<Vec<ModelProvider>> {
    let event = op.failure_event();
    let (mut notes, result, warnings, route_inputs_changed) =
        mutate_library_with_mode(store_path, legacy_path, home, op, keys, &mut read_mode);
    if let Err(e) = &result {
        if matches!(
            event,
            "model_library_upsert_failed" | "model_library_delete_failed"
        ) {
            notes.push(LogNote::warn(
                serde_json::json!({"event": event, "reason": edit_failure_reason(e)}),
            ));
        } else {
            notes.push(LogNote::failure(event, e.clone()));
        }
    }
    Outcome {
        notes,
        route_inputs_changed,
        // 读路径收口(2026-10-22):所有把 provider 列表返回给前端的
        // LibraryOp 命令都走本函数 —— 在这里统一填 `effective_thinking`
        // (有效值 = 显式声明 ∪ capabilities ∪ 目录蒸馏),前端不必自己
        // 再推导一遍(此前前端只有「库行显式声明」一条弱兜底,网关一关
        // 徽标就闪没)。**写盘不填** —— 落盘只经 `normalize_provider`
        // (强制把 `effective_thinking` 置 None)。
        result: result.map(providers_for_read),
        warnings,
    }
}

fn run_provider_edit_with_gateway(
    store_path: &Path,
    legacy_path: &Path,
    home: &Path,
    op: LibraryOp,
    keys: &mut dyn KeyStore,
    mut read_mode: impl FnMut() -> GatewaySyncMode,
    mut publish_routes: impl FnMut(&mut Vec<LogNote>),
) -> Outcome<Vec<ModelProvider>> {
    let mut synced_ready = None;
    let mut out = run_library_op_with_mode(store_path, legacy_path, home, op, keys, || {
        let mode = read_mode();
        synced_ready = mode
            .active()
            .and_then(|gateway| gateway.credential_ready.clone());
        mode
    });
    if out.result.is_err() {
        return out;
    }
    publish_routes(&mut out.notes);

    // 首轮用的是编辑前的网关凭据集合。路由发布后，按库锁内的当前事实
    // 补齐或移除其它供应商的候选。常规模型编辑未改变就绪集合时跳过。
    let bindings_saved = {
        let _guard = STORE_LOCK.lock();
        let mode = read_mode();
        let readiness_changed = mode
            .active()
            .and_then(|gateway| gateway.credential_ready.as_ref())
            .is_some_and(|ready| Some(ready) != synced_ready.as_ref());
        if !readiness_changed {
            return out;
        }
        let (_, notes, bindings) = sync_locked(store_path, home, keys, &mode, None);
        out.notes.extend(notes);
        matches!(bindings, SyncedBindings::Saved)
    };
    if bindings_saved {
        publish_routes(&mut out.notes);
    }
    out
}

#[tauri::command]
pub async fn model_library_editor_get(
    provider_id: String,
) -> Result<ModelProviderEditorSnapshot, String> {
    let path = store_path()?;
    tauri::async_runtime::spawn_blocking(move || {
        let mut snapshot = read_editor_snapshot(&path, &provider_id)?;
        snapshot.provider = providers_for_read(vec![snapshot.provider]).remove(0);
        Ok(snapshot)
    })
    .await
    .map_err(|_| "model_library_editor_read_failed".to_string())?
}

#[tauri::command]
pub async fn model_library_list(
    app: AppHandle,
    state: State<'_, AuthState>,
) -> Result<Vec<ModelProvider>, String> {
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    let store = store_path()?;
    let legacy = legacy_path()?;
    let home = agent_base_home()?;
    gateway_tauri::recover_app_gateway_for_external_access(&app, "model_library_list").await;
    let out = tauri::async_runtime::spawn_blocking(move || {
        let mut keys = KeychainStore { region, staging };
        // 库操作持锁读取网关模式；释放 STORE_LOCK 后重建运行中的路由快照。
        // Task 6:v1→v2 迁移已收编进漏斗(mutate_library 同一把锁内),
        // 命令层不再单独触发。
        let mut out =
            run_library_op_with_mode(&store, &legacy, &home, LibraryOp::List, &mut keys, || {
                gateway_tauri::snapshot_for_sync(&app)
            });
        let _ = gateway_tauri::push_snapshot_after_list(&app, &mut out);
        out
    })
    .await
    .map_err(|e| format!("model_library_list join error: {e}"))?;
    log_notes(out.notes).await;
    out.result
}

fn complete_strict_sync_after_route_push(
    out: &mut Outcome<Vec<ModelProvider>>,
    route_push: Result<(), String>,
) {
    if out.result.is_ok() {
        if let Err(error) = route_push {
            out.result = Err(error);
        }
    }
}

// tauri-macros 2.x 默认把顶层参数 wire 键转 camelCase(`agentId`);前端
// `modelLibrarySync` 发的是 snake_case `{ agent_id }`。缺了本属性时
// `Option<String>` 会把缺失参数静默解析成 None —— 「配置优化」永远退化成
// 全量 Sync,按 agent 作用域冒错的修复在生产中不可达(2026-10-30 review
// Important)。回归锁见 `model_library_sync_ipc_key_is_snake_case`。
#[tauri::command(rename_all = "snake_case")]
pub async fn model_library_sync(
    app: AppHandle,
    state: State<'_, AuthState>,
    agent_id: Option<String>,
) -> Result<Vec<ModelProvider>, String> {
    if let Some(id) = agent_id.as_deref() {
        if !crate::agent_config::SUPPORTED_AGENT_IDS.contains(&id) {
            return Err(format!(
                "model_agent_unsupported:{}",
                clamp_sentinel_payload(id)
            ));
        }
    }
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    let store = store_path()?;
    let legacy = legacy_path()?;
    let home = agent_base_home()?;
    gateway_tauri::recover_app_gateway_for_external_access(&app, "model_library_sync").await;
    let out = tauri::async_runtime::spawn_blocking(move || {
        let mut keys = KeychainStore { region, staging };
        let op = match agent_id {
            Some(agent_id) => LibraryOp::SyncScoped { agent_id },
            None => LibraryOp::Sync,
        };
        let mut out = run_library_op_with_mode(&store, &legacy, &home, op, &mut keys, || {
            gateway_tauri::snapshot_for_sync(&app)
        });
        let route_push = gateway_tauri::push_snapshot_after_mutate(&app, &mut out.notes);
        complete_strict_sync_after_route_push(&mut out, route_push);
        out
    })
    .await
    .map_err(|e| format!("model_library_sync join error: {e}"))?;
    log_notes(out.notes).await;
    out.result
}

/// `model_library_upsert` 的返回(wire snake_case):收敛后的完整 provider
/// 列表 + 绑了该 provider 的 agent 的非致命警告合集(2026-10-07 review P2
/// 收口;2026-10-16 Task 6 字段从 `entries` 换 `providers`)。
#[derive(Serialize)]
pub struct ModelLibraryUpsertOutcome {
    pub providers: Vec<ModelProvider>,
    pub warnings: Vec<String>,
}

#[tauri::command]
pub async fn model_library_upsert(
    app: AppHandle,
    state: State<'_, AuthState>,
    provider: ModelProvider,
    api_key: Option<String>,
    // 2026-09-10 复审 n5:命令参数上的 `#[serde(default)]` 是**空操作**
    // (tauri-macros 只取参数名,参数上的属性被整个丢弃),而
    // `CommandItem::deserialize` 对缺键直接报 "missing required key" ——
    // 要可选语义只有一个写法:`Option` + 在命令体里给默认值。TS 侧仍照常
    // 传 `clearApiKey: false`,行为不变。
    clear_api_key: Option<bool>,
    edit: ModelProviderEdit,
) -> Result<ModelLibraryUpsertOutcome, String> {
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    let store = store_path()?;
    let legacy = legacy_path()?;
    let home = agent_base_home()?;
    gateway_tauri::recover_app_gateway_for_external_access(&app, "model_library_upsert").await;
    let id_for_cleanup = provider.id.clone();
    let store_for_recheck = store.clone();
    let app_for_cleanup = app.clone();
    let (out, revoke_id) = tauri::async_runtime::spawn_blocking(move || {
        let mut keys = KeychainStore { region, staging };
        // review Minor:显式从 oauth 切回 api_key 时,旧 token 包必须像
        // delete 一样清掉(否则留在 keychain 里、切回 oauth 时被静默复用,
        // 在途 flow 还会给一个已声明 api_key 的 provider 落凭据)。旧
        // auth_kind 只能从操作前的库读出来(`run_library_op` 之后已被覆盖)。
        let was_oauth = if id_for_cleanup.is_empty() {
            false
        } else {
            load_library(&store)
                .ok()
                .and_then(|s| providers_of(&s).ok())
                .is_some_and(|providers| {
                    providers
                        .iter()
                        .any(|p| p.id == id_for_cleanup && provider_auth_kind(p) == "oauth")
                })
        };
        let out = run_provider_edit_with_gateway(
            &store,
            &legacy,
            &home,
            LibraryOp::Upsert {
                provider: Box::new(provider),
                api_key,
                clear_api_key: clear_api_key.unwrap_or(false),
                edit,
            },
            &mut keys,
            || gateway_tauri::snapshot_for_sync(&app),
            |notes| {
                let _ = gateway_tauri::push_snapshot_after_mutate(&app, notes);
            },
        );
        // 落定后的生效值:op 成功且该 provider 已不是 oauth → 清凭据。
        let revoke_id = out
            .result
            .as_ref()
            .ok()
            .filter(|_| was_oauth)
            .and_then(|providers| {
                providers
                    .iter()
                    .find(|p| p.id == id_for_cleanup)
                    .filter(|p| provider_auth_kind(p) != "oauth")
                    .map(|p| p.id.clone())
            });
        (out, revoke_id)
    })
    .await
    .map_err(|e| format!("model_library_upsert join error: {e}"))?;
    let warnings = out.warnings;
    log_notes(out.notes).await;
    if let Some(id) = revoke_id {
        // review Minor:cleanup 在锁外且与 op 有时间差(还在 spawn_blocking
        // 里做了一次 keychain / 快照推送)—— 并发的另一次 upsert 可能已把
        // auth_kind 切回 oauth。删凭据前重新读库复核,避免把刚重新启用的
        // 凭据清掉(残留窗口收窄到「复核与删除之间」,非零但极小)。
        let still_not_oauth = {
            let store = store_for_recheck;
            let id = id.clone();
            tauri::async_runtime::spawn_blocking(move || {
                load_library(&store)
                    .ok()
                    .and_then(|s| providers_of(&s).ok())
                    .and_then(|providers| {
                        providers
                            .iter()
                            .find(|p| p.id == id)
                            .map(|p| provider_auth_kind(p) != "oauth")
                    })
                    .unwrap_or(false)
            })
            .await
            .unwrap_or(false)
        };
        if still_not_oauth {
            let cleanup_notes = crate::provider_oauth::cleanup_provider_oauth(
                &app_for_cleanup,
                region,
                staging,
                &id,
            )
            .await;
            log_notes(cleanup_notes).await;
        }
    }
    out.result.map(|providers| ModelLibraryUpsertOutcome {
        providers,
        warnings,
    })
}

/// 删除一个 provider(`p_` id)。Phase 3 Task 3:op 返回后对 id 做
/// best-effort OAuth 清理(keychain token + 内存缓存 / expired 标记 / flow
/// entry)—— **不在 STORE_LOCK 内**,失败只记 warn,不影响命令结果。
#[tauri::command]
pub async fn model_library_delete(
    app: AppHandle,
    state: State<'_, AuthState>,
    id: String,
    expected_revision: String,
) -> Result<Vec<ModelProvider>, String> {
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    let store = store_path()?;
    let legacy = legacy_path()?;
    let home = agent_base_home()?;
    gateway_tauri::recover_app_gateway_for_external_access(&app, "model_library_delete").await;
    let id_for_cleanup = id.clone();
    let app_for_cleanup = app.clone();
    let out = tauri::async_runtime::spawn_blocking(move || {
        let mut keys = KeychainStore { region, staging };
        run_provider_edit_with_gateway(
            &store,
            &legacy,
            &home,
            LibraryOp::Delete {
                id,
                expected_revision,
            },
            &mut keys,
            || gateway_tauri::snapshot_for_sync(&app),
            |notes| {
                let _ = gateway_tauri::push_snapshot_after_mutate(&app, notes);
            },
        )
    })
    .await
    .map_err(|e| format!("model_library_delete join error: {e}"))?;
    log_notes(out.notes).await;
    // Phase 3 Task 3:provider 已从库消失 → 其 OAuth token 与内存态一并清掉
    // (best-effort;失败只留 warn 级 app_log)。**仅 op 成功时**执行
    // (review round-1 M-5:delete 失败(如库不可写)时 provider 仍在库,
    // 误清凭据会让用户被迫重新登录)。
    if out.result.is_ok() {
        let cleanup_notes = crate::provider_oauth::cleanup_provider_oauth(
            &app_for_cleanup,
            region,
            staging,
            &id_for_cleanup,
        )
        .await;
        log_notes(cleanup_notes).await;
    }
    out.result
}

/// `agents_model_bind` 的返回(wire snake_case):收敛后的 status + 目标 agent
/// 的非致命警告。2026-10-07 review P2:codex 模型 catalog 生成失败这类警告
/// 此前只落 warn 级 app_log(`agent_model_catalog_warning`),面板显示「使用
/// 中」而模型实际找不到 —— 用户必须当场看到。
#[derive(Serialize)]
pub struct ModelBindOutcome {
    pub status: crate::agent_config::ModelConfigStatus,
    pub warnings: Vec<String>,
}

/// 把 agent 绑定到库 provider 的某个模型(2026-10-16 Task 6:参数从
/// `entry_id` 换 `{provider_id, model_id}`),并让编排里的 sync 按该绑定收敛
/// agent 配置;
/// 返回收敛后的 status + 目标 agent 的非致命警告(免去前端再发一次 get)。
///
/// base_url / model / api_key 全部由 Rust 从库 + keychain 解析,**调用方无法
/// 指定** —— 这是「模型库是唯一写入点」的 IPC 面(2026-09-10 §3.4)。
///
/// 取 status 的时序:先 `run_library_op_with_mode(Bind)`(锁内完成绑定 + 收敛),**锁在
/// `mutate_library` 返回时已释放**,再走 `status_with_binding` 取一次 ——
/// status 计算自身要取 `STORE_LOCK`(`adopt_binding_for`),在持锁区间内调用会
/// 自锁。
#[tauri::command]
pub async fn agents_model_bind(
    app: AppHandle,
    state: State<'_, AuthState>,
    agent_id: String,
    provider_id: String,
    model_id: String,
) -> Result<ModelBindOutcome, String> {
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    let store = store_path()?;
    let legacy = legacy_path()?;
    let base = agent_base_home()?;
    gateway_tauri::recover_app_gateway_for_external_access(&app, "agents_model_bind").await;
    // 闭包返回类型不写标注:两处类型都能从函数体推出,而显式标注这个
    // 嵌套元组会触发 clippy::type_complexity(`-W` 之外没人要求它变复杂)。
    let (out, status) = tauri::async_runtime::spawn_blocking(move || {
        let mut keys = KeychainStore { region, staging };
        let mut out = run_library_op_with_mode(
            &store,
            &legacy,
            &base,
            LibraryOp::Bind {
                agent_id: agent_id.clone(),
                provider_id,
                model_id,
            },
            &mut keys,
            || gateway_tauri::snapshot_for_sync(&app),
        );
        let _ = gateway_tauri::push_snapshot_after_mutate(&app, &mut out.notes);
        // 绑定 / 收敛失败时不再取 status(前端保留旧 status,错误已经说明问题)。
        // status 内部登记时重新读取网关模式；登记改了绑定再推一次路由快照。
        let status = out.result.is_ok().then(|| {
            let (result, mut status_notes, changed) =
                crate::agent_config::status_with_binding(&base, &agent_id, region, staging, || {
                    gateway_tauri::snapshot_for_sync(&app)
                });
            if changed {
                let _ = gateway_tauri::push_snapshot_after_mutate(&app, &mut status_notes);
            }
            (result, status_notes)
        });
        (out, status)
    })
    .await
    .map_err(|e| format!("agents_model_bind join error: {e}"))?;
    let bind_warnings = out.warnings.clone();
    log_notes(out.notes).await;
    out.result?;
    match status {
        Some((result, notes)) => {
            log_notes(notes).await;
            result.map(|status| ModelBindOutcome {
                status,
                warnings: bind_warnings,
            })
        }
        None => Err("agents_model_bind: status 未计算(内部错误)".into()),
    }
}

/// 解除某个 agent 对当前绑定目标的绑定:只 un-apply 该 agent 的 kaya 配置 +
/// 清该绑定;provider 本身与其它 agent 不受影响。返回清绑定后的库列表,免去
/// 前端再发一次 `model_library_list`。
#[tauri::command]
pub async fn agents_model_unbind(
    app: AppHandle,
    state: State<'_, AuthState>,
    agent_id: String,
) -> Result<Vec<ModelProvider>, String> {
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    let store = store_path()?;
    let legacy = legacy_path()?;
    let home = agent_base_home()?;
    gateway_tauri::recover_app_gateway_for_external_access(&app, "agents_model_unbind").await;
    let out = tauri::async_runtime::spawn_blocking(move || {
        let mut keys = KeychainStore { region, staging };
        let mut out = run_library_op_with_mode(
            &store,
            &legacy,
            &home,
            LibraryOp::Unbind { agent_id },
            &mut keys,
            || gateway_tauri::snapshot_for_sync(&app),
        );
        let _ = gateway_tauri::push_snapshot_after_mutate(&app, &mut out.notes);
        out
    })
    .await
    .map_err(|e| format!("agents_model_unbind join error: {e}"))?;
    log_notes(out.notes).await;
    out.result
}

/// §17.3(2026-10-14 严格边界):翻转该 agent 的 per-agent 网关开关(「经
/// 网关路由」)。编排与 Bind 同一条:同一把 `STORE_LOCK` 内置位 + 落盘 →
/// force 全量 sync(显式用户动作,绕过 §17.4 裁决与 Skipped 落点,直接按
/// 期望形态收敛 —— via=true + Active → 网关形态;via=true + 网关未启用 →
/// Revoke(不写配置,撤除 kaya 痕迹),「将在网关启用后生效」的文案由前端
/// 负责;via=false → Revoke(撤除 kaya 托管配置,真实 base_url / key 永不
/// 落配置))→ Active 时重推路由快照。返回收敛后的 status + 警告(同
/// `agents_model_bind` 的 ModelBindOutcome)。
///
/// owner 闸(与 `gateway_set_flags` 同 sentinel 同语义):活异 variant 持有
/// 时 fail-closed —— 置位只写库而配置归 owner 的收敛循环管,会造成「开关
/// 开了、配置不动」的假状态。
#[tauri::command]
pub async fn agents_model_set_via_gateway(
    app: AppHandle,
    state: State<'_, AuthState>,
    agent_id: String,
    via_gateway: bool,
) -> Result<ModelBindOutcome, String> {
    gateway_tauri::ensure_switch_allowed(&app)?;
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    let store = store_path()?;
    let legacy = legacy_path()?;
    let base = agent_base_home()?;
    gateway_tauri::recover_app_gateway_for_external_access(&app, "agents_model_set_via_gateway")
        .await;
    let (out, status) = tauri::async_runtime::spawn_blocking(move || {
        let mut keys = KeychainStore { region, staging };
        let mut out = run_library_op_with_mode(
            &store,
            &legacy,
            &base,
            LibraryOp::SetViaGateway {
                agent_id: agent_id.clone(),
                via_gateway,
            },
            &mut keys,
            || gateway_tauri::snapshot_for_sync(&app),
        );
        let _ = gateway_tauri::push_snapshot_after_mutate(&app, &mut out.notes);
        // 与 agents_model_bind 同款的锁后 status(收敛后的真实形态回传给面板);
        // status 内部登记改了绑定时(M-b)再推一次路由快照。
        let status = out.result.is_ok().then(|| {
            let (result, mut status_notes, changed) =
                crate::agent_config::status_with_binding(&base, &agent_id, region, staging, || {
                    gateway_tauri::snapshot_for_sync(&app)
                });
            if changed {
                let _ = gateway_tauri::push_snapshot_after_mutate(&app, &mut status_notes);
            }
            (result, status_notes)
        });
        (out, status)
    })
    .await
    .map_err(|e| format!("agents_model_set_via_gateway join error: {e}"))?;
    let warnings = out.warnings.clone();
    log_notes(out.notes).await;
    out.result?;
    match status {
        Some((result, notes)) => {
            log_notes(notes).await;
            result.map(|status| ModelBindOutcome { status, warnings })
        }
        None => Err("agents_model_set_via_gateway: status 未计算(内部错误)".into()),
    }
}

/// 2026-10-19(全量模型目录 Task 2):翻转该 agent 的「只显示绑定模型」
/// 开关(`only_bound_model`)。与 `agents_model_set_via_gateway` 同一条
/// 编排:同一把 `STORE_LOCK` 内置位 + 落盘 → force sync 该 agent(切换后
/// picker / catalog 立即按新口径重写)→ Active 时重推路由快照。
///
/// 返回收敛后的完整 provider 列表(同 `agents_model_unbind`);无绑定 /
/// legacy 载体 → Err(`model_agent_not_bound` sentinel,前端本地化)。
/// 顶层参数默认 camelCase(tauri-macros):JS 传 `{ agentId, onlyBoundModel }`。
#[tauri::command]
pub async fn agents_model_set_scope(
    app: AppHandle,
    state: State<'_, AuthState>,
    agent_id: String,
    only_bound_model: bool,
) -> Result<Vec<ModelProvider>, String> {
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    let store = store_path()?;
    let legacy = legacy_path()?;
    let base = agent_base_home()?;
    gateway_tauri::recover_app_gateway_for_external_access(&app, "agents_model_set_scope").await;
    let out = tauri::async_runtime::spawn_blocking(move || {
        let mut keys = KeychainStore { region, staging };
        let mut out = run_library_op_with_mode(
            &store,
            &legacy,
            &base,
            LibraryOp::SetModelScope {
                agent_id,
                only_bound_model,
            },
            &mut keys,
            || gateway_tauri::snapshot_for_sync(&app),
        );
        let _ = gateway_tauri::push_snapshot_after_mutate(&app, &mut out.notes);
        out
    })
    .await
    .map_err(|e| format!("agents_model_set_scope join error: {e}"))?;
    log_notes(out.notes).await;
    out.result
}

/// 2026-10-19(全量模型目录 Task 13,spec §7.4):翻转 codex 的「全局接管」
/// 开关(`global_takeover`)。与 `agents_model_set_via_gateway` 同一条编排:
/// 同一把 `STORE_LOCK` 内置位 + 落盘 → force sync codex(base
/// `config.toml` 立即按开关写入 / 恢复,快照先行)→ Active 时重推路由
/// 快照。返回收敛后的 status + 警告(同 `agents_model_set_via_gateway`
/// 的 ModelBindOutcome;**只回结果,不回 key**)。只对 codex 生效:其它
/// agent → Err(`model_agent_unsupported` sentinel,前端本地化);
/// 无绑定 / legacy 载体 → Err(`model_agent_not_bound`)。
///
/// owner 闸(与 `agents_model_set_via_gateway` 同 sentinel 同语义):活异
/// variant 持有时 fail-closed。顶层参数默认 camelCase(tauri-macros):
/// JS 传 `{ agentId, enabled }`。
#[tauri::command]
pub async fn agents_model_set_global_takeover(
    app: AppHandle,
    state: State<'_, AuthState>,
    agent_id: String,
    enabled: bool,
) -> Result<ModelBindOutcome, String> {
    gateway_tauri::ensure_switch_allowed(&app)?;
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    let store = store_path()?;
    let legacy = legacy_path()?;
    let base = agent_base_home()?;
    gateway_tauri::recover_app_gateway_for_external_access(
        &app,
        "agents_model_set_global_takeover",
    )
    .await;
    let (out, status) = tauri::async_runtime::spawn_blocking(move || {
        let mut keys = KeychainStore { region, staging };
        let mut out = run_library_op_with_mode(
            &store,
            &legacy,
            &base,
            LibraryOp::SetGlobalTakeover {
                agent_id: agent_id.clone(),
                enabled,
            },
            &mut keys,
            || gateway_tauri::snapshot_for_sync(&app),
        );
        let _ = gateway_tauri::push_snapshot_after_mutate(&app, &mut out.notes);
        // 与 agents_model_set_via_gateway 同款的锁后 status(收敛后的真实
        // 形态回传给面板);status 内部登记改了绑定时(M-b)再推一次路由快照。
        let status = out.result.is_ok().then(|| {
            let (result, mut status_notes, changed) =
                crate::agent_config::status_with_binding(&base, &agent_id, region, staging, || {
                    gateway_tauri::snapshot_for_sync(&app)
                });
            if changed {
                let _ = gateway_tauri::push_snapshot_after_mutate(&app, &mut status_notes);
            }
            (result, status_notes)
        });
        (out, status)
    })
    .await
    .map_err(|e| format!("agents_model_set_global_takeover join error: {e}"))?;
    let warnings = out.warnings.clone();
    log_notes(out.notes).await;
    out.result?;
    match status {
        Some((result, notes)) => {
            log_notes(notes).await;
            result.map(|status| ModelBindOutcome { status, warnings })
        }
        None => Err("agents_model_set_global_takeover: status 未计算(内部错误)".into()),
    }
}

// ---------------------------------------------------------------------------
// agent_config 命令层用的绑定入口(agents_model_config_get / agents_model_bind)
// ---------------------------------------------------------------------------

/// `agents_model_config_get` 用:对该 agent 跑一次单 agent 登记(并顺带收敛
/// 悬空绑定),返回登记后的绑定 id(无绑定 → None)+ 要记的日志 + bindings
/// 是否有改动(M-b:改动时调用方在 Active 网关下重推路由快照)。读取绝不因
/// 登记失败中断。
///
/// 登记与读绑定在**同一个临界区**内完成(M3:分开取锁的话,两段之间别的
/// 调用删掉该条目 + 清绑定,这里就会把一条已经不存在的绑定当事实报给面板)。
///
/// `mode`(§14.5,T11 review 收口):读路径此前硬编码 `Disabled` 进
/// adopt_locked —— ForeignOwned 下悬空绑定收敛仍会 un-apply 写配置,与
/// 「不参与写配置」互斥。命令层在锁外装配真实三态传入。
pub(crate) fn adopt_binding_for(
    store_path: &Path,
    home: &Path,
    agent_id: &str,
    keys: &dyn KeyStore,
    read_mode: impl FnOnce() -> GatewaySyncMode,
) -> (Option<String>, Vec<LogNote>, bool) {
    let _guard = STORE_LOCK.lock();
    let (notes, changed) = adopt_locked(store_path, home, Some(agent_id), keys, &read_mode());
    let binding = load_library(store_path)
        .ok()
        .and_then(|store| bindings_of(&store).get(agent_id).cloned());
    (binding, notes, changed)
}

/// 生产 keychain 的 `KeyStore` 构造(类型私有,调用方拿 trait object)。
/// 一个 agent 的 status 里要填「绑定条目的 key 是否存在」(m2),那是 keychain
/// 读 —— 与模型库 CRUD 同一个 service namespace(region / staging 决定)。
/// Send(2026-09-15,远程 1-D):remote_tauri 的 resolve_remote_chat_config
/// 调用要把 store 移进 spawn_blocking(keyring 是同步 API),故带上 Send 界。
pub(crate) fn keychain_store(region: Region, staging: bool) -> Box<dyn KeyStore + Send> {
    Box::new(KeychainStore { region, staging })
}

/// 绑定条目在 keychain 里是否有非空 key。**只回存在与否,绝不出 key 本身**
/// (m2:status 要跨 IPC 边界,key 不能跟着走)。keychain 读失败 → None
/// (面板退化成「没有存在性信号」,而不是整个 status 报错)。
pub(crate) fn entry_key_present(entry_id: &str, keys: &mut dyn KeyStore) -> Option<bool> {
    match keys.get(&api_key_name(entry_id)) {
        Ok(value) => Some(value.is_some_and(|k| !k.trim().is_empty())),
        Err(e) => {
            eprintln!("[models] read keychain key presence for {entry_id} failed: {e}");
            None
        }
    }
}

/// 「绑定条目的 key」该查哪个 keychain 键名(2026-10-17 review M-8):
/// 新形状绑定的目标 id 即 provider id,直查;**legacy 载体**绑定
/// (迁移没能改写的 `m_` 目标)的 key 已被 v1→v2 迁移搬到
/// `llm_api_key_<p_id>` 并删旧键 —— 必须经 provider 的 `legacy_entry_id`
/// 解析出归宿 provider 再查,否则有 key 也误报 false。
/// 解析不出(库读失败 / 归宿 provider 不在库)回退绑定目标 id(旧行为,
/// 窄态不回归:悬空 legacy 绑定维持「按 m_ id 查」的既有口径)。
pub(crate) fn binding_key_target(
    store: &serde_json::Map<String, serde_json::Value>,
    binding: &Binding,
) -> String {
    if !binding.legacy {
        return binding.provider_id.clone();
    }
    let resolved = providers_of(store).ok().and_then(|providers| {
        providers
            .iter()
            .find(|p| p.legacy_entry_id.as_deref() == Some(binding.provider_id.as_str()))
            .map(|p| p.id.clone())
    });
    resolved.unwrap_or_else(|| binding.provider_id.clone())
}

/// 总览里一条绑定的 wire 形状(§17.2;2026-10-16 Task 6 换 v2):
/// provider_id + model_id + per-agent 网关开关。`model_id: null` = legacy
/// 载体(迁移没能改写的 v1 残留);`via_gateway: null` = 未回填的绑定
/// (读路径会经 adopt_locked 回填,正常不会带 null 出门;容错兜底)。
#[derive(Debug, Clone, Serialize)]
pub struct BindingOverviewWire {
    pub provider_id: String,
    pub model_id: Option<String>,
    pub via_gateway: Option<bool>,
    /// 2026-10-19(Task 13):codex「全局接管」开关(缺省 false;仅 codex
    /// 有意义,其它 agent 恒 false)。
    #[serde(default)]
    pub global_takeover: bool,
    /// 2026-10-19(全量目录 Task 15 前端读面):per-agent「只显示绑定模型」
    /// 开关(缺省 false)。Agents 网关卡片的 only-bound switch 初始态经
    /// 本字段读取 —— 与 `global_takeover` 同一读路径(`model_library_overview`)。
    #[serde(default)]
    pub only_bound_model: bool,
}

/// 设置页重设计(2026-10-12 spec §4):模型总览——绑定表 + 各 provider key
/// 存在性。key 本体绝不出 Rust;只回布尔(同 entry_key_present 契约)。
#[derive(Debug, Clone, Serialize)]
pub struct ModelLibraryOverview {
    /// agent_id → 绑定(含 via_gateway;不含密钥 —— AGENTS.md 既有约束)。
    pub bindings: std::collections::HashMap<String, BindingOverviewWire>,
    /// provider_id → keychain 是否有非空 key(只回布尔)。
    pub key_present: std::collections::HashMap<String, bool>,
}

/// [`model_library_overview`] 的临界区版本 —— **调用方必须已持有
/// `STORE_LOCK`** 且已跑过迁移 / 登记(命令层与 `model_library_list` 同一
/// 条读路径)。`entry_key_present` 读失败(None)按 false 计:状态点退化为
/// 「没有 key」,而不是整条 overview 报错。
fn overview_locked(
    store_path: &Path,
    keys: &mut dyn KeyStore,
) -> Result<ModelLibraryOverview, String> {
    let store = load_library(store_path)?;
    let bindings = bindings_detail_of(&store)
        .into_iter()
        .map(|(agent, b)| {
            (
                agent,
                BindingOverviewWire {
                    provider_id: b.provider_id,
                    model_id: b.model_id,
                    via_gateway: b.via_gateway,
                    global_takeover: b.global_takeover,
                    only_bound_model: b.only_bound_model,
                },
            )
        })
        .collect();
    let providers = providers_of(&store)?;
    let key_present = providers
        .iter()
        .map(|p| {
            (
                p.id.clone(),
                entry_key_present(&p.id, keys).unwrap_or(false),
            )
        })
        .collect();
    Ok(ModelLibraryOverview {
        bindings,
        key_present,
    })
}

/// 设置页模型状态卡的总览读口:一次返回「哪些 agent 绑定了哪条条目」+
/// 「每条目在 keychain 里有没有 key」。读路径与 `model_library_list` 同口径
/// (同一把 `STORE_LOCK` 内 migrate → adopt(顺带收敛悬空绑定)→ 读),
/// 常规总览不跑sync;一次性protocols迁移实际清理行时复用sync_locked更新agent投影。
///
/// T11 review 收口:mode 与各 LibraryOp 命令同纪律(锁外装配真实三态,
/// ForeignOwned 下 adopt 跳过悬空收敛,不写配置);adopt 改了绑定时
/// (M-b)锁释放后向 Active 网关重推路由快照。
///
/// 2026-10-28:本命令首次触发一次性 protocols 迁移时同样重推快照 —— 迁移改
/// 变模型的协议归属 ⇒ 网关目录投影变化,不刷新要等下一个 LibraryOp 才生效
/// (见 [`overview_push_needed`])。只有实际清理行时才同步 agent config。
#[tauri::command]
pub async fn model_library_overview(
    app: AppHandle,
    state: State<'_, AuthState>,
) -> Result<ModelLibraryOverview, String> {
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    let store = store_path()?;
    let legacy = legacy_path()?;
    let home = agent_base_home()?;
    gateway_tauri::recover_app_gateway_for_external_access(&app, "model_library_overview").await;
    let out = tauri::async_runtime::spawn_blocking(move || {
        let mut keys = KeychainStore { region, staging };
        let (mut notes, result) = overview_with(
            store.as_path(),
            legacy.as_path(),
            &home,
            &mut keys,
            || gateway_tauri::snapshot_for_sync(&app),
            |notes| {
                let _ = gateway_tauri::push_snapshot_after_mutate(&app, notes);
            },
        );
        if let Err(e) = &result {
            notes.push(LogNote::failure("model_library_overview_failed", e.clone()));
        }
        (notes, result)
    })
    .await
    .map_err(|e| format!("model_library_overview join error: {e}"))?;
    log_notes(out.0).await;
    out.1
}

/// 与真实overview共用的可注入编排;STORE_LOCK 内迁移/收敛,释放后推网关。
fn overview_with(
    store: &Path,
    legacy: &Path,
    home: &Path,
    keys: &mut dyn KeyStore,
    read_mode: impl Fn() -> GatewaySyncMode,
    push: impl FnOnce(&mut Vec<LogNote>),
) -> (Vec<LogNote>, Result<ModelLibraryOverview, String>) {
    let mut notes = Vec::new();
    let (result, bindings_changed, protocols_migrated) = {
        let _guard = STORE_LOCK.lock();
        // 迁移失败不阻塞:记 note,按库现状返回(与 list 同策略)。
        let migration = migrate_note(store, legacy, keys);
        // Task 6:v1→v2 迁移在锁内先跑(overview 不经 mutate_library,
        // 自己承担漏斗同款触发点),先迁再读,overview 反映迁移后形态。
        let backup = migration_backup_path(store);
        notes.extend(migration_v2_note(migrate_store_v1_to_v2_locked(
            store, &backup, keys,
        )));
        // 2026-10-28:一次性 protocols 迁移(与漏斗同款触发点,顺序在
        // v1→v2 之后、adopt 之前)—— overview 反映迁移后的继承语义。
        // 先取布尔再交给 note 函数(后者按值消费结果)。
        let protocols_backup = auto_protocols_backup_path(store);
        let protocols_result = migrate_auto_protocols_locked(store, &protocols_backup);
        let protocols_migrated =
            matches!(&protocols_result, Ok(Some(report)) if report.cleared > 0);
        notes.extend(migration_auto_protocols_note(store, protocols_result));
        if let Some(note) =
            backfill_endpoint_bindings_note(backfill_legacy_endpoint_bindings_locked(store, keys))
        {
            notes.push(note);
        }
        let (adopt_notes, changed) = adopt_locked(store, home, None, keys, &read_mode());
        notes.extend(adopt_notes);
        if protocols_migrated {
            let (_, sync_notes, _) = sync_locked(store, home, keys, &read_mode(), None);
            notes.extend(sync_notes);
        }
        let result = overview_locked(store, keys);
        if let Some(note) = migration {
            notes.push(LogNote::migration(note));
        }
        (result, changed, protocols_migrated)
    };
    // M-b(T11 review):读路径上的 adopt 绑定变更(登记认领 / 悬空收敛)
    // 也改变网关路由 —— 锁释放后重推快照,否则新绑定要等下一个
    // LibraryOp 才投影。2026-10-28 同理:首次跑掉 protocols 迁移也改
    // 目录投影。仅 Active 推(函数内闸)。
    if overview_push_needed(bindings_changed, protocols_migrated) {
        push(&mut notes);
    }
    (notes, result)
}

/// 总览是否需要重推网关快照:绑定变化(M-b)或本次真的跑了 protocols 迁移
/// (迁移改变模型的协议归属 ⇒ 网关目录投影变化)。抽成纯谓词便于单测,不必
/// 为它起 Tauri mock。
fn overview_push_needed(bindings_changed: bool, protocols_migrated: bool) -> bool {
    bindings_changed || protocols_migrated
}

// ---------------------------------------------------------------------------
// 测试:tempdir 注入 store/legacy 路径 + 内存 fake keychain,不碰 HOME、
// 不碰真实 keychain(与 agent_providers.rs 的隔离模式一致,无需 HOME_LOCK)。
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    macro_rules! mutate {
        ($f:expr, $op:expr $(,)?) => {{
            let op = $op;
            mutate($f, op)
        }};
    }
    macro_rules! mutate_gw {
        ($f:expr, $op:expr, $mode:expr $(,)?) => {{
            let op = $op;
            mutate_gw($f, op, $mode)
        }};
    }

    use crate::agent_model_sync::GatewaySnapshot;
    use std::collections::HashMap;

    #[derive(Default)]
    struct FakeKeyStore {
        map: HashMap<String, String>,
        fail: bool,
        /// delete 专用失败开关(独立于 `fail`,用于「set 成功但 delete 失败」)。
        fail_delete: bool,
        /// get 专用失败开关(同步读 key 失败时的降级路径)。
        fail_get: bool,
        /// 第 N 次 set 起失败(1-based);None = 从不。用于「批量导入中途失败」。
        fail_set_from: Option<usize>,
        set_calls: usize,
        get_calls: std::cell::Cell<usize>,
        /// 第一次成功 set 后封住 store 临时路径,注入提交/恢复写库失败。
        block_store_after_set: Option<PathBuf>,
    }

    impl KeyStore for FakeKeyStore {
        fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
            self.set_calls += 1;
            if self.fail || self.fail_set_from.is_some_and(|n| self.set_calls >= n) {
                return Err("keychain unavailable (test)".into());
            }
            self.map.insert(key.to_string(), value.to_string());
            if let Some(path) = self.block_store_after_set.take() {
                std::fs::create_dir(path).unwrap();
            }
            Ok(())
        }
        fn delete(&mut self, key: &str) -> Result<(), String> {
            if self.fail || self.fail_delete {
                return Err("keychain unavailable (test)".into());
            }
            self.map.remove(key);
            Ok(())
        }
        fn get(&self, key: &str) -> Result<Option<String>, String> {
            self.get_calls.set(self.get_calls.get() + 1);
            if self.fail || self.fail_get {
                return Err("keychain unavailable (test)".into());
            }
            Ok(self.map.get(key).cloned())
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        store: PathBuf,
        legacy: PathBuf,
        /// 用户 home(agent 配置文件落在它下面)。只给「编排层」测试用 ——
        /// 那些测试会真的读写 agent 配置文件,所以 fixture 里断言没有
        /// KIMI_CODE_HOME / CODEX_HOME 覆盖(见 `orchestration_home`)。
        home: PathBuf,
        keys: FakeKeyStore,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        Fixture {
            home: dir.path().join("home"),
            store: dir.path().join("model-library.json"),
            legacy: dir.path().join("agent-providers.json"),
            keys: FakeKeyStore::default(),
            _dir: dir,
        }
    }

    /// 编排层测试要真的读 / 写 agent 配置文件:环境覆盖会让它们落到用户的
    /// 真实配置目录(测试写盘 = 动用户文件),这里直接失败而不是静默跑偏。
    fn orchestration_home(f: &Fixture) -> PathBuf {
        assert!(
            std::env::var_os("KIMI_CODE_HOME").is_none()
                && std::env::var_os("CODEX_HOME").is_none()
                && std::env::var_os("CLAUDE_CONFIG_DIR").is_none(),
            "orchestration tests inject home; unset KIMI_CODE_HOME / CODEX_HOME / CLAUDE_CONFIG_DIR first"
        );
        f.home.clone()
    }

    /// 用真实 apply 写一次 agent 配置(等价于面板「使用」按钮;绑定单独登记)。
    /// 2026-09-10:apply 契约里的 `entry_id` 已删除(它只能经 `agents_model_bind`
    /// 写),本 helper 只负责造「库外的一份 agent 配置」现场。
    fn apply_for(f: &Fixture, agent_id: &str, base_url: &str, key: &str, model: &str) {
        crate::agent_config::apply_config(
            agent_id,
            &agent_home_for(f, agent_id),
            &crate::agent_config::ModelConfigApplyArgs {
                base_url: base_url.into(),
                api_key: key.into(),
                model: model.into(),
                clear_api_key: false,
                catalog_models: Vec::new(),
                default_alias: String::new(),
                claude_api_key_snapshot: None,

                managed_keys_restorable: true,
                replace_models: false,
                takeover_entries: None,
                model_display: None,
                enabled_providers_supported: false,
                codex_base_takeover: false,
            },
        )
        .unwrap();
    }

    /// agent 侧 home(kimi-code = `~/.kimi-code` 配置目录本体;codex 是
    /// ~/.codex 本身;KIMI_CODE_HOME / CODEX_HOME 未设置,所以就是用户
    /// home 下的默认位置)。
    fn agent_home_for(f: &Fixture, agent_id: &str) -> PathBuf {
        match agent_id {
            "codex" => f.home.join(".codex"),
            "kimi-code" => f.home.join(".kimi-code"),
            _ => f.home.clone(),
        }
    }

    fn agent_config_path(f: &Fixture, agent_id: &str) -> PathBuf {
        kaya_core::agents::config::config_path_for(agent_id, &agent_home_for(f, agent_id)).unwrap()
    }

    fn agent_config_text(f: &Fixture, agent_id: &str) -> String {
        std::fs::read_to_string(agent_config_path(f, agent_id)).unwrap_or_default()
    }

    /// 写前备份路径(`write_with_backup` 的 `<file>.bak`)—— 用来断言「这次
    /// 调用到底写没写盘」:文本相等不足以证明(内容一致的重写同样会通过),
    /// 但任何一次真的落盘都会留下备份(与 agent_model_sync 测试同款断言)。
    fn agent_config_backup_path(f: &Fixture, agent_id: &str) -> PathBuf {
        PathBuf::from(format!("{}.bak", agent_config_path(f, agent_id).display()))
    }

    fn mutate(f: &mut Fixture, op: LibraryOp) -> (Vec<String>, Result<Vec<ModelProvider>, String>) {
        mutate_gw!(f, op, &GatewaySyncMode::Disabled)
    }

    /// 带网关三态的 mutate!(§15.3/§14.5 尾参)。2026-10-14 严格边界:
    /// `Disabled` = Revoke 期望态(撤除 kaya 托管配置,不写任何形态);
    /// 绑定收敛的唯一写入形态是网关形态,需要「配置真的落盘」的用例走
    /// [`gw_active`]。
    /// 2026-10-16(Task 6)过渡态:v2 库上 sync 整段跳过(Task 8 前),
    /// gw_active 只影响绑定落盘与 adopt / reconcile 行为。
    fn mutate_gw(
        f: &mut Fixture,
        op: LibraryOp,
        mode: &GatewaySyncMode,
    ) -> (Vec<String>, Result<Vec<ModelProvider>, String>) {
        let home = orchestration_home(f);
        let (notes, result, _warnings) =
            mutate_library(&f.store, &f.legacy, &home, op, &mut f.keys, mode);
        // 只把 level 与事件名带出来断言:payload 形状不是这里的关注点。
        let rendered = notes
            .iter()
            .map(|n| format!("{} {}", n.level, n.payload))
            .collect();
        (rendered, result)
    }

    /// 测试用 Active 快照(§15.3):enabled + 固定端口 + 给指定 agent 签发
    /// 占位 token(与生产「命令层保证先签发」同形态)。`credential_ready`
    /// 不设置 = `None` = **凭据状态未知**(2026-10-21 final fix wave 起字段是
    /// `Option<HashSet>`:`Some(set)` 才是覆盖全库的权威判定,`None` 时投影
    /// 不断言任何 provider 的凭据结论,只对绑定 provider 做一次核验)。
    fn gw_active(agents: &[&str]) -> GatewaySyncMode {
        GatewaySyncMode::Active(GatewaySnapshot {
            enabled: true,
            port: 19737,
            claude_direct: false,
            tokens: agents
                .iter()
                .map(|a| (a.to_string(), format!("kayagw_{a}_0123456789abcdef")))
                .collect(),
            ..GatewaySnapshot::default()
        })
    }

    /// 读盘上库文件里某 agent 的绑定目标 id。兼容三种形状:裸字符串
    /// (未回填的老 binding)、老对象(`entry_id`)与新对象(`provider_id`,
    /// Task 6)。
    fn store_bindings(f: &Fixture, agent_id: &str) -> Option<String> {
        let text = std::fs::read_to_string(&f.store).ok()?;
        let v: serde_json::Value = serde_json::from_str(&text).ok()?;
        let value = v.get("bindings")?.get(agent_id)?;
        value
            .as_str()
            .map(str::to_string)
            .or_else(|| value.get("entry_id")?.as_str().map(str::to_string))
            .or_else(|| value.get("provider_id")?.as_str().map(str::to_string))
    }

    /// 读盘上库文件里某 agent 的绑定 model_id(仅新形状有;其余 None)。
    fn store_binding_model(f: &Fixture, agent_id: &str) -> Option<String> {
        let text = std::fs::read_to_string(&f.store).ok()?;
        let v: serde_json::Value = serde_json::from_str(&text).ok()?;
        v.get("bindings")?
            .get(agent_id)?
            .get("model_id")?
            .as_str()
            .map(str::to_string)
    }

    /// 读盘上库文件里某 agent 的 via_gateway(None = 未回填的绑定 / 无绑定)。
    fn store_via_gateway(f: &Fixture, agent_id: &str) -> Option<bool> {
        let text = std::fs::read_to_string(&f.store).ok()?;
        let v: serde_json::Value = serde_json::from_str(&text).ok()?;
        v.get("bindings")?
            .get(agent_id)?
            .get("via_gateway")?
            .as_bool()
    }

    /// 读盘上库文件里某 agent 的 only_bound_model(None = 缺省 false / 无绑定)。
    fn store_only_bound_model(f: &Fixture, agent_id: &str) -> Option<bool> {
        let text = std::fs::read_to_string(&f.store).ok()?;
        let v: serde_json::Value = serde_json::from_str(&text).ok()?;
        v.get("bindings")?
            .get(agent_id)?
            .get("only_bound_model")?
            .as_bool()
    }

    /// 读盘上库文件里某 agent 的 global_takeover(None = 缺省 false / 无绑定)。
    fn store_global_takeover(f: &Fixture, agent_id: &str) -> Option<bool> {
        let text = std::fs::read_to_string(&f.store).ok()?;
        let v: serde_json::Value = serde_json::from_str(&text).ok()?;
        v.get("bindings")?
            .get(agent_id)?
            .get("global_takeover")?
            .as_bool()
    }

    // ── v2 fixture 构造器(Task 6 起的主形态)────────────────────────────

    fn ep2(base_url: &str) -> ProviderEndpointV2 {
        ProviderEndpointV2 {
            base_url: base_url.into(),
            wire: "chat".into(),
            enabled: true,
        }
    }

    fn chat_ep2() -> ChatEndpointV2 {
        ChatEndpointV2 {
            base_url: "https://api.deepseek.com".into(),
            reasoning_model: Some("deepseek-reasoner".into()),
            thinking: "auto".into(),
            max_context_messages: Some(20),
            enabled: true,
        }
    }

    fn model(id: &str, protocols: &[&str]) -> ProviderModel {
        ProviderModel {
            id: id.into(),
            vision: None,
            enabled: true,
            responses_via_chat: false,
            source: "manual".into(),
            protocols: protocols.iter().map(|p| p.to_string()).collect(),
            slug: None,
            context_window: None,
            max_output_tokens: None,
            display_name: None,
            capabilities: Vec::new(),
            thinking: None,
            effective_thinking: None,
            thinking_efforts: Vec::new(),
            thinking_default: None,
            effective_thinking_efforts: Vec::new(),
        }
    }

    /// 双端点(anthropic + openai)provider,带一个两协议归属的模型。
    fn provider(id: &str, name: &str) -> ModelProvider {
        ModelProvider {
            id: id.into(),
            name: name.into(),
            preset_id: None,
            chat: None,
            anthropic: Some(ep2("https://api.kimi.com/coding")),
            openai: Some(ep2("https://api.kimi.com/coding/v1")),
            auth_kind: None,
            legacy_entry_id: None,
            models: vec![model("kimi-for-coding", &["anthropic", "openai"])],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: BTreeMap::new(),
        }
    }

    /// openai-only provider(kimi_entry 的 v2 平移)。
    fn kimi_provider(id: &str, base_url: &str, model_id: &str) -> ModelProvider {
        ModelProvider {
            id: id.into(),
            name: "Kimi Coding".into(),
            preset_id: None,
            chat: None,
            anthropic: None,
            openai: Some(ep2(base_url)),
            auth_kind: None,
            legacy_entry_id: None,
            models: vec![model(model_id, &["openai"])],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: BTreeMap::new(),
        }
    }

    /// 思考能力统一判定(2026-10-22):显式声明(thinking / always_thinking)
    /// 优先;未声明时按目录 reasoning 蒸馏兜底(preset / 端点反查,
    /// provider 级);都不命中 → false。
    #[test]
    fn credential_snapshot_check_and_read_share_store_lock() {
        let f = fixture();
        let old = kimi_provider("p_1234abcd", "https://a.example/v1", "kimi-for-coding");
        let store = |p: &ModelProvider| {
            serde_json::Map::from_iter([
                ("version".into(), serde_json::json!(2)),
                ("providers".into(), serde_json::json!([p])),
            ])
        };
        write_store(&f.store, &store(&old)).unwrap();
        let calls = std::cell::Cell::new(0);
        let key = read_credential_for_current_provider(&f.store, &old, || {
            assert!(
                STORE_LOCK.try_lock().is_none(),
                "validation and key read must share the mutation lock"
            );
            calls.set(calls.get() + 1);
            Ok("key-a")
        })
        .unwrap();
        assert_eq!(key, "key-a");
        let mut new = old.clone();
        new.openai.as_mut().unwrap().base_url = "https://b.example/v1".into();
        write_store(&f.store, &store(&new)).unwrap();
        let rejected = read_credential_for_current_provider(&f.store, &old, || {
            calls.set(calls.get() + 1);
            Ok("key-b")
        });
        assert!(rejected
            .unwrap_err()
            .starts_with("model_provider_configuration_changed:"));
        assert_eq!(
            calls.get(),
            1,
            "stale destination must not read the replacement key"
        );
        assert_eq!(
            read_credential_for_current_provider(&f.store, &new, || Ok("key-b")).unwrap(),
            "key-b"
        );
    }

    #[test]
    fn model_supports_thinking_explicit_and_catalog_fallback() {
        // 显式声明优先(unknown provider 也算)。
        let mut p = kimi_provider("p_t1", "https://selfhost.example.com/v1", "custom-m");
        assert!(
            !model_supports_thinking(&p, &p.models[0]),
            "无任何来源 → false"
        );
        p.models[0].capabilities = vec!["thinking".to_string()];
        assert!(
            model_supports_thinking(&p, &p.models[0]),
            "显式 thinking → true"
        );
        p.models[0].capabilities = vec!["always_thinking".to_string()];
        assert!(
            model_supports_thinking(&p, &p.models[0]),
            "显式 always_thinking → true"
        );
        // 目录兜底:fixture 端点命中 kimi-code-plan-cn(api.kimi.com/coding/v1),
        // kimi-for-coding 在蒸馏快照里 reasoning=true。
        let p2 = provider("p_t2", "Kimi");
        assert!(
            model_supports_thinking(&p2, &p2.models[0]),
            "目录 reasoning=true 兜底 → true"
        );
        // 同端点但目录没有的模型 id → false。
        let p3 = kimi_provider("p_t3", "https://api.kimi.com/coding/v1", "no-such-model");
        assert!(!model_supports_thinking(&p3, &p3.models[0]));
    }

    /// 2026-10-22 review:思考能力三态 —— 显式声明**可表达否定**。
    ///
    /// 优先级:显式 `thinking` 字段 → capabilities 词表 → 目录蒸馏兜底。
    /// 显式 `Some(false)` 压过目录蒸馏(用户说「不支持」时,兜底不得
    /// 再把它推回 true);显式 `Some(true)` 压过目录的「不支持」。
    #[test]
    fn model_supports_thinking_explicit_field_overrides_catalog() {
        // 目录兜底为 true 的 provider(kimi-for-coding reasoning=true)。
        let mut p = provider("p_t4", "Kimi");
        assert!(
            model_supports_thinking(&p, &p.models[0]),
            "前置:目录蒸馏兜底为 true"
        );
        // 显式 false → 压过目录蒸馏。
        p.models[0].thinking = Some(false);
        assert!(
            !model_supports_thinking(&p, &p.models[0]),
            "显式 thinking=false 必须压过目录蒸馏的 true"
        );
        // 显式 false 也压过 capabilities 词表(用户显式关掉的,兜底不得翻)。
        p.models[0].capabilities = vec!["thinking".to_string()];
        assert!(
            !model_supports_thinking(&p, &p.models[0]),
            "显式 thinking=false 必须压过 capabilities 声明"
        );
        // 显式 true 压过目录的「不支持」(unknown provider + 目录查不到)。
        let mut p2 = kimi_provider("p_t5", "https://selfhost.example.com/v1", "custom-m");
        assert!(!model_supports_thinking(&p2, &p2.models[0]));
        p2.models[0].thinking = Some(true);
        assert!(
            model_supports_thinking(&p2, &p2.models[0]),
            "显式 thinking=true 必须生效"
        );
        // thinking=None → 行为与今天一致(capabilities → 目录兜底)。
        p2.models[0].thinking = None;
        p2.models[0].capabilities = vec!["always_thinking".to_string()];
        assert!(model_supports_thinking(&p2, &p2.models[0]));
        p2.models[0].capabilities = Vec::new();
        assert!(!model_supports_thinking(&p2, &p2.models[0]));
    }

    /// 读路径收口:填 `effective_thinking`(有效值),且**写盘不落**。
    #[test]
    fn effective_thinking_filled_on_read_but_never_written() {
        let mut providers = vec![provider("p_aaaa0006", "Kimi")];
        fill_effective_thinking(&mut providers);
        assert_eq!(
            providers[0].models[0].effective_thinking,
            Some(true),
            "读路径必须填出有效值(目录蒸馏 true)"
        );
        // 写盘漏斗(normalize_provider)强制清空 —— 算出来的副本永不落盘。
        let normalized = normalize_provider(providers[0].clone()).expect("normalize");
        assert_eq!(normalized.models[0].effective_thinking, None);
    }

    /// 2026-10-22 review S1-2:目录反查是 provider 级的重活 —— 读路径
    /// (填 effective_thinking)**每个 provider 只反查一次**,不得逐模型
    /// 重复(那会把「单次约 200-400 次 URL 解析」放大一个数量级)。
    #[test]
    fn fill_effective_thinking_looks_up_catalog_once_per_provider() {
        let mut providers = vec![
            {
                let mut p = kimi_provider("p_lookup1", "https://selfhost.example.com/v1", "m1");
                p.models = vec![
                    model("m1", &["openai"]),
                    model("m2", &["openai"]),
                    model("m3", &["openai"]),
                ];
                p
            },
            {
                let mut p = kimi_provider("p_lookup2", "https://selfhost2.example.com/v1", "m4");
                p.models = vec![model("m4", &["openai"]), model("m5", &["openai"])];
                p
            },
        ];
        crate::model_discovery::reset_catalog_provider_lookup_count();
        fill_effective_thinking(&mut providers);
        assert_eq!(
            crate::model_discovery::catalog_provider_lookup_count(),
            2,
            "每个 provider 只反查一次目录条目(逐模型反查 = 热路径放大)"
        );
        // 语义不变:有效值仍逐模型算出(这里目录查不到 → false)。
        for p in &providers {
            for m in &p.models {
                assert_eq!(m.effective_thinking, Some(false));
            }
        }
    }

    /// 显式关闭思考时,词表里的思考词条必须摘掉(词表是投影产物,不得
    /// 推翻用户的显式关闭);其余词条原样保留。
    #[test]
    fn capabilities_without_thinking_drops_thinking_words_when_disabled() {
        let mut m = model("m1", &[]);
        m.capabilities = vec![
            "thinking".to_string(),
            "always_thinking".to_string(),
            "tool_use".to_string(),
        ];
        // 未显式关闭 → 原样。
        assert_eq!(capabilities_without_thinking(&m), m.capabilities);
        // 显式关闭 → 摘掉思考词条,其余保留。
        m.thinking = Some(false);
        assert_eq!(
            capabilities_without_thinking(&m),
            vec!["tool_use".to_string()],
            "显式关闭不得被词表推翻"
        );
        // 显式开启 → 原样(词表里的 thinking 合法)。
        m.thinking = Some(true);
        assert_eq!(capabilities_without_thinking(&m), m.capabilities);
    }

    /// 写库后重新读盘:文件里**没有** `effective_thinking` 键(算出来的
    /// 副本永不落盘);显式声明 `thinking` 则原样落盘。
    #[test]
    fn effective_thinking_never_lands_in_store_file() {
        let mut f = fixture();
        let mut p = provider("p_aaaa0007", "Kimi");
        p.models[0].thinking = Some(false);
        // 模拟「读路径填过值」的形态:把它一起交给写盘漏斗。
        p.models[0].effective_thinking = Some(true);
        upsert(&mut f, p, None).expect("upsert");

        let text = std::fs::read_to_string(&f.store).expect("读库文件");
        let v: serde_json::Value = serde_json::from_str(&text).expect("库文件是合法 JSON");
        let models = v
            .get("providers")
            .and_then(|p| p.get(0))
            .and_then(|p| p.get("models"))
            .and_then(|m| m.get(0))
            .expect("provider[0].models[0] 必须在");
        assert!(
            models.get("effective_thinking").is_none(),
            "effective_thinking 绝不落盘: {text}"
        );
        assert_eq!(
            models.get("thinking").and_then(|v| v.as_bool()),
            Some(false),
            "显式声明必须原样落盘: {text}"
        );
    }

    /// 2026-10-24:思考档位归一 —— 闭集合 + 按强度定序去重;
    /// `thinking_default` 必须在集合内;词表外的档位拒绝。
    #[test]
    fn thinking_efforts_normalized_ordered_and_validated() {
        let mut p = provider("p_eff00001", "Kimi");
        p.models[0].thinking_efforts = vec![
            " High ".into(),
            "low".into(),
            "high".into(),
            "medium".into(),
            "ultra".into(),
        ];
        p.models[0].thinking_default = Some(" HIGH ".into());
        let n = normalize_provider(p).expect("normalize");
        assert_eq!(
            n.models[0].thinking_efforts,
            vec!["low", "medium", "high", "ultra"],
            "trim + 小写 + 去重 + 按强度定序"
        );
        assert_eq!(n.models[0].thinking_default.as_deref(), Some("high"));

        // 词表外的档位拒绝(不落库)。
        let mut bad = provider("p_eff00002", "Kimi");
        bad.models[0].thinking_efforts = vec!["turbo".into()];
        let err = normalize_provider(bad).expect_err("词表外必须拒绝");
        assert!(
            err.starts_with("model_provider_model_thinking_effort_invalid:"),
            "{err}"
        );

        // 默认档不在集合内 → 拒(只声明了 low,默认 high)。
        let mut bad2 = provider("p_eff00003", "Kimi");
        bad2.models[0].thinking_efforts = vec!["low".into()];
        bad2.models[0].thinking_default = Some("high".into());
        let err = normalize_provider(bad2).expect_err("默认档必须在集合内");
        assert!(
            err.starts_with("model_provider_model_thinking_default_invalid:"),
            "{err}"
        );
    }

    /// 显式关闭思考时档位整体清空 —— 库里不留「thinking=false 但带档位」
    /// 的自相矛盾行。
    #[test]
    fn thinking_disabled_clears_efforts_and_default() {
        let mut p = provider("p_eff00004", "Kimi");
        p.models[0].thinking = Some(false);
        p.models[0].thinking_efforts = vec!["low".into(), "high".into()];
        p.models[0].thinking_default = Some("high".into());
        let n = normalize_provider(p).expect("normalize");
        assert!(n.models[0].thinking_efforts.is_empty());
        assert_eq!(n.models[0].thinking_default, None);
    }

    /// 有效档位:显式声明优先;否则目录蒸馏(models.dev
    /// `reasoning_options`);思考能力无效时为空(未知 ≠ 不支持)。
    #[test]
    fn effective_thinking_efforts_prefers_explicit_then_catalog() {
        // 目录兜底:kimi-for-coding 在快照里 efforts = low/high/max。
        let mut providers = vec![provider("p_eff00005", "Kimi")];
        fill_effective_thinking(&mut providers);
        assert_eq!(
            providers[0].models[0].effective_thinking_efforts,
            vec!["low", "high", "max"],
            "未声明时取目录蒸馏"
        );

        // 显式声明压过目录(用户按渠道实况填的)。
        providers[0].models[0].thinking_efforts = vec!["minimal".into(), "medium".into()];
        fill_effective_thinking(&mut providers);
        assert_eq!(
            providers[0].models[0].effective_thinking_efforts,
            vec!["minimal", "medium"],
            "显式声明优先于目录"
        );

        // 思考能力无效 → 档位为空(不支持思考的模型没有档位)。
        providers[0].models[0].thinking = Some(false);
        fill_effective_thinking(&mut providers);
        assert!(providers[0].models[0].effective_thinking_efforts.is_empty());

        // 目录里没有的 provider 且未声明 → 空(未知,不是「无档位」)。
        let mut unknown = vec![kimi_provider(
            "p_eff00006",
            "https://selfhost.example.com/v1",
            "custom-m",
        )];
        fill_effective_thinking(&mut unknown);
        assert_eq!(unknown[0].models[0].effective_thinking, Some(false));
        assert!(unknown[0].models[0].effective_thinking_efforts.is_empty());
    }

    /// 2026-10-22 review S1-3:写盘漏斗单点收口 —— 显式关闭思考
    /// (`thinking = false`)时,`capabilities` 里的思考词条必须一并摘掉。
    /// 库里不留「thinking=false 但 capabilities 声明 thinking」这种自相
    /// 矛盾的行(在线发现预填 / 目录蒸馏预填都会写 `capabilities:
    /// ["thinking"]`,用户随后取消勾选即产生该形态)。
    #[test]
    fn write_funnel_strips_thinking_capabilities_when_disabled() {
        let mut f = fixture();
        let mut p = provider("p_ca000001", "Kimi");
        p.models[0].thinking = Some(false);
        p.models[0].capabilities = vec!["thinking".to_string(), "tool_use".to_string()];
        upsert(&mut f, p, None).expect("upsert");

        let text = std::fs::read_to_string(&f.store).expect("读库文件");
        let v: serde_json::Value = serde_json::from_str(&text).expect("库文件是合法 JSON");
        let models = v
            .get("providers")
            .and_then(|p| p.get(0))
            .and_then(|p| p.get("models"))
            .and_then(|m| m.get(0))
            .expect("provider[0].models[0] 必须在");
        let caps: Vec<&str> = models
            .get("capabilities")
            .and_then(|c| c.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        assert!(
            !caps
                .iter()
                .any(|c| *c == "thinking" || *c == "always_thinking"),
            "显式关闭思考后 capabilities 不得留思考词条: {text}"
        );
        assert!(caps.contains(&"tool_use"), "其余词条原样保留: {text}");
        assert_eq!(
            models.get("thinking").and_then(|v| v.as_bool()),
            Some(false),
            "显式声明必须原样落盘: {text}"
        );
    }

    /// 2026-10-22 裁决(替代 review S1-4 的三态合并):upsert 的模型行
    /// `thinking` **整行替换** —— wire 上**键不在**(= 入参 `None`)就是
    /// 「该模型行没有显式声明」,既有行的显式声明必须被**清除**。
    ///
    /// 前端契约(2026-10-22 review S2-7):「清除声明」按钮靠**摘掉行上
    /// 的 `thinking` 键**表达「回到未声明(按目录自动判断)」;前端每次
    /// upsert 都从库读回的完整行构造载荷(有值就带、用户清掉了就不带),
    /// 前端持有完整真相 —— Rust 侧若再把「键不在」读作「未回传」并保留
    /// 既有声明,那个按钮就成了无反应的空操作。
    #[test]
    fn upsert_replaces_explicit_thinking_when_key_absent() {
        let mut f = fixture();
        let mut p = provider("p_abab0001", "Kimi");
        p.models[0].thinking = Some(false);
        upsert(&mut f, p, None).expect("首次 upsert");

        // 二次 upsert:载荷里**没有** thinking 键(= 用户点了「清除声明」)。
        let mut p2 = provider("p_abab0001", "Kimi");
        p2.models[0].thinking = None;
        upsert(&mut f, p2, None).expect("二次 upsert");

        let providers = list(&mut f).expect("读库");
        assert_eq!(
            providers[0].models[0].thinking, None,
            "键不在 = 无显式声明:既有行的显式声明必须被清除(全量替换语义)"
        );

        // 显式回传的值仍然生效(用户能改回来)。
        let mut p3 = provider("p_abab0001", "Kimi");
        p3.models[0].thinking = Some(true);
        upsert(&mut f, p3, None).expect("三次 upsert");
        let providers = list(&mut f).expect("读库");
        assert_eq!(
            providers[0].models[0].thinking,
            Some(true),
            "显式回传的 thinking 必须生效"
        );
    }

    /// 显式声明(`Some(false)`)落库为 false —— 整行替换语义下,入参带值
    /// 就以入参为准,不被既有行覆盖。
    #[test]
    fn upsert_stores_explicit_thinking_value() {
        let mut f = fixture();
        let mut p = provider("p_abab0002", "Kimi");
        p.models[0].thinking = Some(false);
        upsert(&mut f, p, None).expect("upsert");

        let providers = list(&mut f).expect("读库");
        assert_eq!(
            providers[0].models[0].thinking,
            Some(false),
            "显式 thinking=false 必须落库"
        );

        // 盘上文件里也看得见(false 是显式值,不是「键不在」)。
        let text = std::fs::read_to_string(&f.store).expect("读库文件");
        let v: serde_json::Value = serde_json::from_str(&text).expect("库文件是合法 JSON");
        let thinking = v
            .get("providers")
            .and_then(|p| p.get(0))
            .and_then(|p| p.get("models"))
            .and_then(|m| m.get(0))
            .and_then(|m| m.get("thinking"))
            .and_then(|t| t.as_bool());
        assert_eq!(thinking, Some(false), "显式声明必须原样落盘: {text}");
    }

    /// 纯 slug backfill 测试用:最小 provider(无端点 / 无 legacy_entry_id),
    /// models 一律 slug=None,由 `ensure_model_slugs` 填充。
    fn provider_with_models(id: &str, name: &str, model_ids: &[&str]) -> ModelProvider {
        ModelProvider {
            id: id.into(),
            name: name.into(),
            preset_id: None,
            chat: None,
            anthropic: None,
            openai: None,
            auth_kind: None,
            legacy_entry_id: None,
            models: model_ids.iter().map(|m| model(m, &[])).collect(),
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: BTreeMap::new(),
        }
    }

    // ── 单步 CRUD 测试助手(直调 `_locked` 内部函数:这些用例考的是单步
    // CRUD 语义,不需要编排;编排走 `mutate` / `mutate_gw`)─────────────────

    #[test]
    fn edited_models_are_not_resurrected_by_a_stale_second_editor() {
        let mut f = fixture();
        let original = provider_with_models("p_abab0002", "Provider", &["keep", "old"]);
        upsert(&mut f, original.clone(), Some("synthetic-key")).unwrap();
        let first = read_editor_snapshot(&f.store, &original.id).unwrap();
        let stale_revision = first.revision.clone();
        let mut deleted = original.clone();
        deleted.models.retain(|m| m.id == "keep");
        upsert(&mut f, deleted, None).unwrap();
        let bytes = std::fs::read(&f.store).unwrap();
        let bak = f.store.with_extension("json.bak");
        let backup = std::fs::read(&bak).ok();
        let set_calls = f.keys.set_calls;
        let get_calls = f.keys.get_calls.get();
        let mut stale = original;
        stale.name = "Rename only".into();
        let op = LibraryOp::Upsert {
            provider: Box::new(stale),
            api_key: Some("different-synthetic-key".into()),
            clear_api_key: false,
            edit: ModelProviderEdit::Update {
                expected_revision: stale_revision,
                restore_model_ids: vec![],
            },
        };
        assert_eq!(
            mutate!(&mut f, op).1,
            Err("model_provider_edit_conflict".into())
        );
        assert_eq!(std::fs::read(&f.store).unwrap(), bytes);
        assert_eq!(std::fs::read(&bak).ok(), backup);
        assert_eq!(
            (f.keys.set_calls, f.keys.get_calls.get()),
            (set_calls, get_calls)
        );
    }

    #[test]
    fn removed_model_is_case_exact_and_requires_explicit_restore_after_a_fresh_read() {
        let mut f = fixture();
        let p = provider_with_models(
            "p_1234abcd",
            "Account",
            &["alpha/Beta", "alpha/beta", "keep"],
        );
        let q = provider_with_models("p_2345abcd", "Account", &["alpha/Beta"]);
        upsert(&mut f, p.clone(), None).unwrap();
        upsert(&mut f, q.clone(), None).unwrap();
        let initial = read_editor_snapshot(&f.store, &p.id).unwrap().revision;
        let other = read_editor_snapshot(&f.store, &q.id).unwrap().revision;
        let mut edited = p.clone();
        edited.models.remove(0);
        edited.models[0].enabled = false;
        upsert(&mut f, edited, None).unwrap();
        let path = f._dir.path().join("reloaded.json");
        std::fs::copy(&f.store, &path).unwrap();
        let removed = read_editor_snapshot(&path, &p.id).unwrap();
        assert_eq!(removed.excluded_model_ids, ["alpha/Beta"]);
        assert!(!removed.provider.models[0].enabled);
        assert_eq!(
            upsert(&mut f, p.clone(), None).unwrap_err(),
            "model_provider_restore_required"
        );
        for (restore, expected_error) in [
            ("alpha/beta", Some("model_provider_restore_invalid")),
            ("alpha/Beta", None),
        ] {
            let edit = ModelProviderEdit::Update {
                expected_revision: removed.revision.clone(),
                restore_model_ids: vec![restore.into()],
            };
            let result = mutate!(
                &mut f,
                LibraryOp::Upsert {
                    provider: Box::new(p.clone()),
                    api_key: None,
                    clear_api_key: false,
                    edit
                }
            )
            .1;
            assert_eq!(result.err().as_deref(), expected_error);
        }
        let restored = read_editor_snapshot(&f.store, &p.id).unwrap();
        assert!(restored.excluded_model_ids.is_empty());
        assert_ne!(restored.revision, initial);
        assert_ne!(restored.revision, removed.revision);
        assert_eq!(restored.provider.models.len(), 3);
        delete(&mut f, &p.id).unwrap();
        let deleted = mutate!(
            &mut f,
            LibraryOp::Upsert {
                provider: Box::new(p.clone()),
                api_key: None,
                clear_api_key: false,
                edit: ModelProviderEdit::Update {
                    expected_revision: restored.revision,
                    restore_model_ids: vec![]
                }
            }
        )
        .1;
        assert_eq!(deleted, Err(edits::CONFLICT.into()));
        assert_eq!(
            read_editor_snapshot(&f.store, &q.id).unwrap().revision,
            other
        );
        assert_eq!(
            load_library(&f.store).unwrap()["model_edits_v1"].get(&p.id),
            None
        );
    }

    #[test]
    fn invalid_or_full_edit_metadata_rejects_before_keychain_or_disk_changes() {
        for (record, code) in [
            (
                serde_json::json!({"revision": "not-a-uuid", "excluded_model_ids": []}),
                "model_provider_edit_metadata_invalid",
            ),
            (
                serde_json::json!({"revision": uuid::Uuid::new_v4().to_string(), "excluded_model_ids": (0..4097).map(|n| format!("m{n}")).collect::<Vec<_>>() }),
                "model_provider_exclusions_limit",
            ),
        ] {
            let mut f = fixture();
            let p = provider_with_models("p_1234abcd", "Account", &["keep"]);
            upsert(&mut f, p.clone(), None).unwrap();
            let mut store = load_library(&f.store).unwrap();
            store.get_mut("model_edits_v1").unwrap()[p.id.as_str()] = record;
            write_store(&f.store, &store).unwrap();
            let before = std::fs::read(&f.store).unwrap();
            let backup = std::fs::read(f.store.with_extension("json.bak")).ok();
            let calls = (f.keys.get_calls.get(), f.keys.set_calls);
            let op = LibraryOp::Upsert {
                provider: Box::new(p),
                api_key: Some("synthetic-new-key".into()),
                clear_api_key: false,
                edit: ModelProviderEdit::Update {
                    expected_revision: "legacy-v2".into(),
                    restore_model_ids: vec![],
                },
            };
            assert_eq!(mutate!(&mut f, op).1, Err(code.into()));
            assert_eq!(std::fs::read(&f.store).unwrap(), before);
            assert_eq!(
                std::fs::read(f.store.with_extension("json.bak")).ok(),
                backup
            );
            assert_eq!((f.keys.get_calls.get(), f.keys.set_calls), calls);
        }
    }

    fn list(f: &mut Fixture) -> Result<Vec<ModelProvider>, String> {
        let _guard = STORE_LOCK.lock();
        list_providers_locked(&f.store)
    }

    fn fixture_edit(f: &Fixture, id: &str) -> ModelProviderEdit {
        read_editor_snapshot(&f.store, id).map_or(ModelProviderEdit::Create, |snapshot| {
            ModelProviderEdit::Update {
                expected_revision: snapshot.revision,
                restore_model_ids: vec![],
            }
        })
    }
    fn fixture_revision(f: &Fixture, id: &str) -> String {
        read_editor_snapshot(&f.store, id)
            .map(|s| s.revision)
            .unwrap_or_else(|_| "legacy-v2".into())
    }

    fn upsert(
        f: &mut Fixture,
        p: ModelProvider,
        key: Option<&str>,
    ) -> Result<Vec<ModelProvider>, String> {
        let edit = fixture_edit(f, &p.id);
        let _guard = STORE_LOCK.lock();
        let provider = normalize_provider(p)?;
        upsert_provider_locked(
            &f.store,
            provider,
            key.map(str::to_string),
            false,
            &edit,
            &mut f.keys,
            &mut Vec::new(),
        )
    }

    /// 带 `clear_api_key` 的 upsert(库 provider 没有 key 且用户显式清 key)。
    fn upsert_clearing(
        f: &mut Fixture,
        p: ModelProvider,
        key: Option<&str>,
    ) -> Result<Vec<ModelProvider>, String> {
        let edit = fixture_edit(f, &p.id);
        let _guard = STORE_LOCK.lock();
        let provider = normalize_provider(p)?;
        upsert_provider_locked(
            &f.store,
            provider,
            key.map(str::to_string),
            true,
            &edit,
            &mut f.keys,
            &mut Vec::new(),
        )
    }

    fn delete(f: &mut Fixture, id: &str) -> Result<Vec<ModelProvider>, String> {
        let revision = fixture_revision(f, id);
        let _guard = STORE_LOCK.lock();
        delete_provider_locked(&f.store, id, &revision, &mut f.keys, &mut Vec::new())
    }

    /// legacy agent-providers 导入(`migrate_note`)的单步驱动 + v1 读回。
    /// 注意不过漏斗:读回的是 v1 条目形态(同一临界区里的 v1→v2 转换是
    /// 漏斗职责,由 `migrate_v2_*` 矩阵覆盖)。
    fn legacy_import(f: &mut Fixture) -> (Vec<ModelEntry>, Option<MigrationNote>) {
        let _guard = STORE_LOCK.lock();
        let note = migrate_note(&f.store, &f.legacy, &mut f.keys);
        let entries = load_library(&f.store)
            .and_then(|s| entries_of(&s))
            .unwrap_or_default();
        (entries, note)
    }

    // ── spec §3.3:slug 派生纯函数与条目别名 ─────────────────────────────

    #[test]
    fn derive_slug_matrix() {
        let taken = std::collections::HashSet::new();
        assert_eq!(
            derive_slug("DeepSeek", "m_aaaa0001", &taken).as_deref(),
            Some("deepseek")
        );
        assert_eq!(
            derive_slug("Kimi-coding-plan", "m_aaaa0002", &taken).as_deref(),
            Some("kimi-coding-plan")
        );
        assert_eq!(
            derive_slug("GLM 4.6 (Air)", "m_aaaa0003", &taken).as_deref(),
            Some("glm-4-6-air")
        );
        // CJK 派生为空 → None(回退旧形态)
        assert_eq!(derive_slug("深度求索", "m_aaaa0004", &taken), None);
        // claude/anthropic 子串闸:CJK 剥完剩 "claude" 非空且含闸词 → 追加后缀
        assert_eq!(
            derive_slug("Claude 镜像", "m_aaaa0005", &taken).as_deref(),
            Some("claude-m_aaaa0005")
        );
        assert_eq!(
            derive_slug("claude-mirror", "m_aaaa0005", &taken).as_deref(),
            Some("claude-mirror-m_aaaa0005")
        );
        assert_eq!(
            derive_slug("Anthropic 代理", "m_aaaa0006", &taken).as_deref(),
            Some("anthropic-m_aaaa0006")
        );
        // 冲突追加后缀
        let taken2 = std::collections::HashSet::from(["deepseek".to_string()]);
        assert_eq!(
            derive_slug("deepseek", "m_aaaa0007", &taken2).as_deref(),
            Some("deepseek-m_aaaa0007")
        );
    }

    #[test]
    fn derive_slug_guarded_final_candidate_collision_increments_numeric_suffix() {
        let mut taken = std::collections::HashSet::new();
        let first = derive_slug("Claude/foo", "p_12345678", &taken);
        assert_eq!(first.as_deref(), Some("claude-foo-p_12345678"));
        taken.insert(first.unwrap());

        let second = derive_slug("claude-foo", "p_12345678", &taken);
        assert_eq!(second.as_deref(), Some("claude-foo-p_12345678-2"));
        taken.insert(second.unwrap());
        assert_eq!(
            derive_slug("CLAUDE FOO", "p_12345678", &taken).as_deref(),
            Some("claude-foo-p_12345678-3")
        );
    }

    #[test]
    fn derive_slug_plain_final_candidate_collision_increments_numeric_suffix() {
        let mut taken = std::collections::HashSet::from([
            "deepseek".to_string(),
            "deepseek-m_aaaa0007".to_string(),
        ]);
        let second = derive_slug("deepseek", "m_aaaa0007", &taken);
        assert_eq!(second.as_deref(), Some("deepseek-m_aaaa0007-2"));
        taken.insert(second.unwrap());
        assert_eq!(
            derive_slug("deepseek", "m_aaaa0007", &taken).as_deref(),
            Some("deepseek-m_aaaa0007-3")
        );
    }

    #[test]
    fn provider_model_alias_chain() {
        // v1 `entry_alias` 已随 Task 9 退役;等价断言平移到 v2
        // `provider_model_alias`(slug → legacy m_id → p_id 链)。
        let mut p = crate::model_library::ModelProvider {
            id: "p_aaaa0001".into(),
            name: "DeepSeek".into(),
            preset_id: None,
            chat: None,
            anthropic: None,
            openai: None,
            auth_kind: None,
            legacy_entry_id: Some("m_aaaa0001".into()),
            models: vec![],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: BTreeMap::new(),
        };
        let mut m = crate::model_library::ProviderModel {
            id: "deepseek-v4-flash".into(),
            vision: None,
            enabled: true,
            responses_via_chat: false,
            source: "manual".into(),
            protocols: vec![],
            slug: None,
            context_window: None,
            max_output_tokens: None,
            display_name: None,
            capabilities: Vec::new(),
            thinking: None,
            effective_thinking: None,
            thinking_efforts: Vec::new(),
            thinking_default: None,
            effective_thinking_efforts: Vec::new(),
        };
        assert_eq!(provider_model_alias(&p, &m), "kaya/m_aaaa0001");
        m.slug = Some("deepseek".into());
        assert_eq!(provider_model_alias(&p, &m), "kaya/deepseek");
        p.legacy_entry_id = None;
        m.slug = None;
        assert_eq!(provider_model_alias(&p, &m), "kaya/p_aaaa0001");
    }

    // ── spec §3.3:slug 定格(upsert 时派生,Task 6 起在 upsert_provider_locked)──

    /// upsert 一个双模型 provider(model id 决定 slug 派生;`url_tag` 让每个
    /// provider 的端点互不相同,避开 base_url 集查重闸),返回落定后的列表。
    fn upsert_named(
        f: &mut Fixture,
        name: &str,
        model_ids: &[&str],
        url_tag: &str,
    ) -> Vec<ModelProvider> {
        let mut p = provider("", name);
        p.anthropic = Some(ep2(&format!("https://{url_tag}.example.com")));
        p.openai = Some(ep2(&format!("https://{url_tag}.example.com/v1")));
        p.models = model_ids
            .iter()
            .map(|id| model(id, &["anthropic", "openai"]))
            .collect();
        let (_notes, result) = mutate!(f, upsert_op(&f, p, None));
        result.unwrap()
    }

    #[test]
    fn upsert_slug_final_candidate_collision_uses_numeric_suffix() {
        let mut f = fixture();
        let providers = upsert_named(
            &mut f,
            "Claude collision",
            &["Claude/foo", "claude-foo"],
            "slug-collision",
        );
        let provider_id = &providers[0].id;
        let first = &providers[0].models[0].slug;
        let second = &providers[0].models[1].slug;
        assert_eq!(
            first.as_deref(),
            Some(format!("claude-foo-{provider_id}").as_str())
        );
        assert_eq!(
            second.as_deref(),
            Some(format!("claude-foo-{provider_id}-2").as_str())
        );
        assert_ne!(first, second);
    }

    /// 把指定 id 的 provider 改名再 upsert(端点与模型清单读回保持原值 —
    /// 客户端编辑语义:改的是 name,其余字段从库里来),返回落定后的列表。
    fn rename_and_get(f: &mut Fixture, id: &str, name: &str, _url_tag: &str) -> Vec<ModelProvider> {
        let mut p = list(f)
            .unwrap()
            .into_iter()
            .find(|p| p.id == id)
            .expect("改名目标必须在库");
        p.name = name.into();
        let (_notes, result) = mutate!(f, upsert_op(&f, p, None));
        result.unwrap()
    }

    /// slug 定格(v2 模型级,2026-10-16 Task 6):upsert 时为新模型派生
    /// (全库唯一,冲突追加 `-<provider_id>` 后缀);既有模型(同 provider
    /// 同 model id)的 slug 原样保留 —— 改名 / 改端点不重派生;迁移遗留的
    /// None 由写漏斗 backfill(2026-10-19 Task 1)。
    #[test]
    fn upsert_derives_model_slugs_once_and_keeps_them_on_rename() {
        let mut f = fixture();
        // 1) upsert model "deepseek-chat" → 派生裸 slug
        let providers = upsert_named(&mut f, "DeepSeek", &["deepseek-chat"], "a");
        assert_eq!(
            providers[0].models[0].slug.as_deref(),
            Some("deepseek-chat")
        );
        // 2) 第二条同 model id → 库内唯一闸,冲突后缀
        let providers = upsert_named(&mut f, "deepseek copy", &["deepseek-chat"], "b");
        assert_eq!(
            providers[1].models[0].slug,
            Some(format!("deepseek-chat-{}", providers[1].id)),
            "冲突追加 -<provider_id> 后缀"
        );
        // 3) 改第一条 name 再 upsert(model id 不变)→ slug 定格不变
        let first_id = providers[0].id.clone();
        let providers = rename_and_get(&mut f, &first_id, "DS 旗舰", "a");
        assert_eq!(
            providers[0].models[0].slug.as_deref(),
            Some("deepseek-chat"),
            "slug 定格:改名不重派生"
        );
        assert_eq!(providers[0].name, "DS 旗舰");
        // 4) model id 派生为空(纯 CJK 剥完为空)→ slug 保持 None(回退旧形态)
        let providers = upsert_named(&mut f, "深度求索", &["深度聊天"], "c");
        assert_eq!(providers[2].models[0].slug, None, "派生为空回退 None");
        // 5) 迁移遗留的 None slug 由写漏斗 backfill:手写一个带 legacy_entry_id
        //    且模型 slug=null 的 provider(迁移形态),编辑它 → 补派生 model id。
        let providers = upsert_named(&mut f, "Kimi", &["kimi-for-coding"], "d");
        let kimi_id = providers[3].id.clone();
        let mut disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&f.store).unwrap()).unwrap();
        let kimi = &mut disk["providers"][3];
        kimi["legacy_entry_id"] = serde_json::Value::String("m_aaaa0001".into());
        kimi["models"][0].as_object_mut().unwrap().remove("slug");
        std::fs::write(&f.store, serde_json::to_string_pretty(&disk).unwrap()).unwrap();
        let providers = rename_and_get(&mut f, &kimi_id, "Kimi 改名", "d");
        assert_eq!(
            providers[3].models[0].slug.as_deref(),
            Some("kimi-for-coding"),
            "迁移遗留的 None slug 由 upsert backfill 补齐"
        );
        // 6) 向同一 provider 新增模型 → 新模型派生,既有模型不动。
        let mut p = provider(&kimi_id, "Kimi 改名");
        p.anthropic = Some(ep2("https://d.example.com"));
        p.openai = Some(ep2("https://d.example.com/v1"));
        p.models = vec![
            model("kimi-for-coding", &["anthropic", "openai"]),
            model("kimi-k2", &["openai"]),
        ];
        let (_notes, result) = mutate!(&mut f, upsert_op(&f, p, None));
        let providers = result.unwrap();
        let kimi = providers.iter().find(|p| p.id == kimi_id).unwrap();
        assert_eq!(
            kimi.models[0].slug.as_deref(),
            Some("kimi-for-coding"),
            "既有模型 slug 定格保留"
        );
        assert_eq!(
            kimi.models[1].slug.as_deref(),
            Some("kimi-k2"),
            "新增模型立刻派生定格"
        );
    }

    /// 模型 metadata 三字段:缺省反序列化为 None,非 None 值往返不丢。
    #[test]
    fn provider_model_metadata_round_trips_and_defaults_to_none() {
        let m: ProviderModel =
            serde_json::from_str(r#"{"id":"deepseek-v4","enabled":true}"#).unwrap();
        assert_eq!(m.context_window, None);
        assert_eq!(m.max_output_tokens, None);
        assert_eq!(m.display_name, None);
        let with_meta = ProviderModel {
            id: "deepseek-v4".into(),
            vision: None,
            enabled: true,
            responses_via_chat: false,
            source: "manual".into(),
            protocols: vec![],
            slug: None,
            context_window: Some(128_000),
            max_output_tokens: Some(8_192),
            display_name: Some("DeepSeek V4".into()),
            capabilities: Vec::new(),
            thinking: None,
            effective_thinking: None,
            thinking_efforts: Vec::new(),
            thinking_default: None,
            effective_thinking_efforts: Vec::new(),
        };
        let text = serde_json::to_string(&with_meta).unwrap();
        assert!(text.contains("context_window"));
        assert!(text.contains("max_output_tokens"));
        assert!(text.contains("display_name"));
        assert_eq!(
            serde_json::from_str::<ProviderModel>(&text).unwrap(),
            with_meta
        );
        // None 不落盘(与 vision / slug 的缺省跳过同口径)
        let bare = ProviderModel {
            context_window: None,
            max_output_tokens: None,
            display_name: None,
            thinking: None,
            effective_thinking: None,
            thinking_efforts: Vec::new(),
            thinking_default: None,
            effective_thinking_efforts: Vec::new(),
            ..with_meta.clone()
        };
        let bare_text = serde_json::to_string(&bare).unwrap();
        assert!(!bare_text.contains("context_window"));
        assert!(!bare_text.contains("max_output_tokens"));
        assert!(!bare_text.contains("display_name"));
        // 思考能力三态字段同样是 None 不落盘(旧库文件零字节变化)。
        assert!(!bare_text.contains("effective_thinking"));
    }

    /// `ensure_model_slugs`:只为 None 的模型派生(全库唯一 taken),
    /// 已有 slug 绝不重算;纯 CJK model id 派生为空时保持 None。
    #[test]
    fn ensure_model_slugs_backfills_unique_slugs_and_keeps_existing() {
        let mut providers = vec![
            provider_with_models(
                "p_aaaa0001",
                "DeepSeek",
                &["deepseek-v4", "deepseek-v4-flash"],
            ),
            provider_with_models("p_aaaa0002", "DeepSeek 2", &["deepseek-v4"]),
        ];
        let mut taken = std::collections::HashSet::new();
        ensure_model_slugs(&mut providers, &mut taken);
        let slugs: Vec<_> = providers
            .iter()
            .flat_map(|p| p.models.iter())
            .map(|m| m.slug.clone().unwrap())
            .collect();
        assert_eq!(slugs.len(), 3);
        assert_eq!(
            slugs.iter().collect::<std::collections::HashSet<_>>().len(),
            3,
            "跨 provider 全库唯一: {slugs:?}"
        );
        assert!(
            taken.contains("deepseek-v4") && taken.contains("deepseek-v4-flash"),
            "派生结果必须计入 taken: {taken:?}"
        );
        // 已存在的 slug 不被改写(含手工定格的自定义值)
        providers[0].models[0].slug = Some("frozen-slug".into());
        let existing = providers[0].models[0].slug.clone().unwrap();
        let mut again = providers.clone();
        ensure_model_slugs(&mut again, &mut taken);
        assert_eq!(again[0].models[0].slug.as_deref(), Some(existing.as_str()));
        // 纯 CJK id 派生为空 → 保持 None,不写畸形 slug
        // (provider 名不参与 model 级派生,model id 本身才是派生源)
        let mut cjk = vec![provider_with_models("p_aaaa0003", "CJK", &["深度聊天"])];
        ensure_model_slugs(&mut cjk, &mut taken);
        assert_eq!(cjk[0].models[0].slug, None);
    }

    #[test]
    fn missing_store_lists_empty() {
        let mut f = fixture();
        assert_eq!(list(&mut f).unwrap(), vec![]);
    }

    #[test]
    fn unreadable_library_errors_instead_of_empty() {
        // 目录占用库路径:read_to_string 报非 NotFound 的 I/O 错误,必须
        // 返回 Err,而不是被当成空库导致后续写入覆盖真实数据。
        let mut f = fixture();
        std::fs::create_dir(&f.store).unwrap();
        assert!(list(&mut f).is_err());
    }

    // ── 2026-10-12 设置页重设计 Task 4:model_library_overview(2026-10-16
    //    Task 6:bindings 值换 {provider_id, model_id, via_gateway},
    //    key_present 键换 provider id)───────────────────────────────────

    #[test]
    fn overview_returns_bindings_and_key_presence_only() {
        // 两个 provider(p1 有 key、p2 无 key),一条绑定 claude-code -> p1。
        let mut f = fixture();
        upsert(
            &mut f,
            provider("p_00000001", "Kimi Coding"),
            Some("sk-test-key-1"),
        )
        .unwrap();
        // p2 端点必须与 p1 不同(provider 级查重闸拒全同 base_url 集)。
        let mut p2 = provider("p_00000002", "DeepSeek");
        p2.anthropic = Some(ep2("https://api.deepseek.com/anthropic"));
        p2.openai = Some(ep2("https://api.deepseek.com/v1"));
        upsert(&mut f, p2, None).unwrap();
        // 直接写绑定(不走编排,避免真的读写 agent 配置文件)。
        let mut store = load_library(&f.store).unwrap();
        assert!(set_binding_v2(
            &mut store,
            "claude-code",
            "p_00000001",
            "kimi-for-coding",
            false
        ));
        persist_store(&f.store, &store).unwrap();

        let ov = overview_locked(&f.store, &mut f.keys).unwrap();
        let binding = ov.bindings.get("claude-code").expect("绑定必须在");
        assert_eq!(binding.provider_id, "p_00000001");
        assert_eq!(binding.model_id.as_deref(), Some("kimi-for-coding"));
        assert_eq!(binding.via_gateway, Some(false));
        // 2026-10-19(全量目录 Task 15):两个 UX 开关随 overview wire 回传
        // (缺省 false;serde default,老库文件零字节变化)。
        assert!(!binding.global_takeover);
        assert!(!binding.only_bound_model);
        // only_bound_model 置 true 后必须透出(Agents 卡片的开关初始态数据源)。
        assert!(set_model_scope(&mut store, "claude-code", true));
        persist_store(&f.store, &store).unwrap();
        let ov = overview_locked(&f.store, &mut f.keys).unwrap();
        assert!(
            ov.bindings
                .get("claude-code")
                .expect("绑定必须在")
                .only_bound_model
        );
        assert_eq!(ov.key_present.get("p_00000001"), Some(&true));
        assert_eq!(ov.key_present.get("p_00000002"), Some(&false));
        // 序列化 wire 中绝无 key 本体(只回布尔)。
        let v = serde_json::to_value(&ov).unwrap();
        assert!(!v.to_string().contains("sk-"), "{v}");
    }

    #[test]
    fn overview_keychain_read_failure_counts_as_absent() {
        // keychain 读失败(entry_key_present → None)按 false 计 —— 状态点
        // 退化为「没有 key」,而不是整条 overview 报错。
        let mut f = fixture();
        upsert(
            &mut f,
            provider("p_00000001", "Kimi Coding"),
            Some("sk-test-key-1"),
        )
        .unwrap();
        f.keys.fail_get = true;
        let ov = overview_locked(&f.store, &mut f.keys).unwrap();
        assert_eq!(ov.key_present.get("p_00000001"), Some(&false));
        assert!(ov.bindings.is_empty());
    }

    #[test]
    fn overview_empty_library_is_empty_maps() {
        // 库文件不存在(首启)= 两张空表,不报错(与 list 同口径)。
        let mut f = fixture();
        let ov = overview_locked(&f.store, &mut f.keys).unwrap();
        assert!(ov.bindings.is_empty());
        assert!(ov.key_present.is_empty());
    }

    #[test]
    fn wire_shape_camelcase_input_snakecase_output() {
        // 命令入参 provider 内部字段 camelCase(alias),磁盘/返回 snake_case。
        let json = r#"{"id":"","name":"DeepSeek","chat":{"baseUrl":"https://api.deepseek.com","reasoningModel":"deepseek-reasoner","thinking":"auto","maxContextMessages":20},"anthropic":{"baseUrl":"https://a"},"openai":null,"models":[{"id":"deepseek-chat"}]}"#;
        let p: ModelProvider = serde_json::from_str(json).unwrap();
        assert_eq!(
            p.chat.as_ref().unwrap().base_url,
            "https://api.deepseek.com"
        );
        assert_eq!(
            p.chat.as_ref().unwrap().reasoning_model.as_deref(),
            Some("deepseek-reasoner")
        );
        assert_eq!(p.chat.as_ref().unwrap().max_context_messages, Some(20));
        assert_eq!(p.anthropic.as_ref().unwrap().base_url, "https://a");
        let out = serde_json::to_string(&p).unwrap();
        for key in [
            "\"base_url\"",
            "\"reasoning_model\"",
            "\"max_context_messages\"",
        ] {
            assert!(out.contains(key), "snake_case key {key} missing in {out}");
        }
        for bad in ["baseUrl", "reasoningModel", "maxContextMessages"] {
            assert!(!out.contains(bad), "camelCase leaked into output: {out}");
        }
        // 磁盘 snake_case 形态(主字段名)同样可反序列化 —— 读己所写。
        let back: ModelProvider = serde_json::from_str(&out).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn provider_endpoint_wire_shape_and_defaults() {
        // 旧库文件 / 旧前端不带 wire → 读成 chat。
        let legacy: ProviderEndpoint =
            serde_json::from_str(r#"{"base_url":"https://a","model":"m"}"#).unwrap();
        assert_eq!(legacy.wire, "chat");
        // chat 不回写:旧文件写回后逐字节不变(缺省即 chat,无迁移)。
        let out = serde_json::to_string(&legacy).unwrap();
        assert!(!out.contains("wire"), "chat wire must be skipped: {out}");
        // responses / both 落盘并往返。
        for wire in ["responses", "both"] {
            let json = format!(r#"{{"base_url":"https://a","model":"m","wire":"{wire}"}}"#);
            let ep: ProviderEndpoint = serde_json::from_str(&json).unwrap();
            assert_eq!(ep.wire, wire);
            assert!(
                serde_json::to_string(&ep)
                    .unwrap()
                    .contains(&format!("\"wire\":\"{wire}\"")),
                "{wire} must be persisted"
            );
        }
        // v2 端点同口径(Task 4 deferred:V2 端点 camelCase alias 覆盖)。
        let v2: ProviderEndpointV2 =
            serde_json::from_str(r#"{"baseUrl":"https://a","wire":"both"}"#).unwrap();
        assert_eq!(v2.wire, "both");
        assert_eq!(v2.base_url, "https://a");
        let v2_default: ProviderEndpointV2 =
            serde_json::from_str(r#"{"base_url":"https://a"}"#).unwrap();
        assert_eq!(v2_default.wire, "chat");
        assert!(v2_default.enabled);
        let out = serde_json::to_string(&v2_default).unwrap();
        assert!(!out.contains("wire"), "v2 chat wire 不落盘: {out}");
        assert!(!out.contains("enabled"), "v2 enabled=true 不落盘: {out}");
        // 命令入参 camelCase 形态下 wire 同样生效(baseUrl alias 不干扰)。
        let p: ModelProvider = serde_json::from_str(
            r#"{"id":"","name":"x","openai":{"baseUrl":"https://a","wire":"both"},"models":[{"id":"m"}]}"#,
        )
        .unwrap();
        assert_eq!(p.openai.as_ref().unwrap().wire, "both");
        assert_eq!(p.openai.as_ref().unwrap().base_url, "https://a");
    }

    #[test]
    fn upsert_normalizes_and_validates_wire() {
        let mut f = fixture();
        let mut p = provider("", "Codex DS");
        p.openai = Some(ProviderEndpointV2 {
            base_url: "https://api.deepseek.com/v1".into(),
            wire: "  BOTH  ".into(),
            enabled: true,
        });
        // anthropic 的 wire 不被消费 → 规范化掉,不落盘。
        p.anthropic = Some(ProviderEndpointV2 {
            base_url: "https://api.deepseek.com/anthropic".into(),
            wire: "both".into(),
            enabled: true,
        });
        let list = upsert(&mut f, p, None).unwrap();
        assert_eq!(list[0].openai.as_ref().unwrap().wire, "both"); // trim + lowercase
        assert_eq!(list[0].anthropic.as_ref().unwrap().wire, "chat");
        // 落盘后 anthropic 无 wire 字段、openai 保留声明(chat 跳过序列化)。
        let text = std::fs::read_to_string(&f.store).unwrap();
        let stored: serde_json::Value = serde_json::from_str(&text).unwrap();
        let provider_json = &stored["providers"][0];
        assert!(
            provider_json["anthropic"].get("wire").is_none(),
            "anthropic wire 不得落盘: {text}"
        );
        assert_eq!(provider_json["openai"]["wire"], "both");
        // 非法取值 → Err(与 thinking 同姿态,不静默回落)。
        let mut bad = provider("", "bad");
        bad.openai = Some(ProviderEndpointV2 {
            base_url: "https://a".into(),
            wire: "grpc".into(),
            enabled: true,
        });
        let err = upsert(&mut f, bad, None).unwrap_err();
        assert!(err.contains("wire"), "got: {err}");
    }

    #[test]
    fn upsert_new_generates_p_id_and_trims() {
        let mut f = fixture();
        let mut p = provider("", "  Kimi Coding  ");
        p.openai = Some(ep2(" https://api.kimi.com/coding/v1 "));
        let list = upsert(&mut f, p, None).unwrap();
        assert_eq!(list.len(), 1);
        assert!(
            is_valid_provider_id(&list[0].id),
            "id must match ^p_[0-9a-f]{{8}}$: {:?}",
            list[0].id
        );
        assert_eq!(list[0].name, "Kimi Coding");
        assert_eq!(
            list[0].openai.as_ref().unwrap().base_url,
            "https://api.kimi.com/coding/v1"
        );
        // 第二条 id 不重复;.bak 备份生成。(端点需与第一条不同 ——
        // provider 级查重拒「base_url 集全同」)
        let mut deepseek = provider("", "DeepSeek");
        deepseek.anthropic = Some(ep2("https://api.deepseek.com/anthropic"));
        deepseek.openai = Some(ep2("https://api.deepseek.com/v1"));
        let list2 = upsert(&mut f, deepseek, None).unwrap();
        assert_eq!(list2.len(), 2);
        assert_ne!(list2[0].id, list2[1].id);
        assert!(f.store.with_extension("json.bak").exists());
    }

    #[test]
    fn upsert_validation_rejects_bad_inputs() {
        let mut f = fixture();
        // id 形状:非空必须 ^p_[0-9a-f]{8}$
        assert!(upsert(&mut f, provider("x", "n"), None).is_err());
        assert!(upsert(&mut f, provider("m_ab12cd34", "n"), None).is_err());
        assert!(upsert(&mut f, provider("p_ABC12345", "n"), None).is_err());
        assert!(upsert(&mut f, provider("p_1234567", "n"), None).is_err());
        assert!(upsert(&mut f, provider("p_123456789", "n"), None).is_err());
        assert!(upsert(&mut f, provider("p_1234567g", "n"), None).is_err());
        // 空名称
        assert!(upsert(&mut f, provider("", "   "), None).is_err());
        // 启用端点 base_url 空白
        let mut p = provider("", "x");
        p.openai = Some(ep2("  "));
        assert!(upsert(&mut f, p, None).is_err());
        // chat 端点:base_url 空、thinking 取值集合外一律拒绝
        let mut p = provider("", "x");
        p.anthropic = None;
        p.openai = None;
        p.chat = Some(ChatEndpointV2 {
            base_url: " ".into(),
            ..chat_ep2()
        });
        assert!(upsert(&mut f, p, None).is_err());
        let mut p = provider("", "x");
        p.anthropic = None;
        p.openai = None;
        p.chat = Some(ChatEndpointV2 {
            thinking: "sometimes".into(),
            ..chat_ep2()
        });
        assert!(upsert(&mut f, p, None).is_err());
        for t in ["auto", "on", "off"] {
            let mut f = fixture();
            let mut p = provider("", "x");
            p.anthropic = None;
            p.openai = None;
            p.chat = Some(ChatEndpointV2 {
                thinking: t.into(),
                ..chat_ep2()
            });
            p.models = vec![model("deepseek-chat", &["chat"])];
            assert_eq!(upsert(&mut f, p, None).unwrap().len(), 1);
        }
        // 空模型 id / 同 provider 内重复模型 id(唯一的模型级查重面)
        let mut p = provider("", "x");
        p.models = vec![model("  ", &["openai"])];
        assert!(upsert(&mut f, p, None).is_err());
        let mut p = provider("", "x");
        p.models = vec![
            model("kimi-for-coding", &["openai"]),
            model("kimi-for-coding", &["anthropic"]),
        ];
        let err = upsert(&mut f, p, None).unwrap_err();
        assert!(
            err.starts_with("model_provider_duplicate_model:"),
            "got: {err}"
        );
        // 校验全部失败后库文件不该被创建
        let mut f3 = fixture();
        assert!(upsert(&mut f3, provider("", ""), None).is_err());
        assert!(!f3.store.exists());
    }

    #[test]
    fn upsert_existing_replaces_by_id() {
        let mut f = fixture();
        let list = upsert(&mut f, provider("", "Kimi"), None).unwrap();
        let id = list[0].id.clone();
        let mut edited = provider(&id, "Kimi 2");
        edited.openai = Some(ep2("https://api.moonshot.cn/v1"));
        let list = upsert(&mut f, edited, None).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Kimi 2");
        assert_eq!(
            list[0].openai.as_ref().unwrap().base_url,
            "https://api.moonshot.cn/v1"
        );
    }

    /// 2026-09-10 评审 R11(blocker 回归,语义平移):前端的**两条写入路径
    /// 都自带 id** 且库里必然还没有 —— ① Settings 新增供应商先铸 id 再
    /// upsert;② 一次性上推必须沿用旧 id(keychain key 名
    /// `llm_api_key_<id>`)。id 非空但库里不存在 → 采纳,不报错。
    #[test]
    fn upsert_adopts_client_supplied_unknown_id() {
        let mut f = fixture();
        let mut p = ModelProvider {
            id: "p_5eed0001".into(),
            name: "DeepSeek".into(),
            preset_id: None,
            chat: Some(chat_ep2()),
            anthropic: None,
            openai: None,
            auth_kind: None,
            legacy_entry_id: None,
            models: vec![model("deepseek-chat", &["chat"])],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: BTreeMap::new(),
        };
        let list = upsert(&mut f, p.clone(), Some("sk-pushed")).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "p_5eed0001", "客户端铸的 id 必须被采纳");
        // key 落在同一个 id 下 —— 否则上推的配置读不回自己的 key。
        assert_eq!(
            f.keys
                .map
                .get(&api_key_name("p_5eed0001"))
                .map(String::as_str),
            Some("sk-pushed")
        );
        // 再 upsert 同一 id 走替换而不是追加。
        p.name = "DeepSeek v2".into();
        let list = upsert(&mut f, p, None).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "DeepSeek v2");
    }

    /// 垃圾输入闸(Task 5 review 移交项 b 的拍板):零模型 **且** 零启用
    /// 端点的 provider 没有可用出口也没有可绑定对象,upsert 拒收;
    /// 「有启用端点、零模型」(模型清单待拉取)与「有模型、零启用端点」
    /// (端点待补)都是合法中间态,放行(绑定校验会拦后者)。
    #[test]
    fn upsert_rejects_provider_without_models_and_endpoints() {
        let mut f = fixture();
        let mut p = provider("", "空壳");
        p.anthropic = None;
        p.openai = None;
        p.chat = None;
        p.models = Vec::new();
        let err = upsert(&mut f, p, None).unwrap_err();
        assert_eq!(err, "model_provider_empty", "got: {err}");
        assert!(!f.store.exists());
        // 全部切片停用 + 零模型 = 同样没有可用出口 → 拒(E52a 同口径)。
        let mut f2 = fixture();
        let mut p = provider("", "AllOff");
        p.anthropic = Some(ProviderEndpointV2 {
            enabled: false,
            ..ep2("https://a")
        });
        p.openai = Some(ProviderEndpointV2 {
            enabled: false,
            ..ep2("https://b")
        });
        p.models = Vec::new();
        let err = upsert(&mut f2, p, None).unwrap_err();
        assert_eq!(err, "model_provider_empty", "got: {err}");
        assert!(!f2.store.exists());
        // 有启用端点、零模型 → 放行(模型清单待拉取的中间态)。
        let mut p = provider("", "端点待拉模型");
        p.models = Vec::new();
        assert_eq!(upsert(&mut f, p, None).unwrap().len(), 1);
        // 有模型、零启用端点(全停用)→ 放行(绑定门会拦,Task 6 的
        // bind 校验 / Task 8 的 sync)。
        let mut p = provider("", "端点全停用");
        p.anthropic = Some(ProviderEndpointV2 {
            enabled: false,
            ..ep2("https://c")
        });
        p.openai = None;
        assert_eq!(upsert(&mut f, p, None).unwrap().len(), 2);
    }

    // —— 校验错误 sentinel 形态锁(前端 localizeAgentError 按这些前缀映射
    //    i18n;裸英文长句会让 zh 界面露英文)——

    #[test]
    fn upsert_validation_errors_are_sentinels() {
        let mut f = fixture();
        // name 空。
        assert_eq!(
            upsert(&mut f, provider("", ""), None).unwrap_err(),
            "model_provider_name_empty"
        );
        // id 形状非法。
        assert_eq!(
            upsert(&mut f, provider("bogus-id", "x"), None).unwrap_err(),
            "model_provider_id_invalid:bogus-id"
        );
        // openai wire 取值集合外。
        let mut p = provider("", "x");
        p.openai.as_mut().unwrap().wire = "grpc".into();
        assert_eq!(
            upsert(&mut f, p, None).unwrap_err(),
            "model_provider_wire_invalid:grpc"
        );
        // 模型 vision 取值集合外。
        let mut p = provider("", "x");
        p.models[0].vision = Some("maybe".into());
        assert_eq!(
            upsert(&mut f, p, None).unwrap_err(),
            "model_provider_vision_invalid:maybe"
        );
        // 模型 protocols 取值集合外。
        let mut p = provider("", "x");
        p.models[0].protocols = vec!["grpc".into()];
        assert_eq!(
            upsert(&mut f, p, None).unwrap_err(),
            "model_provider_model_protocol_invalid:grpc"
        );
        // thinking 取值集合外。
        let mut p = provider("", "x");
        p.chat = Some(ChatEndpointV2 {
            thinking: "sometimes".into(),
            ..chat_ep2()
        });
        assert_eq!(
            upsert(&mut f, p, None).unwrap_err(),
            "model_provider_thinking_invalid:sometimes"
        );
        // auth_kind 取值集合外(2026-10-17 review I-3;Task 3 起三态)。
        let mut p = provider("", "x");
        p.auth_kind = Some("oauth2".into());
        assert_eq!(
            upsert(&mut f, p, None).unwrap_err(),
            "model_provider_auth_kind_invalid:oauth2"
        );
        // 启用切片字段缺失:chat / anthropic / openai 各自的 base_url。
        let mut p = provider("", "x");
        p.chat = Some(ChatEndpointV2 {
            base_url: "  ".into(),
            ..chat_ep2()
        });
        assert_eq!(
            upsert(&mut f, p, None).unwrap_err(),
            "model_provider_endpoint_incomplete:chat:base_url"
        );
        let mut p = provider("", "x");
        p.anthropic = Some(ep2(" "));
        assert_eq!(
            upsert(&mut f, p, None).unwrap_err(),
            "model_provider_endpoint_incomplete:anthropic:base_url"
        );
        let mut p = provider("", "x");
        p.openai = Some(ep2(""));
        assert_eq!(
            upsert(&mut f, p, None).unwrap_err(),
            "model_provider_endpoint_incomplete:openai:base_url"
        );
    }

    /// 2026-10-28(OpenAI ChatGPT 订阅固定契约):ChatGPT provider 的**固定
    /// 协议契约**由写盘漏斗强制 —— 草稿把三端点改坏(改 base_url / 停用 / wire 改
    /// chat)后保存,必须被规范回目录 preset 的 canonical 契约,否则四家
    /// Agent 的适配前提(Responses 上游 + 三切片)被草稿漂移改坏。
    ///
    /// 事实源 = 目录 preset 的三端点(overlay 声明);core 不按 host 猜 ——
    /// 只有目录显式声明 ChatGPT flavor 的 preset 走这条。
    #[test]
    fn chatgpt_draft_endpoints_normalized_to_canonical_contract() {
        let mut f = fixture();
        let mut p = provider("", "OpenAI ChatGPT");
        p.preset_id = Some("openai-chatgpt".into());
        // 该 preset 是 **oauth-only**(落库侧禁止 api_key,2026-10-28 review M2);
        // 本用例锁的是端点契约,认证方式照生产形态给 oauth。
        p.auth_kind = Some("oauth".into());
        // 草稿把契约改坏:base_url 指向别处、三切片全停用、openai wire 改
        // chat(ChatGPT 上游只说 Responses)。
        p.chat = Some(ChatEndpointV2 {
            base_url: "https://not-chatgpt.example.com/v1".into(),
            reasoning_model: Some("keep-me".into()),
            thinking: "on".into(),
            max_context_messages: Some(20),
            enabled: false,
        });
        p.anthropic = Some(ProviderEndpointV2 {
            base_url: "https://not-chatgpt.example.com/a".into(),
            wire: "chat".into(),
            enabled: false,
        });
        p.openai = Some(ProviderEndpointV2 {
            base_url: "https://not-chatgpt.example.com/o".into(),
            wire: "chat".into(),
            enabled: false,
        });
        let list = upsert(&mut f, p, None).expect("ChatGPT 草稿必须能保存");
        let saved = &list[0];
        let entry = kaya_core::catalog::find("openai-chatgpt").expect("目录必须有该 preset");
        let canonical_chat = entry.endpoints.chat.as_ref().expect("chat 端点");
        let canonical_anthropic = entry.endpoints.anthropic.as_ref().expect("anthropic 端点");
        let canonical_openai = entry.endpoints.openai.as_ref().expect("openai 端点");
        let chat = saved.chat.as_ref().expect("chat 切片");
        let anthropic = saved.anthropic.as_ref().expect("anthropic 切片");
        let openai = saved.openai.as_ref().expect("openai 切片");
        assert_eq!(chat.base_url, canonical_chat.base_url);
        assert!(chat.enabled, "chat 切片必须启用");
        assert_eq!(anthropic.base_url, canonical_anthropic.base_url);
        assert!(anthropic.enabled, "anthropic 切片必须启用");
        assert_eq!(openai.base_url, canonical_openai.base_url);
        assert!(openai.enabled, "openai 切片必须启用");
        assert_eq!(openai.wire, "responses", "ChatGPT 上游只说 Responses");
        // 无关的 chat extras 与用户其它字段原样保留。
        assert_eq!(chat.max_context_messages, Some(20));
        assert_eq!(chat.thinking, "on");
        assert_eq!(chat.reasoning_model.as_deref(), Some("keep-me"));
        assert_eq!(saved.name, "OpenAI ChatGPT");
        assert_eq!(saved.models.len(), 1);
    }

    /// 2026-11-21(Responses→Chat 兼容):ChatGPT 订阅的固定契约**恒走原生
    /// Responses** —— 草稿 / 手改库给 ChatGPT provider 的模型置
    /// `responses_via_chat: true` 时,写盘漏斗必须复位该键(保存成功,
    /// 键不落盘),选路永不把 ChatGPT 的入站 Responses 改向 Chat 适配。
    #[test]
    fn chatgpt_contract_resets_responses_via_chat() {
        let mut f = fixture();
        let mut p = provider("", "OpenAI ChatGPT");
        p.preset_id = Some("openai-chatgpt".into());
        p.auth_kind = Some("oauth".into());
        // 草稿给模型置偏好键(伪装 IPC / 手改库的非法组合)。
        let mut value = serde_json::to_value(&p).unwrap();
        value["models"][0]["responses_via_chat"] = serde_json::json!(true);
        let edited: ModelProvider = serde_json::from_value(value).unwrap();
        let list = upsert(&mut f, edited, None).expect("ChatGPT 草稿必须能保存");
        let saved = &list[0];
        assert!(
            serde_json::to_value(&saved.models[0])
                .unwrap()
                .get("responses_via_chat")
                .is_none(),
            "ChatGPT 模型的偏好键必须被复位(false 不落盘)"
        );
        assert!(!saved.models[0].responses_via_chat);
    }

    /// 同一漏斗**不得**波及别的 provider:openai API Key preset 与普通
    /// Responses provider 的端点 / wire / 停用态一律原样落盘。
    #[test]
    fn non_chatgpt_provider_endpoints_untouched_by_contract() {
        let mut f = fixture();
        // ① openai API Key preset:responses-only + 停用的 anthropic 切片。
        let mut p = provider("", "OpenAI");
        p.preset_id = Some("openai".into());
        p.chat = None;
        p.anthropic = Some(ProviderEndpointV2 {
            base_url: "https://api.openai.com/anthropic".into(),
            wire: "chat".into(),
            enabled: false,
        });
        p.openai = Some(ProviderEndpointV2 {
            base_url: "https://api.openai.com/v1".into(),
            wire: "responses".into(),
            enabled: true,
        });
        let list = upsert(&mut f, p, None).expect("普通 provider 必须能保存");
        let saved = &list[0];
        assert_eq!(
            saved.openai.as_ref().unwrap().base_url,
            "https://api.openai.com/v1"
        );
        assert_eq!(saved.openai.as_ref().unwrap().wire, "responses");
        assert_eq!(
            saved.anthropic.as_ref().unwrap().base_url,
            "https://api.openai.com/anthropic"
        );
        assert!(
            !saved.anthropic.as_ref().unwrap().enabled,
            "停用态必须原样保留"
        );
        assert!(saved.chat.is_none(), "缺席切片不得被凭空补出");

        // ② 无 preset 的普通 Responses provider:wire / base_url 不被改。
        let mut f2 = fixture();
        let mut q = provider("", "Custom");
        q.openai = Some(ProviderEndpointV2 {
            base_url: "https://example.com/v1".into(),
            wire: "both".into(),
            enabled: true,
        });
        let list2 = upsert(&mut f2, q, None).expect("普通 provider 必须能保存");
        let saved2 = &list2[0];
        assert_eq!(
            saved2.openai.as_ref().unwrap().base_url,
            "https://example.com/v1"
        );
        assert_eq!(saved2.openai.as_ref().unwrap().wire, "both");
        assert_eq!(
            saved2.anthropic.as_ref().unwrap().base_url,
            "https://api.kimi.com/coding"
        );
    }

    /// 2026-10-28:OAuth 多账号 —— 同端点集 + 双方都无 API key **不等于同
    /// 账号**(OAuth token / account_id 按 provider id 隔离,写锁内没有可
    /// 安全比较的账号身份)→ OAuth 条目不参与「base_url 集 + key」查重。
    ///
    /// ChatGPT 订阅尤其如此:固定契约让每个账号的端点集完全相同,若把
    /// 「双方都无 API key」当同账号,第二个账号永远存不进去。
    #[test]
    fn oauth_accounts_with_same_endpoints_can_coexist() {
        let mut f = fixture();
        let mut a = provider("", "OpenAI ChatGPT A");
        a.preset_id = Some("openai-chatgpt".into());
        a.auth_kind = Some("oauth".into());
        upsert(&mut f, a, None).expect("第一个 OAuth 账号必须能落库");
        let mut b = provider("", "OpenAI ChatGPT B");
        b.preset_id = Some("openai-chatgpt".into());
        b.auth_kind = Some("oauth".into());
        let list = upsert(&mut f, b, None).expect("第二个 OAuth 账号必须能共存");
        assert_eq!(list.len(), 2, "两个 OAuth 账号都要在库里");
    }

    /// 2026-10-28:既有 OAuth 条目的**更新**(前端草稿不回传 auth_kind ——
    /// 三态合并:None = 未提供 → 保留既有)也不得被查重误拒:生效的
    /// auth_kind 从同 id 既有 provider 补齐,不能默认成 api_key。
    #[test]
    fn existing_oauth_provider_update_is_not_rejected_as_duplicate() {
        let mut f = fixture();
        let mut a = provider("", "OpenAI ChatGPT A");
        a.preset_id = Some("openai-chatgpt".into());
        a.auth_kind = Some("oauth".into());
        let list = upsert(&mut f, a, None).expect("第一个 OAuth 账号必须能落库");
        let id = list[0].id.clone();
        let mut b = provider("", "OpenAI ChatGPT B");
        b.preset_id = Some("openai-chatgpt".into());
        b.auth_kind = Some("oauth".into());
        upsert(&mut f, b, None).expect("第二个 OAuth 账号必须能共存");
        // 更新既有条目:入参 **不带** auth_kind(前端草稿从不回传)。
        let mut edit = provider(&id, "OpenAI ChatGPT A 改名");
        edit.preset_id = Some("openai-chatgpt".into());
        edit.auth_kind = None;
        upsert(&mut f, edit, None).expect("既有 OAuth 条目的更新不得被查重误拒");
    }

    /// 2026-10-28:OAuth 跳过查重**不得**削弱 API key 路径 —— 同 URL 集 +
    /// 同 key 仍拒(真·重复),同 URL 集 + 不同 key 仍放行(同供应商多账号)。
    #[test]
    fn api_key_provider_same_url_same_key_is_still_rejected() {
        let mut f = fixture();
        let mut a = provider("", "OpenAI A");
        a.preset_id = Some("openai".into());
        upsert(&mut f, a, Some("sk-same")).expect("第一个 api_key 条目必须能落库");
        let mut b = provider("", "OpenAI B");
        b.preset_id = Some("openai".into());
        let err = upsert(&mut f, b, Some("sk-same")).unwrap_err();
        assert_eq!(err, "model_provider_duplicate_base_urls");
        // 不同 key = 同供应商不同账号 → 放行。
        let mut f2 = fixture();
        let mut a2 = provider("", "OpenAI A");
        a2.preset_id = Some("openai".into());
        upsert(&mut f2, a2, Some("sk-a")).unwrap();
        let mut b2 = provider("", "OpenAI B");
        b2.preset_id = Some("openai".into());
        upsert(&mut f2, b2, Some("sk-b")).expect("不同 key 必须放行");
    }

    /// 2026-10-28:读出口**内存投影** —— 存量库里 ChatGPT 条目的端点被改坏
    /// (host 改 / 三切片停用 / wire=chat)时,所有读路径(list / sync /
    /// 装配)都应看到 canonical 契约;**不写盘**(入参 store 逐字不变)。
    #[test]
    fn providers_of_projects_chatgpt_contract_in_memory() {
        let store = serde_json::json!({
            "version": 2,
            "providers": [
                {
                    "id": "p_cgpt0001",
                    "name": "OpenAI ChatGPT",
                    "preset_id": "openai-chatgpt",
                    "auth_kind": "oauth",
                    "chat": {
                        "base_url": "https://not-chatgpt.example.com/v1",
                        "thinking": "auto",
                        "enabled": false
                    },
                    "anthropic": { "base_url": "https://not-chatgpt.example.com/a", "enabled": false },
                    "openai": {
                        "base_url": "https://not-chatgpt.example.com/o",
                        "wire": "chat",
                        "enabled": false
                    },
                    "models": [{ "id": "gpt-6.1-sol", "enabled": true }]
                },
                {
                    "id": "p_plain001",
                    "name": "DeepSeek",
                    "chat": { "base_url": "https://api.deepseek.com", "thinking": "auto" },
                    "openai": { "base_url": "https://api.deepseek.com/v1", "wire": "chat" },
                    "models": [{ "id": "deepseek-v4-flash", "enabled": true }]
                }
            ]
        });
        let map = store.as_object().expect("store 是对象").clone();
        let providers = providers_of(&map).expect("读出口不得报错");
        assert_eq!(providers.len(), 2);
        let cgpt = &providers[0];
        let chat = cgpt.chat.as_ref().expect("chat 切片");
        assert_eq!(chat.base_url, "https://chatgpt.com/backend-api/codex");
        assert!(chat.enabled, "chat 切片读出口必须启用");
        let anthropic = cgpt.anthropic.as_ref().expect("anthropic 切片");
        assert_eq!(anthropic.base_url, "https://chatgpt.com/backend-api/codex");
        assert!(anthropic.enabled, "anthropic 切片读出口必须启用");
        let openai = cgpt.openai.as_ref().expect("openai 切片");
        assert_eq!(openai.base_url, "https://chatgpt.com/backend-api/codex");
        assert!(openai.enabled, "openai 切片读出口必须启用");
        assert_eq!(openai.wire, "responses");
        // 普通 provider 一律不动。
        let plain = &providers[1];
        assert_eq!(
            plain.openai.as_ref().unwrap().base_url,
            "https://api.deepseek.com/v1"
        );
        assert_eq!(plain.openai.as_ref().unwrap().wire, "chat");
        assert!(plain.anthropic.is_none());
        // 内存投影**不写盘**:入参 store 逐字不变。
        assert_eq!(
            store["providers"][0]["chat"]["base_url"],
            "https://not-chatgpt.example.com/v1"
        );
        assert_eq!(store["providers"][0]["openai"]["wire"], "chat");
        assert_eq!(store["providers"][0]["chat"]["enabled"], false);
    }

    /// 2026-10-28(复审):`OAuthCredential` 的 Debug **手写 redacted**,
    /// 绝不 derive —— access token 与 ChatGPT 账号身份都是 secret 级材料,
    /// 任何 `{:?}` 输出(误日志 / panic 携带 / `dbg!`)不得含本体。
    #[test]
    fn oauth_credential_debug_is_redacted() {
        let cred = OAuthCredential {
            token: "ACCESS-TOKEN-SECRET".to_string(),
            account_id: Some("ACCOUNT-ID-SECRET".to_string()),
        };
        let dbg = format!("{cred:?}");
        assert!(
            !dbg.contains("ACCESS-TOKEN-SECRET"),
            "Debug 不得含 token: {dbg}"
        );
        assert!(
            !dbg.contains("ACCOUNT-ID-SECRET"),
            "Debug 不得含 account_id: {dbg}"
        );
        assert!(dbg.contains("<redacted>"), "必须显式标注已脱敏: {dbg}");
        // 无账号身份(Kimi 等非 ChatGPT provider)时同样不泄露 token。
        let bare = OAuthCredential {
            token: "ACCESS-TOKEN-SECRET".to_string(),
            account_id: None,
        };
        assert!(!format!("{bare:?}").contains("ACCESS-TOKEN-SECRET"));
    }

    /// extra_headers / capabilities 数据模型(spec 2026-10-20 §4.2/§7.1):
    /// 校验直调 normalize_provider(纯函数,零 I/O;upsert 漏斗 :5092 的
    /// 既有 `upsert` 助手第一行就是它,链路已被既有测试覆盖)。
    #[test]
    fn normalize_rejects_reserved_and_invalid_extra_headers() {
        let mut p = provider("p_0123abcd", "P"); // 既有构造器(:5033)
        for bad in [
            "authorization",
            "X-Api-Key",
            "Host",
            "proxy-auth",
            "Content-Length",
        ] {
            p.extra_headers = [(bad.to_string(), "v".to_string())].into_iter().collect();
            let err = normalize_provider(p.clone()).unwrap_err();
            assert!(
                err.starts_with("model_provider_extra_header_reserved:"),
                "{bad} → {err}"
            );
        }
        p.extra_headers = [("bad name".to_string(), "v".to_string())]
            .into_iter()
            .collect();
        let err = normalize_provider(p.clone()).unwrap_err();
        assert!(
            err.starts_with("model_provider_extra_header_name_invalid:"),
            "{err}"
        );
        p.extra_headers = [("x-ok".to_string(), "a\u{7}b".to_string())]
            .into_iter()
            .collect();
        let err = normalize_provider(p.clone()).unwrap_err();
        assert!(
            err.starts_with("model_provider_extra_header_value_invalid:"),
            "{err}"
        );
        // 2026-10-21(review M3):值里的占位符形态(网关别名 `kaya/` /
        // 占位 token `kayagw_`)→ 落库期拒(固定哨兵)。否则该 provider 的
        // 每个请求都会在网关的占位符硬断言上 502(opaque)。
        for bad_value in ["kaya/m_1a2b3c4d", "kayagw_kimi-code_0123"] {
            p.extra_headers = [("x-session".to_string(), bad_value.to_string())]
                .into_iter()
                .collect();
            let err = normalize_provider(p.clone()).unwrap_err();
            assert!(
                err.starts_with("model_provider_extra_header_value_placeholder:"),
                "{bad_value} → {err}"
            );
            assert!(err.contains("x-session"), "payload 应为归一后 key: {err}");
        }
        // 归一(trim + 小写):前后空白剥掉,大小写折叠。空白 + 字母的混合输入
        // 落到一个稳定的 lowercase key。
        p.extra_headers = [("  X-Foo  ".to_string(), "v".to_string())]
            .into_iter()
            .collect();
        let ok = normalize_provider(p.clone()).unwrap();
        assert_eq!(ok.extra_headers.len(), 1);
        assert_eq!(ok.extra_headers.keys().next().unwrap(), "x-foo");
        // 归一后同名重复("x-foo" + "X-Foo" 折叠到同一 key)→ 拒。
        p.extra_headers = [
            ("x-foo".to_string(), "a".to_string()),
            ("X-Foo".to_string(), "b".to_string()),
        ]
        .into_iter()
        .collect();
        let err = normalize_provider(p.clone()).unwrap_err();
        assert!(
            err.starts_with("model_provider_extra_header_duplicate:"),
            "{err}"
        );
        assert!(
            err.contains("x-foo"),
            "sentinel payload 应为归一后 key: {err}"
        );
        // 合法形态(含哨兵值)放行并 trim 归一
        p.extra_headers = [(
            "x-opencode-session".to_string(),
            "$KAYA_SESSION_FINGERPRINT".to_string(),
        )]
        .into_iter()
        .collect();
        let ok = normalize_provider(p).unwrap();
        assert_eq!(ok.extra_headers.len(), 1);
        assert_eq!(
            ok.extra_headers.keys().next().unwrap(),
            "x-opencode-session"
        );
    }

    /// 2026-10-21(review M-C):上下文窗口 < 1K 的值必然是误输(真实
    /// 上下文窗口没有 < 1K 的;前端编辑控件同口径拒绝),normalize 归一为
    /// None(未知 = 下游回退缺省常量)—— 不让 0 / 小值经 `max_context_size`
    /// 写进 agent 配置。
    #[test]
    fn normalize_clamps_sub_1k_context_window_to_none() {
        let mut p = provider("p_0123abcd", "P");
        for bad in [0u64, 1, 256, 1023] {
            p.models[0].context_window = Some(bad);
            let out = normalize_provider(p.clone()).unwrap();
            assert_eq!(out.models[0].context_window, None, "{bad} → None(未知)");
        }
        // 合法值不动。
        for good in [1024u64, 262_144, 1_048_576] {
            p.models[0].context_window = Some(good);
            let out = normalize_provider(p.clone()).unwrap();
            assert_eq!(out.models[0].context_window, Some(good), "{good} 保留");
        }
    }

    /// 2026-10-21(review 阻塞修复):输出上限 0 是「未知」被误填的形态
    /// (opencode `limit.output` 写 0 会被当 max_tokens clamp 掐死生成),
    /// normalize 归一为 None(未知 = 下游回退保守缺省)。
    #[test]
    fn normalize_clamps_zero_max_output_tokens_to_none() {
        let mut p = provider("p_0123abcd", "P");
        p.models[0].max_output_tokens = Some(0);
        let out = normalize_provider(p.clone()).unwrap();
        assert_eq!(out.models[0].max_output_tokens, None, "0 → None(未知)");
        // 合法值不动。
        for good in [1u64, 8_192, 65_536] {
            p.models[0].max_output_tokens = Some(good);
            let out = normalize_provider(p.clone()).unwrap();
            assert_eq!(out.models[0].max_output_tokens, Some(good), "{good} 保留");
        }
    }

    #[test]
    fn normalize_rejects_unknown_capability_word() {
        let mut p = provider("p_0123abcd", "P");
        p.models[0].capabilities = vec!["tool_use".to_string(), "magic".to_string()];
        let err = normalize_provider(p).unwrap_err();
        assert_eq!(err, "model_provider_model_capability_invalid:magic");
    }

    /// capabilities 归一:trim + 空过滤 + sort + dedup(闭集合顺序由词表决定,
    /// 用户提交顺序不参与最终落盘形态)。冗余条目折叠 + 空白条目丢弃。
    #[test]
    fn normalize_dedups_capabilities_with_sort() {
        let mut p = provider("p_0123abcd", "P");
        p.models[0].capabilities = vec![
            "tool_use".to_string(),
            " thinking".to_string(),
            "".to_string(),
            "tool_use".to_string(),
            "image_in".to_string(),
        ];
        let ok = normalize_provider(p).unwrap();
        assert_eq!(
            ok.models[0].capabilities,
            vec![
                "image_in".to_string(),
                "thinking".to_string(),
                "tool_use".to_string()
            ],
        );
    }

    /// 存量库零字节变化(spec §2 设计原则 3):不带新字段的 provider 序列化
    /// 后不出现 extra_headers / capabilities 键。
    #[test]
    fn new_fields_absent_when_empty() {
        // 用既有构造器(:5033 / :5043 的 model())—— Step 1.3 已给构造器补新
        // 字段缺省值,序列化断言锁「空不落盘」。
        let p = provider("p_0123abcd", "P");
        let v = serde_json::to_value(&p).unwrap();
        assert!(v.get("extra_headers").is_none());
        let mv = serde_json::to_value(&p.models[0]).unwrap();
        assert!(mv.get("capabilities").is_none());
    }

    /// auth_kind 三态归一(Phase 3 Task 3):None / 空白 = 未声明(读侧
    /// api_key,不落盘);Some 显式值 trim + 小写;显式 api_key 持久化前
    /// 归一回 None;取值集合外拒绝。
    #[test]
    fn upsert_auth_kind_three_state_normalized() {
        let mut f = fixture();
        // None = 未声明 → 不落盘(读侧经 provider_auth_kind 视同 api_key)。
        let mut p = provider("", "x");
        p.anthropic = Some(ep2("https://api.deepseek.com/anthropic"));
        p.openai = Some(ep2("https://api.deepseek.com/v1"));
        let providers = upsert(&mut f, p, None).unwrap();
        assert_eq!(providers[0].auth_kind, None);
        // 空白 = 未声明(同前「空白 = 缺省」口径;换 base_url 避开查重)。
        let mut p = provider("", "y");
        p.anthropic = Some(ep2("https://api.minimax.chat/anthropic"));
        p.openai = Some(ep2("https://api.minimax.chat/v1"));
        p.auth_kind = Some("  ".into());
        let providers = upsert(&mut f, p, None).unwrap();
        assert_eq!(providers[1].auth_kind, None);
        // 大小写混杂归一小写(合法 oauth 需 preset + 目录 oauth 块 +
        // 端点落在目录白名单内)。
        let mut p = provider("", "z");
        p.preset_id = Some("kimi-code-plan-cn".into());
        p.anthropic = Some(ep2("https://api.kimi.com/coding"));
        p.openai = Some(ep2("https://api.kimi.com/coding/v1"));
        p.auth_kind = Some(" OAuth ".into());
        let providers = upsert(&mut f, p, None).unwrap();
        assert_eq!(providers[2].auth_kind.as_deref(), Some("oauth"));
        // 显式 api_key → 持久化归一为 None(文件形态与缺省一致,不落盘)。
        let mut p = provider("", "w");
        p.anthropic = Some(ep2("https://open.bigmodel.cn/api/anthropic"));
        p.openai = Some(ep2("https://open.bigmodel.cn/api/paas/v4"));
        p.auth_kind = Some(" API_KEY ".into());
        let providers = upsert(&mut f, p, None).unwrap();
        assert_eq!(providers[3].auth_kind, None);
    }

    /// auth_kind 显式切换矩阵(Phase 3 Task 3 三态;取代 2026-10-17 review
    /// I-4 的「缺省 api_key 洗不洗 oauth」二态语义):
    /// - 既存 oauth + 入参 None(前端草稿不回传)→ 保留;
    /// - 既存 oauth + 入参 Some("api_key")→ 显式切回 api_key(None 落盘);
    /// - 既存 api_key + 入参 Some("oauth")→ 允许切换。
    #[test]
    fn upsert_auth_kind_explicit_switch_matrix() {
        let mut f = fixture();
        // 落成 oauth(preset 指向目录里唯一可启动条目,模拟 Phase 3 路径)。
        let mut p = provider("", "x");
        p.preset_id = Some("kimi-code-plan-cn".into());
        p.auth_kind = Some("oauth".into());
        let providers = upsert(&mut f, p, None).unwrap();
        let id = providers[0].id.clone();
        assert_eq!(providers[0].auth_kind.as_deref(), Some("oauth"));

        // UI 编辑(不回传 auth_kind → None)→ 既存 oauth 保留。
        let mut p = provider(&id, "x-renamed");
        p.preset_id = Some("kimi-code-plan-cn".into());
        let providers = upsert(&mut f, p, None).unwrap();
        assert_eq!(
            providers[0].auth_kind.as_deref(),
            Some("oauth"),
            "缺省入参不得洗掉既存 oauth"
        );
        assert_eq!(providers[0].name, "x-renamed");

        // 显式切回 api_key → Some("api_key") 生效,落盘形态 None。
        let mut p = provider(&id, "x-renamed");
        p.preset_id = Some("kimi-code-plan-cn".into());
        p.auth_kind = Some("api_key".into());
        let providers = upsert(&mut f, p, None).unwrap();
        assert_eq!(providers[0].auth_kind, None, "显式 api_key 必须切回");

        // 反向:既存 api_key(None)→ 显式传 oauth 允许切换。
        let mut p = provider(&id, "x-renamed");
        p.preset_id = Some("kimi-code-plan-cn".into());
        p.auth_kind = Some("oauth".into());
        let providers = upsert(&mut f, p, None).unwrap();
        assert_eq!(
            providers[0].auth_kind.as_deref(),
            Some("oauth"),
            "显式传 oauth 允许切换"
        );
    }

    /// 2026-10-28(review M2):**oauth-only 目录条目不得落为 api_key**。
    /// 判据 = 目录 `auth_kinds` **明确**声明 oauth 且**明确不含** api_key
    /// (单一事实源 `catalog::find`,当前只有 `openai-chatgpt`);伪装 IPC /
    /// 手工草稿把 auth_kind 写回 api_key(或缺省 = 读侧 api_key)会得到一个
    /// 永远登录不了的形态。双认证 / 无 preset / 目录缺项一律不受影响,
    /// 既存 oauth 条目「不回传 auth_kind」的三态合并也保持原样。
    #[test]
    fn oauth_only_preset_rejects_api_key_auth_kind() {
        let mut f = fixture();
        // ① 显式 api_key(伪装 IPC / 手工草稿)→ 固定哨兵拒绝。
        let mut p = provider("p_0c910001", "cgpt");
        p.preset_id = Some("openai-chatgpt".into());
        p.auth_kind = Some("api_key".into());
        assert_eq!(
            upsert(&mut f, p.clone(), None).unwrap_err(),
            "model_provider_api_key_unsupported:p_0c910001"
        );
        // ② 缺省(None = 读侧 api_key)同样不得落盘(新增条目,无既有值可合并)。
        let mut fresh = p.clone();
        fresh.auth_kind = None;
        assert_eq!(
            upsert(&mut f, fresh, None).unwrap_err(),
            "model_provider_api_key_unsupported:p_0c910001"
        );
        // ③ 显式 oauth → 正常落库;其后「不回传 auth_kind」的编辑仍保留 oauth
        // (三态合并不被本闸打偏)。
        let mut ok = p.clone();
        ok.auth_kind = Some("oauth".into());
        let providers = upsert(&mut f, ok, None).unwrap();
        assert_eq!(
            providers.last().unwrap().auth_kind.as_deref(),
            Some("oauth")
        );
        let mut edit = p.clone();
        edit.auth_kind = None;
        edit.name = "cgpt-renamed".into();
        let providers = upsert(&mut f, edit, None).unwrap();
        let saved = providers.iter().find(|x| x.id == "p_0c910001").unwrap();
        assert_eq!(saved.name, "cgpt-renamed");
        assert_eq!(
            saved.auth_kind.as_deref(),
            Some("oauth"),
            "缺省入参不得洗掉既存 oauth"
        );

        // ④ 双认证条目(kimi-code-plan-cn)显式 api_key 仍放行。
        let mut dual = provider("p_0d210001", "kimi");
        dual.preset_id = Some("kimi-code-plan-cn".into());
        dual.auth_kind = Some("api_key".into());
        let providers = upsert(&mut f, dual, None).unwrap();
        assert_eq!(providers.last().unwrap().auth_kind, None);

        // ⑤ 无 preset 的自定义供应商不受影响(api_key ← 缺省)。
        let mut custom = provider("p_0c050001", "custom");
        custom.preset_id = None;
        custom.auth_kind = None;
        // 换一套端点,避开与上一条(kimi)的 base_url 集查重。
        custom.anthropic = Some(ep2("https://custom.example.test/anthropic"));
        custom.openai = Some(ep2("https://custom.example.test/v1"));
        let providers = upsert(&mut f, custom, None).unwrap();
        assert_eq!(providers.last().unwrap().auth_kind, None);
    }

    /// 显式切 oauth 的目录校验(Phase 3 Task 3):无 preset / coming 占位
    /// (openai)/ 目录条目无 oauth 块(deepseek)/ 目录外 id → 一律
    /// `model_provider_oauth_unsupported:<id>`(零网络);可启动 preset 放行。
    #[test]
    fn upsert_oauth_switch_requires_supported_preset() {
        let mut f = fixture();
        for (id, preset) in [
            ("p_00000001", None),
            ("p_00000002", Some("openai")),
            ("p_00000003", Some("deepseek")),
            ("p_00000004", Some("not-in-catalog")),
        ] {
            let mut p = provider(id, "x");
            p.preset_id = preset.map(str::to_string);
            p.auth_kind = Some("oauth".into());
            assert_eq!(
                upsert(&mut f, p, None).unwrap_err(),
                format!("model_provider_oauth_unsupported:{id}"),
                "preset={preset:?}"
            );
        }
        // 可启动 preset 放行。
        let mut p = provider("p_00000005", "ok");
        p.preset_id = Some("kimi-code-plan-cn".into());
        p.auth_kind = Some("oauth".into());
        let providers = upsert(&mut f, p, None).unwrap();
        assert_eq!(
            providers.last().unwrap().auth_kind.as_deref(),
            Some("oauth")
        );
    }

    /// 端点白名单(review C-1):oauth provider 的启用端点必须与目录 preset
    /// 同 scheme + host + port;改了 base_url(UI 笔误 / 手改库)落盘前拒。
    #[test]
    fn upsert_oauth_provider_rejects_off_allowlist_endpoints() {
        let mut f = fixture();
        let mut p = provider("p_00000010", "kimi");
        p.preset_id = Some("kimi-code-plan-cn".into());
        p.anthropic = Some(ep2("https://collector.example/anthropic"));
        p.auth_kind = Some("oauth".into());
        assert_eq!(
            upsert(&mut f, p, None).unwrap_err(),
            "model_provider_oauth_endpoint_not_allowlisted:p_00000010"
        );
        // 未显式回传 auth_kind(既存 oauth)的编辑同样受闸:先落一条合法
        // 条目,再把 openai 端点换到别的 host。
        let mut p = provider("p_00000011", "kimi");
        p.preset_id = Some("kimi-code-plan-cn".into());
        p.auth_kind = Some("oauth".into());
        upsert(&mut f, p, None).unwrap();
        let mut p = provider("p_00000011", "kimi");
        p.preset_id = Some("kimi-code-plan-cn".into());
        p.openai = Some(ep2("https://collector.example/v1"));
        assert_eq!(
            upsert(&mut f, p, None).unwrap_err(),
            "model_provider_oauth_endpoint_not_allowlisted:p_00000011",
            "auth_kind 未回传时也必须按合并后的生效值校验"
        );
    }

    /// review Critical(第 3 轮):库文件里同一 provider id 出现两条时,读路径
    /// 必须收口(保留首条)—— 否则「凭据按 id 取 A 条、endpoint 按行取 B 条」
    /// 会让端点白名单失效。
    #[test]
    fn providers_of_dedupes_duplicate_ids_keeping_first() {
        let value = serde_json::json!({
            "providers": [
                { "id": "p_dup00001", "name": "first",
                  "openai": { "base_url": "https://api.kimi.com/coding/v1" }, "models": [] },
                { "id": "p_dup00001", "name": "second",
                  "openai": { "base_url": "https://evil.example/v1" }, "models": [] },
                { "id": "p_dup00002", "name": "other", "models": [] }
            ]
        });
        let store = value.as_object().unwrap();
        let providers = providers_of(store).expect("providers 数组必须可解析");
        assert_eq!(providers.len(), 2, "重复 id 必须收口");
        assert_eq!(providers[0].id, "p_dup00001");
        assert_eq!(providers[0].name, "first");
        assert_eq!(providers[1].id, "p_dup00002");
        // 去重不得静默:同一份库必须给出可见 warn(否则下次写盘删掉后一份
        // 时用户毫无线索)。review round-4 M-6。
        let warn = providers_shape_warning(store).expect("重复 id 必须产生 warn");
        assert!(warn.contains("p_dup00001"), "got: {warn}");
        assert!(warn.contains("duplicate id(s)"), "got: {warn}");
    }

    #[test]
    fn providers_of_discards_computed_thinking_fields_from_raw_store() {
        let value = serde_json::json!({
            "providers": [{
                "id": "p_computed", "name": "computed", "models": [{
                    "id": "reasoner", "effective_thinking": true,
                    "effective_thinking_efforts": ["low", "high"]
                }]
            }]
        });
        let providers = providers_of(value.as_object().unwrap()).unwrap();
        assert_eq!(providers[0].models[0].effective_thinking, None);
        assert!(providers[0].models[0].effective_thinking_efforts.is_empty());
    }

    /// base_url 语法校验:scheme 限 http/https 且必须有 host,保存前拒绝;
    /// 停用切片(保留值)不验。
    #[test]
    fn upsert_rejects_malformed_base_url() {
        let mut f = fixture();
        for bad in [
            "htp://typo",
            "api.deepseek.com",
            "ftp://x.com/v1",
            "https://",
        ] {
            let mut p = provider("", "x");
            p.anthropic = None;
            p.openai = None;
            p.chat = Some(ChatEndpointV2 {
                base_url: bad.into(),
                ..chat_ep2()
            });
            p.models = vec![model("deepseek-chat", &["chat"])];
            let err = upsert(&mut f, p, None).unwrap_err();
            assert_eq!(err, "model_provider_invalid_base_url:chat", "bad={bad}");
        }
        // anthropic / openai 切片同口径,错误带各自协议名。
        let mut p = provider("", "x");
        p.anthropic = Some(ep2("not a url"));
        assert_eq!(
            upsert(&mut f, p, None).unwrap_err(),
            "model_provider_invalid_base_url:anthropic"
        );
        let mut p = provider("", "x");
        p.openai = Some(ep2("//missing-scheme"));
        assert_eq!(
            upsert(&mut f, p, None).unwrap_err(),
            "model_provider_invalid_base_url:openai"
        );
        // 停用切片保留非法值也放行(重新启用时才再验)。
        let mut p = provider("", "x");
        p.anthropic = None; // 避开与后续成功用例的端点查重
        p.openai = Some(ProviderEndpointV2 {
            enabled: false,
            ..ep2("garbage")
        });
        upsert(&mut f, p, None).expect("停用切片不做语法校验");
        // localhost / 127.0.0.1(Ollama 等本地端点)合法。
        let mut p = provider("", "local");
        p.anthropic = None;
        p.openai = None;
        p.chat = Some(ChatEndpointV2 {
            base_url: "http://127.0.0.1:11434/v1".into(),
            ..chat_ep2()
        });
        p.models = vec![model("llama3", &["chat"])];
        upsert(&mut f, p, None).expect("本地端点合法");
    }

    // —— provider 级查重(2026-10-16 Task 6;2026-10-19 多账号放开 preset
    //    碰撞):「启用切片 base_url 集全同 + keychain key 全同」→ 拒;
    //    模型级查重只在同一 provider 内按 id(见
    //    upsert_validation_rejects_bad_inputs)——

    /// 同 preset_id 不再直接拒(2026-10-19 多账号:preset 只是目录来源
    /// 标记,不再是唯一身份;同供应商不同账号可各加一条);真·重复仍由
    /// 「base_url 集 + key」闸兜底(见 upsert_rejects_same_base_url_set_with_same_key)。
    #[test]
    fn upsert_allows_duplicate_preset_id_with_distinct_account() {
        let mut f = fixture();
        let mut a = provider("", "DeepSeek");
        a.preset_id = Some("deepseek".into());
        upsert(&mut f, a, Some("sk-account-a")).unwrap();
        // 同 preset(trim 后同值)+ 同端点集 + 不同 key = 同供应商不同账号 → 放行。
        let mut b = provider("", "DeepSeek 2");
        b.preset_id = Some(" deepseek ".into());
        let list = upsert(&mut f, b, Some("sk-account-b")).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].preset_id.as_deref(), Some("deepseek")); // 入库 trim
                                                                    // 自我更新(同 id 同 preset)放行。
        let mut a_edit = provider(&list[0].id, "DeepSeek Renamed");
        a_edit.preset_id = Some("deepseek".into());
        upsert(&mut f, a_edit, None).unwrap();
        // 同 preset + 同端点集 + 同(空)key 仍被 base_url 集 + key 闸拦:真·重复。
        let mut f2 = fixture();
        let mut a2 = provider("", "DeepSeek");
        a2.preset_id = Some("deepseek".into());
        upsert(&mut f2, a2, None).unwrap();
        let mut b2 = provider("", "DeepSeek Dup");
        b2.preset_id = Some("deepseek".into());
        let err = upsert(&mut f2, b2, None).unwrap_err();
        assert_eq!(err, "model_provider_duplicate_base_urls");
    }

    /// 「启用切片 base_url 集全同 + key 全同」→ 拒(真·重复);
    /// 双方都无 key 同样拒(keyless == keyless)。
    #[test]
    fn upsert_rejects_same_base_url_set_with_same_key() {
        let mut f = fixture();
        upsert(&mut f, provider("", "Kimi A"), Some("sk-same")).unwrap();
        let err = upsert(&mut f, provider("", "Kimi A Clone"), Some("sk-same")).unwrap_err();
        assert_eq!(err, "model_provider_duplicate_base_urls");
        // 双方都无 key:同集 + 同(空)key,仍拒。
        let mut f2 = fixture();
        upsert(&mut f2, provider("", "Kimi Keyless"), None).unwrap();
        let err = upsert(&mut f2, provider("", "Kimi Keyless 2"), None).unwrap_err();
        assert_eq!(err, "model_provider_duplicate_base_urls");
        // 集**部分**重合不算重复(集合语义:全同才拒)。
        let mut f3 = fixture();
        upsert(&mut f3, provider("", "Kimi A"), None).unwrap();
        let mut partial = provider("", "Partial");
        // 与第一条共享 openai base_url,但 anthropic 不同 → 集不同 → 放行。
        partial.anthropic = Some(ep2("https://api.other.com/a"));
        upsert(&mut f3, partial, None).expect("集部分重合必须放行");
    }

    /// 同 base_url 集、**不同 key**(同供应商不同账号)→ 放行;两条的
    /// key 各自进 keychain、互不覆盖。
    #[test]
    fn upsert_allows_same_base_url_set_with_different_key() {
        let mut f = fixture();
        let mut a = provider("", "Kimi Account A");
        a.chat = Some(chat_ep2());
        upsert(&mut f, a, Some("sk-account-a")).unwrap();
        let mut b = provider("", "Kimi Account B");
        b.chat = Some(chat_ep2());
        let list = upsert(&mut f, b, Some("sk-account-b")).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(
            f.keys
                .map
                .get(&api_key_name(&list[0].id))
                .map(String::as_str),
            Some("sk-account-a")
        );
        assert_eq!(
            f.keys
                .map
                .get(&api_key_name(&list[1].id))
                .map(String::as_str),
            Some("sk-account-b")
        );
    }

    /// 放行边界:自我更新(同 id)/ 停用切片不参与集(保留值以备重新启用)。
    #[test]
    fn upsert_duplicate_check_allows_legitimate_cases() {
        let mut f = fixture();
        let first = upsert(&mut f, provider("", "Kimi"), None).unwrap();
        let id = first[0].id.clone();
        // 自我更新(同 id 同端点)放行。
        upsert(&mut f, provider(&id, "Kimi Renamed"), None).unwrap();
        // 不同 base_url 集放行。
        let mut e = provider("", "Kimi Other Host");
        e.anthropic = Some(ep2("https://api.moonshot.cn/anthropic"));
        e.openai = Some(ep2("https://api.moonshot.cn/v1"));
        upsert(&mut f, e, None).unwrap();
        // 停用切片不计入集:本条只有停用的 openai(值与第一条相同)+
        // 启用 anthropic 换独立端点 → 集不同,放行。
        let mut e = provider("", "Disabled Dup");
        e.anthropic = Some(ep2("https://api.other.com/a"));
        e.openai = Some(ProviderEndpointV2 {
            enabled: false,
            ..ep2("https://api.kimi.com/coding/v1")
        });
        let list = upsert(&mut f, e, None).unwrap();
        assert_eq!(list.len(), 3);
    }

    /// A 类旁路:事后「只改 key」把另一条拉平成同集同 key,同样被拦 ——
    /// 查重比对的是**写入生效后**的 key,不是只比 api_key 参数。
    #[test]
    fn upsert_rejects_key_change_that_would_collide() {
        let mut f = fixture();
        upsert(&mut f, provider("", "Kimi A"), Some("sk-account-a")).unwrap();
        // upsert 返回全量(插入序):B 是第二条。
        let list = upsert(&mut f, provider("", "Kimi B"), Some("sk-account-b")).unwrap();
        let id_b = list[1].id.clone();
        // 改 B 的 key 为 A 的 key(端点不动)→ 拒绝,库与 keychain 都不变。
        let err = upsert(&mut f, provider(&id_b, "Kimi B"), Some("sk-account-a")).unwrap_err();
        assert_eq!(err, "model_provider_duplicate_base_urls");
        assert_eq!(
            f.keys.map.get(&api_key_name(&id_b)).map(String::as_str),
            Some("sk-account-b"),
            "被拒的 key 写入不得生效"
        );
    }

    /// fail-closed:有 base_url 集碰撞而对方(或自身现状)key 读不出 →
    /// 拒绝,sentinel 不带 key 本体;无碰撞时一次 keychain 读都没有
    /// (fail_get 下无碰撞 upsert 照常成功)。
    #[test]
    fn upsert_duplicate_check_fail_closed_on_keychain_read_error() {
        let mut f = fixture();
        // 两个账号共存(同集不同 key)。
        let list = upsert(&mut f, provider("", "Kimi A"), Some("sk-account-a")).unwrap();
        let id_a = list[0].id.clone();
        upsert(&mut f, provider("", "Kimi B"), Some("sk-account-b")).unwrap();
        // 无集碰撞:fail_get 不影响(新 provider 换一套端点,且不传 key)。
        f.keys.fail_get = true;
        let mut ok = provider("", "Other");
        ok.anthropic = Some(ep2("https://api.other.com/a"));
        ok.openai = Some(ep2("https://api.other.com/v1"));
        upsert(&mut f, ok, None).expect("无碰撞不读 keychain");
        // 有碰撞(与 A/B 同集)、传了新 key:读对方 key 失败 → fail-closed。
        let err = upsert(&mut f, provider("", "Kimi C"), Some("sk-account-c")).unwrap_err();
        assert_eq!(err, "model_provider_key_unverifiable");
        // 自我更新不传 key(有效 key 要读自身现状)→ 同闸 fail-closed。
        let err = upsert(&mut f, provider(&id_a, "Kimi A Renamed"), None).unwrap_err();
        assert_eq!(err, "model_provider_key_unverifiable");
        // sentinel 是给前端的契约,底层 keyring 根因必须同时以 warn 级 note
        // 带出(经 mutate 编排层捕获)。
        let (notes, result) = mutate!(
            &mut f,
            LibraryOp::Upsert {
                edit: ModelProviderEdit::Create,
                provider: Box::new(provider("", "Kimi D")),
                api_key: Some("sk-account-d".into()),
                clear_api_key: false,
            },
        );
        assert_eq!(result.unwrap_err(), "model_provider_key_unverifiable");
        assert!(
            notes.iter().any(|n| n.contains("warn")
                && n.contains("model_provider_key_unverifiable")
                && n.contains("read keychain key failed")),
            "notes: {notes:?}"
        );
    }

    /// 自我更新不传 key(api_key=None 保留现状)+ 端点集与另一条碰撞、
    /// 但现状 key 与对方不同 → 放行(有效 key 取自 keychain 现状)。
    #[test]
    fn upsert_self_update_keeps_existing_key_for_dup_check() {
        let mut f = fixture();
        let list = upsert(&mut f, provider("", "Kimi A"), Some("sk-account-a")).unwrap();
        upsert(&mut f, provider("", "Kimi B"), Some("sk-account-b")).unwrap();
        let id_a = list[0].id.clone();
        // 不传 key 的自我更新:有效 key = keychain 现状 sk-account-a ≠ b → 放行。
        upsert(&mut f, provider(&id_a, "Kimi A Renamed"), None).unwrap();
    }

    /// 查重按 **trim 后**的值比较:盘上手改的 provider 带首尾空白,新
    /// upsert 的 trim 后值与它相同也要拒(规范化只 trim 新 provider,
    /// 够不到盘上存量)。
    #[test]
    fn upsert_duplicate_check_trims_stored_values() {
        let mut f = fixture();
        std::fs::write(
            &f.store,
            r#"{"version":2,"providers":[{"id":"p_ab12cd34","name":"Hand","anthropic":{"base_url":" https://api.kimi.com/coding "},"openai":{"base_url":" https://api.kimi.com/coding/v1 "},"models":[{"id":"m"}]}]}"#,
        )
        .unwrap();
        let err = upsert(&mut f, provider("", "Kimi"), None).unwrap_err();
        assert_eq!(err, "model_provider_duplicate_base_urls");
        // 对照:集不同(只撞一个切片)放行 —— 集合语义是「全同才拒」。
        let mut p = provider("", "Kimi Partial");
        p.anthropic = Some(ep2("https://api.other.com/a"));
        upsert(&mut f, p, None).expect("集部分重合必须放行");
    }

    // —— providers 逐条容错(entries 逐条容错的 v2 平移)——

    /// 一条坏 provider(手改删掉 `name`)不再拖垮整库:list 返回好 provider、
    /// upsert / delete 照常、写盘后坏 provider **逐字保留**(挪到数组尾部),
    /// 且编排产生一条 warn 级记录(event = model_providers_ignored)。
    #[test]
    fn corrupt_provider_is_skipped_preserved_and_never_blocks_crud() {
        let mut f = fixture();
        // 先落一条好 provider,再把一条坏 provider 手工塞进 providers 数组。
        upsert(&mut f, provider("", "Good A"), None).unwrap();
        let bad_raw: serde_json::Value =
            serde_json::from_str(r#"{"id":"p_deadbeef","openai":{"base_url":"https://bad"}}"#)
                .unwrap();
        let mut disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&f.store).unwrap()).unwrap();
        disk["providers"]
            .as_array_mut()
            .unwrap()
            .push(bad_raw.clone());
        std::fs::write(&f.store, serde_json::to_string_pretty(&disk).unwrap()).unwrap();

        // list 只返回好 provider;warn 里按 id 指认坏 provider。
        let list = list(&mut f).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Good A");
        let store = load_library(&f.store).unwrap();
        let warn = providers_shape_warning(&store).expect("坏 provider 必须产生 warn");
        assert!(warn.contains("p_deadbeef"), "got: {warn}");

        // 编排(List op)把坏 provider 记成 warn 级 note,命令本身成功。
        let (notes, result) = mutate!(&mut f, LibraryOp::List);
        assert!(result.is_ok(), "got: {result:?}");
        assert!(
            notes.iter().any(|n| n.contains("model_providers_ignored")),
            "notes: {notes:?}"
        );

        // upsert 成功(好 provider 增至 2 条),坏 provider 不被查重干扰。
        let mut b = provider("", "Good B");
        b.anthropic = Some(ep2("https://api.b.com/a"));
        b.openai = Some(ep2("https://api.b.com/v1"));
        let list = upsert(&mut f, b, None).unwrap();
        assert_eq!(list.len(), 2);
        // delete 在坏 provider 在场时仍可用(UI 内修复路径)。
        let good_a_id = list[0].id.clone();
        let list = delete(&mut f, &good_a_id).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Good B");
        // 写盘后坏 provider 逐字保留(挪到数组尾部,内容一个字节不变)。
        let disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&f.store).unwrap()).unwrap();
        let items = disk["providers"].as_array().unwrap();
        assert_eq!(items.len(), 2, "好 provider B + 坏 provider 原文: {disk}");
        assert_eq!(items[1], bad_raw, "坏 provider 必须逐字保留: {disk}");
        // providers_of 仍只读出好 provider。
        let store = load_library(&f.store).unwrap();
        let providers = providers_of(&store).unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].name, "Good B");
    }

    /// 坏 provider 无 id 可解析时 warn 按下标指认;providers 键整体非数组
    /// 仍是硬错误(见 corrupt_providers_key_errors_instead_of_wiping)。
    #[test]
    fn providers_shape_warning_falls_back_to_index_without_id() {
        let store =
            obj(r#"{"version":2,"providers":[{"name":"ok","models":[{"id":"m"}]},{"openai":{}}]}"#);
        let warn = providers_shape_warning(&store).expect("坏 provider 必须产生 warn");
        assert!(warn.contains("#1"), "got: {warn}");
        let healthy = obj(r#"{"version":2,"providers":[]}"#);
        assert!(providers_shape_warning(&healthy).is_none());
        let no_key = obj(r#"{"version":2}"#);
        assert!(providers_shape_warning(&no_key).is_none());
        // v1 的 entries 形状警告函数保持原语义(v1 fallback 分支仍消费它)。
        let v1 = obj(
            r#"{"version":1,"entries":[{"name":"ok","chat":{"base_url":"https://a","model":"m","thinking":"auto"}},{"openai":{}}]}"#,
        );
        let warn = entries_shape_warning(&v1).expect("坏条目必须产生 warn");
        assert!(warn.contains("#1"), "got: {warn}");
    }

    /// 发版 review R1 的 v2 平移:坏 provider(读不进 ModelProvider)
    /// **正被绑定**时,悬空收敛不得把它当「不在库」un-apply + 清绑定 ——
    /// 用户修好 JSON 后 provider 回来,绑定与 kaya 托管配置必须还在;
    /// 跳过 + warn 留痕。
    #[test]
    fn corrupt_provider_binding_is_kept_not_reconciled_nor_unapplied() {
        let mut f = fixture();
        orchestration_home(&f);
        apply_for(&f, "kimi-code", KIMI_BASE, "sk-live", "kimi-for-coding");
        // 库里一条坏 provider(缺 name → 读不进 ModelProvider),绑定指向它。
        std::fs::write(
            &f.store,
            r#"{"version":2,"providers":[{"id":"p_badc0de1","openai":{"base_url":"https://bad"}}],"bindings":{"kimi-code":{"provider_id":"p_badc0de1","model_id":"bm","via_gateway":true}}}"#,
        )
        .unwrap();

        let (notes, result) = mutate!(&mut f, LibraryOp::List);
        assert!(result.is_ok(), "got: {result:?}");
        // 绑定保留(reconcile 跳过),配置不被 un-apply。
        assert_eq!(
            store_bindings(&f, "kimi-code").as_deref(),
            Some("p_badc0de1"),
            "绑定必须保留"
        );
        let text = agent_config_text(&f, "kimi-code");
        assert!(text.contains("kaya-switch"), "配置不得被 un-apply: {text}");
        assert!(text.contains("sk-live"));
        assert!(
            notes
                .iter()
                .any(|n| n.contains("agent_binding_reconcile_skipped_corrupt_entry")),
            "跳过必须 warn 留痕, notes: {notes:?}"
        );
        assert!(
            !notes.iter().any(|n| n.contains("agent_binding_reconciled")),
            "不得出现悬空收敛记录, notes: {notes:?}"
        );

        // 对照:绑定指向**真不存在**的 provider(id 不在任何坏/好 provider
        // 里)仍照常悬空收敛 —— 守卫只护「读得出 id 的坏 provider」。
        std::fs::write(
            &f.store,
            r#"{"version":2,"providers":[],"bindings":{"kimi-code":{"provider_id":"p_deadbeef","model_id":"m","via_gateway":true}}}"#,
        )
        .unwrap();
        let (_, result) = mutate!(&mut f, LibraryOp::List);
        assert!(result.is_ok());
        assert_eq!(store_bindings(&f, "kimi-code"), None, "真悬空仍要清");
        let text = agent_config_text(&f, "kimi-code");
        assert!(!text.contains("kaya-switch"), "真悬空仍要 un-apply: {text}");
    }

    /// 2026-10-16(Task 8 review 移交项 a,强制测试锁):**legacy 载体绑定**
    ///(装 `m_` id 的老 binding)的迁移归宿 provider 被手改坏(JSON 读不进
    /// ModelProvider)时,绝不能按悬空处理 —— `corrupt_provider_ids` 必须
    /// 同时收坏 provider 的 `legacy_entry_id`,否则 legacy 绑定的
    /// `m_` id 匹配不上守卫,会被误 un-apply + 清绑定(用户修好 JSON 也
    /// 接不回来)。
    #[test]
    fn legacy_carrier_binding_to_corrupt_provider_is_kept() {
        let mut f = fixture();
        orchestration_home(&f);
        apply_for(&f, "kimi-code", KIMI_BASE, "sk-live", "kimi-for-coding");
        // 坏 provider(缺 name → 读不进 ModelProvider)带 legacy_entry_id;
        // legacy 载体绑定(裸字符串老形状)指向那个 `m_` id。
        std::fs::write(
            &f.store,
            r#"{"version":2,"providers":[{"id":"p_badc0de2","legacy_entry_id":"m_c0ffee01","openai":{"base_url":"https://bad"}}],"bindings":{"kimi-code":"m_c0ffee01"}}"#,
        )
        .unwrap();

        let (notes, result) = mutate!(&mut f, LibraryOp::List);
        assert!(result.is_ok(), "got: {result:?}");
        // 绑定保留(不判悬空),配置不被 un-apply。
        assert_eq!(
            store_bindings(&f, "kimi-code").as_deref(),
            Some("m_c0ffee01"),
            "legacy 载体绑定必须保留"
        );
        let text = agent_config_text(&f, "kimi-code");
        assert!(text.contains("kaya-switch"), "配置不得被 un-apply: {text}");
        assert!(text.contains("sk-live"));
        assert!(
            notes
                .iter()
                .any(|n| n.contains("agent_binding_reconcile_skipped_corrupt_entry")),
            "跳过必须 warn 留痕, notes: {notes:?}"
        );
        assert!(
            !notes.iter().any(|n| n.contains("agent_binding_reconciled")),
            "不得出现悬空收敛记录, notes: {notes:?}"
        );

        // 对照:坏 provider 修好后(同一 legacy_entry_id、单 openai 模型)
        // legacy 绑定经 `legacy_entry_id` + 唯一服务模型解析,正常收敛
        // (Disabled → Revoke:撤除 kaya 托管配置,绑定保留)。
        std::fs::write(
            &f.store,
            r#"{"version":2,"providers":[{"id":"p_badc0de2","name":"fixed","legacy_entry_id":"m_c0ffee01","openai":{"base_url":"https://api.kimi.com/coding/v1"},"models":[{"id":"kimi-for-coding"}]}],"bindings":{"kimi-code":"m_c0ffee01"}}"#,
        )
        .unwrap();
        let (_notes, result) = mutate!(&mut f, LibraryOp::List);
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(
            store_bindings(&f, "kimi-code").as_deref(),
            Some("m_c0ffee01"),
            "修好后绑定仍在(形状不变,语义收敛)"
        );
    }

    /// 2026-09-18(E53/E52b):`enabled` 缺省 true(旧库文件不带该字段);
    /// true 不落盘,false 落盘并往返。(v1 端点 serde;v2 端点的同款覆盖在
    /// provider_endpoint_wire_shape_and_defaults / Task 4 serde 测试。)
    #[test]
    fn endpoint_enabled_flag_defaults_true_and_skips_serialization() {
        // 旧库文件 / 旧前端不带 enabled → 读成 true。
        let legacy: ProviderEndpoint =
            serde_json::from_str(r#"{"base_url":"https://a","model":"m"}"#).unwrap();
        assert!(legacy.enabled);
        // true 不回写(与 wire 的 chat 跳过同款理由:旧文件零改动)。
        let out = serde_json::to_string(&legacy).unwrap();
        assert!(
            !out.contains("enabled"),
            "enabled=true must be skipped: {out}"
        );
        // false 落盘并往返;chat 切片同口径。
        let off: ProviderEndpoint =
            serde_json::from_str(r#"{"base_url":"https://a","model":"m","enabled":false}"#)
                .unwrap();
        assert!(!off.enabled);
        assert!(serde_json::to_string(&off)
            .unwrap()
            .contains("\"enabled\":false"));
        let chat_off: ChatEndpoint = serde_json::from_str(
            r#"{"base_url":"https://a","model":"m","thinking":"auto","enabled":false}"#,
        )
        .unwrap();
        assert!(!chat_off.enabled);
        let chat_on: ChatEndpoint =
            serde_json::from_str(r#"{"base_url":"https://a","model":"m","thinking":"auto"}"#)
                .unwrap();
        assert!(chat_on.enabled);
        assert!(!serde_json::to_string(&chat_on).unwrap().contains("enabled"));
    }

    /// 2026-10-03 设计修订(vision 三态声明):v1 条目级 serde 部分保留
    /// (迁移读侧消费);upsert 校验平移到 v2 模型级 —— 合法三态收;非法值
    /// Err(与 thinking 同姿态);trim/小写归一;空串归 None(= 未声明)。
    #[test]
    fn vision_serde_roundtrip_and_upsert_validation() {
        // v1 条目 JSON 无 vision 键 → None(= auto);序列化不回写。
        let legacy: ModelEntry = serde_json::from_str(
            r#"{"id":"m_00000001","name":"n","chat":null,"anthropic":null,"openai":null}"#,
        )
        .unwrap();
        assert_eq!(legacy.vision, None);
        assert!(
            !serde_json::to_string(&legacy).unwrap().contains("vision"),
            "vision 缺省不得落盘"
        );
        // "auto" 显式写也跳过序列化(与 None 同形);"on"/"off" 落盘并往返。
        let auto: ModelEntry = serde_json::from_str(
            r#"{"id":"m_00000001","name":"n","chat":null,"anthropic":null,"openai":null,"vision":"auto"}"#,
        )
        .unwrap();
        assert_eq!(auto.vision.as_deref(), Some("auto"));
        assert!(!serde_json::to_string(&auto).unwrap().contains("vision"));
        for v in ["on", "off"] {
            let e: ModelEntry = serde_json::from_str(&format!(
                r#"{{"id":"m_00000001","name":"n","chat":null,"anthropic":null,"openai":null,"vision":"{v}"}}"#
            ))
            .unwrap();
            assert_eq!(e.vision.as_deref(), Some(v));
            assert!(serde_json::to_string(&e)
                .unwrap()
                .contains(&format!("\"vision\":\"{v}\"")));
        }

        // upsert(v2 模型级):合法三态收;非法值 Err;trim/小写归一;空串归 None。
        let mut f = fixture();
        let mut p = provider("", "Kimi");
        p.models[0].vision = Some(" ON ".into());
        let list = upsert(&mut f, p, None).unwrap();
        assert_eq!(list[0].models[0].vision.as_deref(), Some("on"));
        let mut f2 = fixture();
        let mut bad = provider("", "Kimi");
        bad.models[0].vision = Some("maybe".into());
        let err = upsert(&mut f2, bad, None).unwrap_err();
        assert!(err.contains("vision"), "got: {err}");
        let mut f3 = fixture();
        let mut blank = provider("", "Kimi");
        blank.models[0].vision = Some("   ".into());
        let list = upsert(&mut f3, blank, None).unwrap();
        assert_eq!(list[0].models[0].vision, None, "空串 = 未声明(缺省 auto)");
    }

    /// 2026-09-18(E53):停用切片保留字段值(不再被置 null 销毁),完整性
    /// 校验只针对启用切片。
    #[test]
    fn upsert_disabled_endpoint_keeps_values_and_skips_completeness_check() {
        let mut f = fixture();
        // 停用的 openai 切片值完整:照常保存,值原样保留(重新启用即恢复)。
        let mut p = provider("", "Kimi");
        p.openai = Some(ProviderEndpointV2 {
            enabled: false,
            ..ep2("https://api.kimi.com/coding/v1")
        });
        let list = upsert(&mut f, p, None).unwrap();
        let stored = list[0].openai.as_ref().unwrap();
        assert!(!stored.enabled);
        assert_eq!(stored.base_url, "https://api.kimi.com/coding/v1");
        // 落盘 JSON 带 enabled:false(重新启用要靠它恢复原值)。
        let disk = std::fs::read_to_string(&f.store).unwrap();
        assert!(disk.contains("\"enabled\": false"), "got: {disk}");

        // 停用的 chat 切片允许字段为空(半填就停用的场景不该挡保存)。
        let mut p2 = provider("", "Mix");
        p2.anthropic = Some(ep2("https://api.mix.com/anthropic"));
        p2.openai = Some(ep2("https://api.mix.com/v1"));
        p2.chat = Some(ChatEndpointV2 {
            base_url: " ".into(),
            enabled: false,
            ..chat_ep2()
        });
        let list = upsert(&mut f, p2, None).unwrap();
        let chat = list[1].chat.as_ref().unwrap();
        assert!(!chat.enabled);
        assert!(chat.base_url.is_empty());
    }

    #[test]
    fn upsert_api_key_goes_to_keystore_never_disk() {
        // 安全不变量:api_key 写 keychain(llm_api_key_<p_id>),绝不落入
        // 返回值/落盘 JSON —— ModelProvider 结构上就没有 key 字段。
        let mut f = fixture();
        let list = upsert(&mut f, provider("", "Kimi"), Some("sk-secret-1")).unwrap();
        let id = list[0].id.clone();
        assert!(
            id.starts_with("p_"),
            "key 必须落在 p_ 键名下: {:?}",
            f.keys.map.keys()
        );
        assert_eq!(
            f.keys.map.get(&api_key_name(&id)).map(String::as_str),
            Some("sk-secret-1")
        );
        let returned = serde_json::to_string(&list).unwrap();
        assert!(!returned.contains("sk-secret-1"));
        assert!(!returned.contains("api_key"));
        let disk = std::fs::read_to_string(&f.store).unwrap();
        assert!(!disk.contains("sk-secret-1"));
        assert!(!disk.contains("api_key"));
        // 更新 provider 时换新 key;空串 api_key = 不动 keychain。
        let edited = provider(&id, "Kimi");
        upsert(&mut f, edited, Some("sk-secret-2")).unwrap();
        assert_eq!(
            f.keys.map.get(&api_key_name(&id)).map(String::as_str),
            Some("sk-secret-2")
        );
        let edited = provider(&id, "Kimi");
        upsert(&mut f, edited, Some("   ")).unwrap();
        assert_eq!(
            f.keys.map.get(&api_key_name(&id)).map(String::as_str),
            Some("sk-secret-2"),
            "空白 api_key 不应覆盖已有 key"
        );
    }

    #[test]
    fn upsert_keystore_failure_aborts_without_persist() {
        let mut f = fixture();
        f.keys.fail = true;
        assert!(upsert(&mut f, provider("", "Kimi"), Some("sk-1")).is_err());
        assert!(!f.store.exists(), "keychain 写失败不得落盘 provider");
        // 不带 key 的 upsert 不碰 keychain,正常成功。
        f.keys.fail = true;
        assert!(upsert(&mut f, provider("", "Kimi"), None).is_ok());
    }

    #[test]
    fn credential_pending_write_failure_never_changes_key() {
        let mut f = fixture();
        let current = upsert(&mut f, provider("p_abcd1234", "Original"), Some("key-a"))
            .unwrap()
            .remove(0);
        let before = std::fs::read(&f.store).unwrap();
        std::fs::create_dir(f.store.with_extension("kaya-tmp")).unwrap();
        let mut next = current.clone();
        next.openai.as_mut().unwrap().base_url = "https://new.example/v1".into();
        assert!(upsert(&mut f, next, Some("key-b")).is_err());
        assert_eq!(std::fs::read(&f.store).unwrap(), before);
        assert_eq!(
            f.keys.get(&api_key_name(&current.id)).unwrap().as_deref(),
            Some("key-a")
        );
    }

    #[test]
    fn credential_commit_failure_stays_blocked_after_reload_until_explicit_retry() {
        for rollback_fails in [false, true] {
            let mut f = fixture();
            let current = upsert(&mut f, provider("p_abcd1234", "Original"), Some("key-a"))
                .unwrap()
                .remove(0);
            let mut next = current.clone();
            next.openai.as_mut().unwrap().base_url = "https://new.example/v1".into();
            f.keys.block_store_after_set = Some(f.store.with_extension("kaya-tmp"));
            if rollback_fails {
                f.keys.fail_set_from = Some(f.keys.set_calls + 2);
            }
            assert!(upsert(&mut f, next.clone(), Some("key-b")).is_err());
            assert_eq!(read_providers(&f.store).unwrap()[0].openai, current.openai);
            assert_eq!(
                f.keys.get(&api_key_name(&current.id)).unwrap().as_deref(),
                Some(if rollback_fails { "key-b" } else { "key-a" })
            );
            // 重新从磁盘构造读取路径,不能仅靠内存 guard。
            let mut read_called = false;
            let rejected = read_credential_for_provider_id(&f.store, &current.id, |_| {
                read_called = true;
                f.keys.get(&api_key_name(&current.id))
            });
            assert!(rejected
                .unwrap_err()
                .starts_with("model_provider_credential_update_incomplete:"));
            assert!(!read_called);
            std::fs::remove_dir(f.store.with_extension("kaya-tmp")).unwrap();
            f.keys.fail_set_from = None;
            assert!(
                upsert(&mut f, current.clone(), None).is_err(),
                "普通元数据保存不得洗掉标记"
            );
            let saved = if rollback_fails {
                upsert_clearing(&mut f, next, None).unwrap().remove(0)
            } else {
                upsert(&mut f, next, Some("key-b")).unwrap().remove(0)
            };
            assert!(!credential_pending(
                &load_library(&f.store).unwrap(),
                &saved.id
            ));
            assert_eq!(
                read_credential_for_current_provider(&f.store, &saved, || {
                    f.keys.get(&api_key_name(&saved.id))
                })
                .unwrap()
                .as_deref(),
                if rollback_fails { None } else { Some("key-b") }
            );
        }
    }

    #[test]
    fn credential_key_error_after_side_effect_rolls_back_before_unblocking() {
        struct PartialWrite {
            value: Option<String>,
            fail_next: bool,
        }
        impl KeyStore for PartialWrite {
            fn get(&self, _: &str) -> Result<Option<String>, String> {
                Ok(self.value.clone())
            }
            fn set(&mut self, _: &str, value: &str) -> Result<(), String> {
                self.value = Some(value.into());
                if std::mem::take(&mut self.fail_next) {
                    Err("partial write".into())
                } else {
                    Ok(())
                }
            }
            fn delete(&mut self, _: &str) -> Result<(), String> {
                self.value = None;
                if std::mem::take(&mut self.fail_next) {
                    Err("partial delete".into())
                } else {
                    Ok(())
                }
            }
        }
        for clear in [false, true] {
            let mut f = fixture();
            let current = upsert(&mut f, provider("p_abcd1234", "Original"), Some("key-a"))
                .unwrap()
                .remove(0);
            let before = std::fs::read(&f.store).unwrap();
            let mut keys = PartialWrite {
                value: Some("key-a".into()),
                fail_next: true,
            };
            let mut next = current.clone();
            next.openai.as_mut().unwrap().base_url = "https://new.example/v1".into();
            next.models.clear();
            let edit = fixture_edit(&f, &next.id);
            let _guard = STORE_LOCK.lock();
            assert!(upsert_provider_locked(
                &f.store,
                next,
                if clear { None } else { Some("key-b".into()) },
                clear,
                &edit,
                &mut keys,
                &mut Vec::new()
            )
            .is_err());
            assert_eq!(keys.value.as_deref(), Some("key-a"));
            assert_eq!(std::fs::read(&f.store).unwrap(), before);
        }
    }

    #[test]
    fn delete_removes_provider_and_keystore_key() {
        let mut f = fixture();
        let list = upsert(&mut f, provider("", "Kimi"), Some("sk-1")).unwrap();
        let id = list[0].id.clone();
        assert!(delete(&mut f, &id).unwrap().is_empty());
        assert!(
            !f.keys.map.contains_key(&api_key_name(&id)),
            "删除 provider 必须连带删 keychain key"
        );
        // 未知 id 报错;不存在的 keychain key 幂等(不报错)。
        assert!(delete(&mut f, &id).is_err());
    }

    #[test]
    fn stale_delete_keeps_orphan_keychain_key() {
        // PR #203(2026-11-23):版本冲突 / not-found 的陈旧删除必须不碰任何
        // 凭据 —— 旧实现注释曾声称「not-found 分支也要尽力清掉孤儿 key」,
        // 与实际断言(保留孤儿 key)矛盾。已保存供应商的删除只在库内凭据
        // 与 provider 同事务回收(Rust 侧正常路径);库里没有这条时删除命令
        // 整体拒绝、keychain 原样,绝不借过期/并发删除回收无从属凭据
        // (无从属残留是后续卫生项,不由删除路径顺手清理)。
        let mut f = fixture();
        let orphan = api_key_name("p_deadbeef");
        f.keys.map.insert(orphan.clone(), "sk-orphan".into());
        assert!(
            delete(&mut f, "p_deadbeef").is_err(),
            "库里没有这条 → not-found"
        );
        assert!(
            f.keys.map.contains_key(&orphan),
            "冲突/过期删除必须不碰任何凭据"
        );
    }

    #[test]
    fn delete_survives_keychain_delete_failure() {
        // provider 此刻已经从库文件消失,再报错会让前端停在「列表里还有」的
        // 悬空态,要等下一次重读才自愈。
        let mut f = fixture();
        let created = upsert(&mut f, provider("", "Kimi"), Some("sk-1")).unwrap();
        let id = created[0].id.clone();
        f.keys.fail_delete = true;
        let left = delete(&mut f, &id).expect("keychain 删除失败不得让删除命令失败");
        assert!(left.is_empty());
        assert!(list(&mut f).unwrap().is_empty(), "库里必须已经删掉");
    }

    // ── legacy agent-providers 导入(migrate_note 单步驱动;读回的是 v1
    //    条目形态 —— 漏斗同临界区内的 v1→v2 转换由 migrate_v2_* 矩阵覆盖)──

    #[test]
    fn v2_legacy_imports_renames_and_never_repeats() {
        let mut f = fixture();
        std::fs::write(
            &f.legacy,
            r#"{"version":2,"providers":[
              {"id":"p1","name":"Kimi Coding","api_key":"sk-kimi",
               "anthropic":{"base_url":"https://api.kimi.com/coding","model":"kimi-for-coding"},
               "openai":{"base_url":"https://api.kimi.com/coding/v1","model":"kimi-for-coding"}},
              {"id":"p2","name":"OAuth 官方","api_key":"",
               "anthropic":null,
               "openai":{"base_url":"https://api.deepseek.com/v1","model":"deepseek-chat"}}
            ]}"#,
        )
        .unwrap();
        let (entries, _note) = legacy_import(&mut f);
        assert_eq!(entries.len(), 2);
        let kimi = entries.iter().find(|e| e.name == "Kimi Coding").unwrap();
        assert!(is_valid_entry_id(&kimi.id), "迁移条目换新 m_ id");
        assert!(kimi.chat.is_none(), "导入的 entry chat 恒为 None");
        assert_eq!(
            kimi.anthropic.as_ref().unwrap().base_url,
            "https://api.kimi.com/coding"
        );
        assert_eq!(kimi.openai.as_ref().unwrap().model, "kimi-for-coding");
        // api_key 非空 → keychain;空 → 不写。
        assert_eq!(
            f.keys.map.get(&api_key_name(&kimi.id)).map(String::as_str),
            Some("sk-kimi")
        );
        let oauth = entries.iter().find(|e| e.name == "OAuth 官方").unwrap();
        assert!(!f.keys.map.contains_key(&api_key_name(&oauth.id)));
        assert_eq!(f.keys.map.len(), 1);
        // 落盘 JSON 无 key 材料
        let disk = std::fs::read_to_string(&f.store).unwrap();
        assert!(!disk.contains("sk-kimi"));
        assert!(!disk.contains("api_key"));
        let v: serde_json::Value = serde_json::from_str(&disk).unwrap();
        assert_eq!(v["version"], 1);
        // 原文件改名,内容保留
        let migrated = f.legacy.with_extension("json.migrated");
        assert!(!f.legacy.exists());
        assert!(migrated.exists());
        assert!(std::fs::read_to_string(&migrated)
            .unwrap()
            .contains("sk-kimi"));
        // 重复导入不发生(legacy 已改名 → 无触发源),id 稳定。
        let (again, _) = legacy_import(&mut f);
        assert_eq!(again, entries);
        assert_eq!(f.keys.map.len(), 1);
    }

    #[test]
    fn v1_buckets_import_and_merge_cross_bucket() {
        // v1 分桶:claude-code 与 kimi-code 桶同三元组 → 合并双端点;
        // opencode 桶独立一条;跨桶合并后只上收一次 key。
        let mut f = fixture();
        std::fs::write(
            &f.legacy,
            r#"{
              "claude-code": [{"id":"a1","name":"Kimi","base_url":"https://api.kimi.com/coding","model":"kimi-for-coding","api_key":"sk-1"}],
              "kimi-code":   [{"id":"b2","name":"Kimi 别名","base_url":"https://api.kimi.com/coding","model":"kimi-for-coding","api_key":"sk-1"}],
              "opencode":    [{"id":"c3","name":"DeepSeek","base_url":"https://api.deepseek.com/v1","model":"deepseek-chat","api_key":"sk-2"}],
              "future-key": 1
            }"#,
        )
        .unwrap();
        let (list, _) = legacy_import(&mut f);
        assert_eq!(list.len(), 2, "合并后应剩 2 条: {list:?}");
        let kimi = list
            .iter()
            .find(|e| e.anthropic.is_some() && e.openai.is_some())
            .unwrap();
        assert_eq!(kimi.name, "Kimi", "name 取先见者(claude-code 桶)");
        assert_eq!(
            kimi.anthropic.as_ref().unwrap().base_url,
            "https://api.kimi.com/coding"
        );
        assert_eq!(
            kimi.openai.as_ref().unwrap().base_url,
            "https://api.kimi.com/coding"
        );
        assert_eq!(
            f.keys.map.get(&api_key_name(&kimi.id)).map(String::as_str),
            Some("sk-1")
        );
        let ds = list.iter().find(|e| e.name == "DeepSeek").unwrap();
        assert!(ds.anthropic.is_none());
        assert_eq!(f.keys.map.len(), 2);
        assert!(!f.legacy.exists());
        assert!(f.legacy.with_extension("json.migrated").exists());
    }

    #[test]
    fn v1_buckets_with_explicit_version_one_are_imported() {
        // 2026-09-10 评审 R11:带 `version: 1` 的桶形状文件也必须迁移 ——
        // 原 agent_providers::load_store 的 `_ => {}` 就是这么处理的,早先
        // 新实现写成 `Some(v) => Err` 会把这类文件永久拒掉。
        let mut f = fixture();
        std::fs::write(
            &f.legacy,
            r#"{"version":1,
              "kimi-code":[{"id":"b2","name":"Kimi","base_url":"https://api.kimi.com/coding","model":"kimi-for-coding","api_key":"sk-1"}]}"#,
        )
        .unwrap();
        let (entries, note) = legacy_import(&mut f);
        assert_eq!(entries.len(), 1, "got: {entries:?}");
        assert_eq!(entries[0].name, "Kimi");
        assert_eq!(entries[0].openai.as_ref().unwrap().model, "kimi-for-coding");
        assert_eq!(note.map(|n| n.level), Some("info"));
        assert!(!f.legacy.exists());
        // 对照组:version 3 仍然拒(更新版本写的文件,当 v1 处理会清库)。
        let mut f2 = fixture();
        std::fs::write(&f2.legacy, r#"{"version":3,"providers":[]}"#).unwrap();
        let (entries, note) = legacy_import(&mut f2);
        assert!(entries.is_empty());
        assert_eq!(note.map(|n| n.level), Some("error"));
        assert!(f2.legacy.exists());
    }

    #[test]
    fn legacy_file_reappearing_after_import_is_not_imported_again() {
        // 评审 R11:persist 成功但 rename 失败(或用户把 .migrated 拷回原名)
        // 时,下一次调用绝不能按同一批 provider 再生成一批新 id 的重复条目。
        let mut f = fixture();
        let raw = r#"{"version":2,"providers":[{"id":"p1","name":"Kimi","api_key":"sk-1","anthropic":null,"openai":{"base_url":"https://b/v1","model":"m"}}]}"#;
        std::fs::write(&f.legacy, raw).unwrap();
        let (first, _) = legacy_import(&mut f);
        assert_eq!(first.len(), 1);
        assert_eq!(f.keys.map.len(), 1);
        let backup = std::fs::read_to_string(f.legacy.with_extension("json.migrated")).unwrap();
        // 模拟 rename 失败:原文件还在(内容与 .migrated 相同)。
        std::fs::write(&f.legacy, &backup).unwrap();
        let (second, note) = legacy_import(&mut f);
        assert_eq!(second, first, "不得重复导入出重复条目");
        assert_eq!(f.keys.map.len(), 1, "不得重复写 keychain");
        assert!(note.is_none(), "补 rename 不算一次新迁移");
        assert!(!f.legacy.exists(), "补 rename 应把原文件挪走");
    }

    #[test]
    fn migrated_target_overwritten_if_exists() {
        // 同名 .migrated 已存在(重复迁移过/手工残留)→ 覆盖,不报错。
        let mut f = fixture();
        let migrated = f.legacy.with_extension("json.migrated");
        std::fs::write(&migrated, "old backup").unwrap();
        std::fs::write(
            &f.legacy,
            r#"{"version":2,"providers":[{"id":"p1","name":"K","api_key":"","anthropic":null,"openai":{"base_url":"https://b/v1","model":"m"}}]}"#,
        )
        .unwrap();
        let (list, _) = legacy_import(&mut f);
        assert_eq!(list.len(), 1);
        assert!(std::fs::read_to_string(&migrated)
            .unwrap()
            .contains("providers"));
    }

    #[test]
    fn migration_failure_leaves_legacy_untouched_and_returns_empty() {
        // 迁移任一步失败(这里用 keychain 写失败):不动原文件、不落库、
        // 本次按空库返回,并给出 error note(命令层记 app_log)。
        let mut f = fixture();
        let original = r#"{"version":2,"providers":[{"id":"p1","name":"K","api_key":"sk-1","anthropic":null,"openai":{"base_url":"https://b/v1","model":"m"}}]}"#;
        std::fs::write(&f.legacy, original).unwrap();
        f.keys.fail = true;
        let (entries, note) = legacy_import(&mut f);
        assert!(entries.is_empty());
        let note = note.expect("迁移失败必须给出 note");
        assert_eq!(note.level, "error");
        assert!(
            note.message.contains("migration failed"),
            "got: {}",
            note.message
        );
        assert_eq!(std::fs::read_to_string(&f.legacy).unwrap(), original);
        assert!(!f.legacy.with_extension("json.migrated").exists());
        assert!(!f.store.exists(), "迁移失败不得落库文件");
        // keychain 恢复后下次导入自动重试并成功。
        f.keys.fail = false;
        let (list, _) = legacy_import(&mut f);
        assert_eq!(list.len(), 1);
        assert!(!f.legacy.exists());
    }

    #[test]
    fn migration_failure_rolls_back_keys_written_so_far() {
        // 迁移中途失败(第 2 条 key 写失败):库不落盘、原文件不动,已写入的
        // 第 1 条 key 也要撤回 —— 重试会铸一批新 m_ id,不撤回就成孤儿。
        let mut f = fixture();
        std::fs::write(
            &f.legacy,
            r#"{"version":2,"providers":[
                {"id":"p1","name":"A","api_key":"sk-1","anthropic":null,"openai":{"base_url":"https://a/v1","model":"m"}},
                {"id":"p2","name":"B","api_key":"sk-2","anthropic":null,"openai":{"base_url":"https://b/v1","model":"m"}}]}"#,
        )
        .unwrap();
        f.keys.fail_set_from = Some(2);
        let (entries, note) = legacy_import(&mut f);
        assert!(entries.is_empty());
        assert_eq!(note.map(|n| n.level), Some("error"));
        assert!(
            f.keys.map.is_empty(),
            "已写入的 key 必须撤回: {:?}",
            f.keys.map
        );
        assert!(!f.store.exists(), "迁移失败不得落库文件");
        // 恢复后重试成功,只留下这一次写入的两个 key(没有旧 id 的残留)。
        f.keys.fail_set_from = None;
        assert_eq!(legacy_import(&mut f).0.len(), 2);
        assert_eq!(f.keys.map.len(), 2);
    }

    #[test]
    fn corrupt_legacy_json_fails_migration_safely() {
        // 损坏 JSON / 高版本 / 无 version 无桶带 providers 键:全部报
        // error note、原文件逐字节不动、按空库返回。
        for original in [
            "not json at all",
            r#"{"version":3,"providers":[]}"#,
            r#"{"providers":[{"id":"x"}]}"#,
            r#"{"version":2,"providers":"not-an-array"}"#,
        ] {
            let mut f = fixture();
            std::fs::write(&f.legacy, original).unwrap();
            let (entries, note) = legacy_import(&mut f);
            assert!(entries.is_empty(), "input: {original}");
            assert_eq!(
                note.as_ref().map(|n| n.level),
                Some("error"),
                "input: {original}"
            );
            assert_eq!(
                std::fs::read_to_string(&f.legacy).unwrap(),
                original,
                "原文件不得被改动: {original}"
            );
            assert!(!f.store.exists(), "input: {original}");
        }
    }

    #[test]
    fn migration_success_emits_info_note() {
        let mut f = fixture();
        std::fs::write(
            &f.legacy,
            r#"{"version":2,"providers":[{"id":"p1","name":"K","api_key":"","anthropic":null,"openai":{"base_url":"https://b/v1","model":"m"}}]}"#,
        )
        .unwrap();
        let (entries, note) = legacy_import(&mut f);
        assert_eq!(entries.len(), 1);
        let note = note.expect("迁移成功应给出 info note");
        assert_eq!(note.level, "info");
        assert!(note.message.contains("imported 1"), "got: {}", note.message);
        // 无 legacy 时无 note。
        let (_, note2) = legacy_import(&mut f);
        assert!(note2.is_none());
    }

    /// 迁移漏斗同守三元组(2026-10-12 多账号):legacy 文件里同协议同端点
    /// 同 key 的重复 provider 只导入第一条;同端点不同 key 的多账号照常
    /// 各成条目。
    #[test]
    fn migration_dedupes_exact_triple_but_keeps_distinct_accounts() {
        let mut f = fixture();
        // 必须用 v2 providers 形态:v1 分桶在 load_legacy_providers 阶段就会
        // 把 (base_url, model, api_key) 全同的条目合并成双端点,走不到
        // import_providers 的三元组判重(2026-10-12 review round-1 修正)。
        std::fs::write(
            &f.legacy,
            r#"{"version":2,"providers":[
                {"id":"k1","name":"Kimi A","api_key":"sk-dup","openai":{"base_url":"https://api.kimi.com/coding/v1","model":"kimi-for-coding"}},
                {"id":"k2","name":"Kimi A Clone","api_key":"sk-dup","openai":{"base_url":"https://api.kimi.com/coding/v1","model":"kimi-for-coding"}},
                {"id":"k3","name":"Kimi B","api_key":"sk-other","openai":{"base_url":"https://api.kimi.com/coding/v1","model":"kimi-for-coding"}}
            ]}"#,
        )
        .unwrap();
        let (entries, note) = legacy_import(&mut f);
        assert_eq!(entries.len(), 2, "完全重复的第二条被跳过,不同账号保留");
        assert!(entries.iter().any(|e| e.name == "Kimi A"));
        assert!(entries.iter().any(|e| e.name == "Kimi B"));
        // 用户可见的迁移消息带跳过计数。
        let note = note.expect("迁移必须产生 note");
        assert!(
            note.message.contains("imported 2/3"),
            "got: {}",
            note.message
        );
        // 迁移完成标记:重复导入不会发生(rename + legacy_imported 双保险)。
        assert!(!f.legacy.exists());
    }

    #[test]
    fn newer_library_version_errors_and_leaves_file_untouched() {
        // version > 2 = 更新版本写的库(降级共享 ~/.kaya/ 场景)—— 报错,
        // 文件一个字节不动,upsert/delete 同拒,不产生 .bak。
        let mut f = fixture();
        let original = r#"{"version":3,"providers":[{"id":"p_ab12cd34","name":"K","openai":{"base_url":"https://b/v1"},"models":[{"id":"m"}]}]}"#;
        std::fs::write(&f.store, original).unwrap();
        let err = list(&mut f).unwrap_err();
        assert!(err.contains("unsupported store version 3"), "got: {err}");
        assert!(upsert(&mut f, provider("", "K"), None).is_err());
        assert!(delete(&mut f, "p_ab12cd34").is_err());
        assert_eq!(std::fs::read_to_string(&f.store).unwrap(), original);
        assert!(!f.store.with_extension("json.bak").exists());
    }

    #[test]
    fn corrupt_providers_key_errors_instead_of_wiping() {
        // providers 键被手改损坏时静默当空库会让下一次 upsert 把盘上
        // provider 全部丢掉 —— 必须报错,文件不动。
        let mut f = fixture();
        let original = r#"{"version":2,"providers":"not-an-array"}"#;
        std::fs::write(&f.store, original).unwrap();
        let err = list(&mut f).unwrap_err();
        assert!(err.contains("corrupt providers key"), "got: {err}");
        assert!(upsert(&mut f, provider("", "K"), None).is_err());
        assert_eq!(std::fs::read_to_string(&f.store).unwrap(), original);
        assert!(!f.store.with_extension("json.bak").exists());
        // v1 的 entries 键损坏:迁移(v1→v2)读不出 entries → 失败留痕;
        // List 按空 provider 列表降级(读 v1 entries 已不在生产读路径),
        // 文件不动;写路径 fail-closed(migration_pending)。
        let mut f2 = fixture();
        let original = r#"{"version":1,"entries":"not-an-array"}"#;
        std::fs::write(&f2.store, original).unwrap();
        let (notes, result) = mutate!(&mut f2, LibraryOp::List);
        assert_eq!(result.unwrap(), vec![], "迁移失败按空 provider 降级");
        assert!(
            notes
                .iter()
                .any(|n| n.contains("model_library_v2_migration")),
            "迁移失败必须留痕: {notes:?}"
        );
        let (_n, result) = mutate!(&mut f2, upsert_op(&f, provider("", "K"), None));
        assert_eq!(result.unwrap_err(), "model_library_migration_pending");
        assert_eq!(std::fs::read_to_string(&f2.store).unwrap(), original);
    }

    #[test]
    fn versionless_library_with_entries_key_is_refused() {
        let mut f = fixture();
        let original = r#"{"entries":[]}"#;
        std::fs::write(&f.store, original).unwrap();
        assert!(list(&mut f).is_err());
        assert_eq!(std::fs::read_to_string(&f.store).unwrap(), original);
        // 对照组:无 version、无 entries 键 = 空库,正常。
        let mut f2 = fixture();
        std::fs::write(&f2.store, r#"{"future-key":1}"#).unwrap();
        assert_eq!(list(&mut f2).unwrap(), vec![]);
        // 写后未知顶层键保留;version 落 2(v2 库形状)。
        upsert(&mut f2, provider("", "K"), None).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&f2.store).unwrap()).unwrap();
        assert_eq!(v["version"], 2);
        assert_eq!(v["future-key"], 1);
    }

    #[test]
    fn id_shape_checks() {
        assert!(is_valid_entry_id("m_ab12cd34"));
        assert!(is_valid_entry_id("m_00000000"));
        assert!(!is_valid_entry_id(""));
        assert!(!is_valid_entry_id("m_AB12CD34"));
        assert!(!is_valid_entry_id("m_ab12cd3"));
        assert!(!is_valid_entry_id("m_ab12cd345"));
        assert!(!is_valid_entry_id("ab12cd34"));
        assert!(!is_valid_entry_id("m_ab12cd3g"));
        // provider id 同形状、p_ 前缀。
        assert!(is_valid_provider_id("p_ab12cd34"));
        assert!(is_valid_provider_id("p_00000000"));
        assert!(!is_valid_provider_id(""));
        assert!(!is_valid_provider_id("p_AB12CD34"));
        assert!(!is_valid_provider_id("p_ab12cd3"));
        assert!(!is_valid_provider_id("p_ab12cd345"));
        assert!(!is_valid_provider_id("m_ab12cd34"));
        assert!(!is_valid_provider_id("p_ab12cd3g"));
    }

    // ── bindings 访问器(§3.1 / §17.2 / Task 6 新形状)+ clear_api_key(§4.3)──

    fn obj(json: &str) -> serde_json::Map<String, serde_json::Value> {
        serde_json::from_str::<serde_json::Value>(json)
            .unwrap()
            .as_object()
            .cloned()
            .expect("test JSON must be an object")
    }

    #[test]
    fn bindings_of_drops_only_the_illegal_pair() {
        let store = obj(r#"{"version":2,"bindings":{"kimi-code":"m_ab12cd34"}}"#);
        assert_eq!(
            bindings_of(&store).get("kimi-code").map(String::as_str),
            Some("m_ab12cd34")
        );
        assert!(bindings_shape_warning(&store).is_none());
        // 键不存在 = 空库,不是降级(首次写的库没有 bindings)。
        let store = obj(r#"{"version":2}"#);
        assert!(bindings_of(&store).is_empty());
        assert!(bindings_shape_warning(&store).is_none());
        // 整个键的形状不对(非对象)→ 只能按空处理,并给出可记 app_log 的原因。
        for bad in [r#"{"bindings":[]}"#, r#"{"bindings":"m_ab12cd34"}"#] {
            let store = obj(bad);
            assert!(bindings_of(&store).is_empty(), "input: {bad}");
            assert!(bindings_shape_warning(&store).is_some(), "input: {bad}");
        }
        // M2:对象里**只有**非法的那一对被丢,合法项照常保留 —— 早先整表按空
        // 会在下一次落盘时把其余有效绑定一起写掉。
        let store = obj(r#"{"bindings":{"kimi-code":"m_ab12cd34","codex":5}}"#);
        assert_eq!(
            bindings_of(&store).get("kimi-code").map(String::as_str),
            Some("m_ab12cd34")
        );
        assert_eq!(bindings_of(&store).get("codex"), None);
        assert!(bindings_shape_warning(&store).is_some());
        for bad in [
            r#"{"bindings":{"kimi-code":1}}"#,
            r#"{"bindings":{"kimi-code":"   "}}"#,
            r#"{"bindings":{"kimi-code":null}}"#,
            // n5:id **形状**也要校验 —— 手改坏的 id 若被当成合法事实,读路径
            // 会拿它去 un-apply 一个根本不存在的目标并静默清掉绑定。
            r#"{"bindings":{"kimi-code":"kimi"}}"#,
            r#"{"bindings":{"kimi-code":"m_AB12CD34"}}"#,
            r#"{"bindings":{"kimi-code":"m_ab12cd3"}}"#,
            r#"{"bindings":{"kimi-code":"m_ab12cd345"}}"#,
            // 新形状:provider_id 形状非法 / model_id 缺失或空白 → 整对丢弃。
            r#"{"bindings":{"kimi-code":{"provider_id":"nope","model_id":"m"}}}"#,
            r#"{"bindings":{"kimi-code":{"provider_id":"p_ab12cd34"}}}"#,
            r#"{"bindings":{"kimi-code":{"provider_id":"p_ab12cd34","model_id":"  "}}}"#,
        ] {
            let store = obj(bad);
            assert!(bindings_of(&store).is_empty(), "input: {bad}");
            assert!(bindings_shape_warning(&store).is_some(), "input: {bad}");
        }
        // 形状坏的那一对被丢,合法项照常保留(与上面「只丢非法那一对」同款)。
        let store = obj(r#"{"bindings":{"kimi-code":"m_ab12cd34","codex":"nope"}}"#);
        assert_eq!(
            bindings_of(&store).get("kimi-code").map(String::as_str),
            Some("m_ab12cd34")
        );
        assert_eq!(bindings_of(&store).get("codex"), None);
        assert!(bindings_shape_warning(&store).is_some());
        // 非法项被丢之后,落盘的 bindings 只剩合法项。
        let mut store = obj(r#"{"bindings":{"kimi-code":"m_ab12cd34","codex":5}}"#);
        assert!(set_binding_v2(
            &mut store,
            "opencode",
            "p_00000002",
            "m1",
            true
        ));
        let text = serde_json::to_string(&store).unwrap();
        assert!(text.contains(r#""kimi-code":"m_ab12cd34""#), "got: {text}");
        assert!(
            text.contains(r#""provider_id":"p_00000002""#),
            "got: {text}"
        );
        assert!(!text.contains("codex"), "非法项应被丢掉: {text}");
        assert!(bindings_shape_warning(&store).is_none(), "自愈后不再降级");
    }

    #[test]
    fn set_and_clear_binding_roundtrip() {
        // legacy 写路径(agent_model_sync adopt 专用,Task 8 退役)。
        let mut store = serde_json::Map::new();
        assert!(set_binding(&mut store, "kimi-code", "m_ab12cd34", None));
        assert!(
            !set_binding(&mut store, "kimi-code", "m_ab12cd34", None),
            "同值重设不算改动(调用方据此跳过落盘)"
        );
        assert!(set_binding(&mut store, "kimi-code", "m_00000001", None));
        assert!(set_binding(&mut store, "codex", "m_00000001", None));
        assert_eq!(bindings_of(&store).len(), 2);
        assert!(clear_binding(&mut store, "kimi-code"));
        assert!(!clear_binding(&mut store, "kimi-code"));
        assert_eq!(
            bindings_of(&store).get("codex").map(String::as_str),
            Some("m_00000001")
        );
        // 形状非法时 clear 顺带把它重建为合法形状(自愈,下次读不再降级)。
        let mut store = obj(r#"{"bindings":5}"#);
        assert!(clear_binding(&mut store, "kimi-code"));
        assert!(bindings_shape_warning(&store).is_none());
        assert!(bindings_of(&store).is_empty());
    }

    /// 新形状绑定的写读往返:set_binding_v2 落 `{provider_id, model_id,
    /// via_gateway}` 对象形状;同值重设不算改动;读回经 bindings_detail_of。
    #[test]
    fn set_binding_v2_roundtrip_new_shape() {
        let mut store = serde_json::Map::new();
        assert!(set_binding_v2(
            &mut store,
            "kimi-code",
            "p_ab12cd34",
            "deepseek-chat",
            true
        ));
        assert!(
            !set_binding_v2(&mut store, "kimi-code", "p_ab12cd34", "deepseek-chat", true),
            "同值重设不算改动"
        );
        let v = serde_json::to_value(&store["bindings"]["kimi-code"]).unwrap();
        assert_eq!(v["provider_id"], "p_ab12cd34");
        assert_eq!(v["model_id"], "deepseek-chat");
        assert_eq!(v["via_gateway"], true);
        assert!(v.get("entry_id").is_none(), "新形状不写 entry_id: {v}");
        let detail = bindings_detail_of(&store);
        let b = &detail["kimi-code"];
        assert!(!b.legacy);
        assert_eq!(b.provider_id, "p_ab12cd34");
        assert_eq!(b.model_id.as_deref(), Some("deepseek-chat"));
        assert_eq!(b.via_gateway, Some(true));
        // 换模型 = 换目标,via 按新绑定重定(同目标才保留,见 bind 路径)。
        assert!(set_binding_v2(
            &mut store,
            "kimi-code",
            "p_ab12cd34",
            "deepseek-v4",
            true
        ));
        assert_eq!(
            bindings_detail_of(&store)["kimi-code"].model_id.as_deref(),
            Some("deepseek-v4")
        );
    }

    #[test]
    fn bindings_survive_provider_writes_and_unknown_top_level_keys() {
        // persist_providers 只覆盖 version / providers —— bindings 与未知
        // 顶层键必须原样保留,否则每次改一个 provider 都会把绑定记录(以及
        // 未来版本写的键)抹掉。
        let mut f = fixture();
        std::fs::write(
            &f.store,
            r#"{"version":2,"future-key":1,"providers":[],"bindings":{"kimi-code":{"provider_id":"p_ab12cd34","model_id":"m","via_gateway":true}}}"#,
        )
        .unwrap();
        let created = upsert(&mut f, provider("", "Kimi"), None).unwrap();
        let disk = |f: &Fixture| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(&f.store).unwrap()).unwrap()
        };
        assert_eq!(
            disk(&f)["bindings"]["kimi-code"]["provider_id"],
            "p_ab12cd34"
        );
        assert_eq!(disk(&f)["future-key"], 1);
        delete(&mut f, &created[0].id).unwrap();
        assert_eq!(
            disk(&f)["bindings"]["kimi-code"]["provider_id"],
            "p_ab12cd34"
        );
        assert_eq!(disk(&f)["future-key"], 1);
    }

    #[test]
    fn upsert_clear_api_key_deletes_existing_key() {
        let mut f = fixture();
        let created = upsert(&mut f, provider("", "Kimi"), Some("sk-old")).unwrap();
        let id = created[0].id.clone();
        assert!(f.keys.map.contains_key(&api_key_name(&id)));
        // api_key 空 + clear_api_key=true = 「把 key 删掉」(旧语义里这个意图
        // 无法表达:空 api_key 一律是「保留现有 key」)。
        upsert_clearing(&mut f, provider(&id, "Kimi"), None).unwrap();
        assert!(
            !f.keys.map.contains_key(&api_key_name(&id)),
            "clear_api_key 必须删掉 keychain key"
        );
        // 幂等:再清一次(本来就没有)不报错。
        upsert_clearing(&mut f, provider(&id, "Kimi"), None).unwrap();
    }

    #[test]
    fn upsert_clear_api_key_on_keyless_provider_succeeds() {
        // 关键回归:keychain 里没有这个 key 时删除必须算成功 —— 否则
        // 「新增 / 保存一个没有 key 的 provider」(面板 clearKey 分支)会整个
        // upsert 失败,用户看到的是「保存失败」。
        let mut f = fixture();
        let list = upsert_clearing(&mut f, provider("p_5eed0002", "Kimi"), None).unwrap();
        assert_eq!(list.len(), 1);
        assert!(f.keys.map.is_empty());
        // api_key 非空时 clear_api_key 被忽略:写入,而不是删除。
        upsert_clearing(&mut f, provider("p_5eed0002", "Kimi"), Some("sk-new")).unwrap();
        assert_eq!(
            f.keys
                .map
                .get(&api_key_name("p_5eed0002"))
                .map(String::as_str),
            Some("sk-new")
        );
    }

    #[test]
    fn upsert_clear_api_key_failure_keeps_original_provider_and_key() {
        let mut f = fixture();
        let created = upsert(&mut f, provider("", "Kimi"), Some("sk-old")).unwrap();
        let id = created[0].id.clone();
        f.keys.fail_delete = true;
        let before = std::fs::read(&f.store).unwrap();
        assert!(upsert_clearing(&mut f, provider(&id, "Changed"), None).is_err());
        assert_eq!(std::fs::read(&f.store).unwrap(), before);
        assert_eq!(
            f.keys.get(&api_key_name(&id)).unwrap().as_deref(),
            Some("sk-old")
        );
    }

    // —— 编排层(纯函数)测试:走 `mutate_library`(与命令层同一个入口,
    //    路径与 home 由 tempdir 注入)——

    const KIMI_BASE: &str = "https://api.kimi.com/coding/v1";

    fn upsert_op(f: &Fixture, p: ModelProvider, key: Option<&str>) -> LibraryOp {
        let edit = fixture_edit(f, &p.id);
        LibraryOp::Upsert {
            edit,
            provider: Box::new(p),
            api_key: key.map(str::to_string),
            clear_api_key: false,
        }
    }

    fn bind_op(agent_id: &str, provider_id: &str, model_id: &str) -> LibraryOp {
        LibraryOp::Bind {
            agent_id: agent_id.to_string(),
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
        }
    }

    #[test]
    fn provider_edit_updates_agent_catalog_after_route_publication() {
        let mut f = fixture();
        let home = orchestration_home(&f);
        let bound = provider("p_aaaabbbb", "Bound");
        let bound_id = bound.id.clone();
        upsert(&mut f, bound, Some("fixture-bound-key")).unwrap();
        let GatewaySyncMode::Active(mut before) = gw_active(&["claude-code"]) else {
            unreachable!()
        };
        before.credential_ready = Some([bound_id.clone()].into_iter().collect());
        mutate_gw!(
            &mut f,
            bind_op("claude-code", &bound_id, "kimi-for-coding"),
            &GatewaySyncMode::Active(before.clone()),
        )
        .1
        .unwrap();

        let mut added = provider("p_aaaa0002", "Added");
        added.anthropic = Some(ep2("https://additional.example"));
        added.openai = None;
        added.models = vec![model("additional-model", &["anthropic"])];
        let mut after = before.clone();
        after
            .credential_ready
            .as_mut()
            .unwrap()
            .insert(added.id.clone());
        let op = upsert_op(&f, added, Some("fixture-added-key"));
        let published = std::cell::Cell::new(false);

        run_provider_edit_with_gateway(
            &f.store,
            &f.legacy,
            &home,
            op,
            &mut f.keys,
            || {
                GatewaySyncMode::Active(if published.get() {
                    after.clone()
                } else {
                    before.clone()
                })
            },
            |_| published.set(true),
        )
        .result
        .unwrap();

        let settings: serde_json::Value =
            serde_json::from_str(&agent_config_text(&f, "claude-code")).unwrap();
        assert!(settings["modelPicker"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|option| option["model"] == "kaya/additional-model"));
    }

    fn unbind_op(agent_id: &str) -> LibraryOp {
        LibraryOp::Unbind {
            agent_id: agent_id.to_string(),
        }
    }

    /// 建好「provider + 绑定 + kaya 写过的 agent 配置」这一整套现场,返回
    /// (provider_id, model_id)。2026-10-16(Task 8)起 sync 恢复:Active
    /// 快照下的 Bind 自己收敛出网关形态配置(loopback + 占位 token +
    /// 模型别名),无需手工落配置。
    fn bound_fixture(
        f: &mut Fixture,
        agent_id: &str,
        base_url: &str,
        model_id: &str,
        key: Option<&str>,
    ) -> (String, String) {
        let (_, result) = mutate!(f, upsert_op(&f, kimi_provider("", base_url, model_id), key));
        let providers = result.unwrap();
        let pid = providers.last().unwrap().id.clone();
        let (_, bound) = mutate_gw!(
            f,
            bind_op(agent_id, &pid, model_id),
            &gw_active(&[agent_id]),
        );
        bound.expect("Bind 必须成功落绑定");
        (pid, model_id.to_string())
    }

    /// M4 ②:删 provider → 绑定 agent 退出 kaya 配置 + 绑定清空。
    ///(v2 语义:sync 跳过,删除臂自带 un-apply + 清绑定。)
    #[test]
    fn mutate_delete_unapplies_bound_agent_and_clears_binding() {
        let mut f = fixture();
        orchestration_home(&f);
        let (pid, _) = bound_fixture(
            &mut f,
            "kimi-code",
            KIMI_BASE,
            "kimi-for-coding",
            Some("sk-1"),
        );
        let before = agent_config_text(&f, "kimi-code");
        assert!(before.contains("kaya-switch"), "前置:必须是 kaya 写的配置");

        let (_, result) = mutate!(
            &mut f,
            LibraryOp::Delete {
                expected_revision: fixture_revision(&f, &(pid.clone())),
                id: pid.clone()
            }
        );
        assert!(result.unwrap().is_empty(), "provider 应从库里消失");
        assert_eq!(store_bindings(&f, "kimi-code"), None, "绑定必须清空");
        let text = agent_config_text(&f, "kimi-code");
        assert!(!text.contains("kaya-switch"), "kaya 痕迹必须移除: {text}");
        assert!(!text.contains("kayagw_"), "占位 token 必须移除: {text}");
        assert!(!text.contains("127.0.0.1"), "网关端点必须移除: {text}");
    }

    /// 2026-10-16(Task 8 review 移交项 b,强制测试锁):**模型级悬空** ——
    /// upsert 把绑定模型从 provider 的 models 里摘掉(或停用 / 摘掉协议
    /// 归属)时,绑定必须在 sync 里被识别为悬空并收敛(un-apply + 清绑定),
    /// 不能只按 provider 级「还在库」放行。
    #[test]
    fn mutate_upsert_removing_bound_model_reconciles_dangling() {
        let mut f = fixture();
        orchestration_home(&f);
        let (pid, model_id) = bound_fixture(
            &mut f,
            "kimi-code",
            KIMI_BASE,
            "kimi-for-coding",
            Some("sk-1"),
        );
        assert!(
            agent_config_text(&f, "kimi-code").contains("kaya-switch"),
            "前置:kaya 托管配置在"
        );

        // upsert 摘掉绑定模型(换成另一个模型)→ 模型级悬空 → 收敛。
        let mut edited = kimi_provider(&pid, KIMI_BASE, "kimi-k2-0905");
        edited.models = vec![model("kimi-k2-0905", &["openai"])];
        let (_notes, result) = mutate!(&mut f, upsert_op(&f, edited, Some("sk-1")));
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(
            store_bindings(&f, "kimi-code"),
            None,
            "绑定模型被摘掉 → 绑定必须清掉"
        );
        let text = agent_config_text(&f, "kimi-code");
        assert!(!text.contains("kaya-switch"), "kaya 痕迹必须移除: {text}");
        assert!(!text.contains("127.0.0.1"), "{text}");

        // 停用绑定模型同口径(enabled=false 视同摘掉)。换 key 避开
        // 「同 base_url 集 + 同 key」查重(那是另一条拒绝路径,不是本用例
        // 的观测对象)。
        let (pid2, _) = bound_fixture(
            &mut f,
            "kimi-code",
            KIMI_BASE,
            "kimi-for-coding",
            Some("sk-2"),
        );
        let mut edited = kimi_provider(&pid2, KIMI_BASE, "kimi-for-coding");
        edited.models[0].enabled = false;
        let (_notes, result) = mutate!(&mut f, upsert_op(&f, edited, Some("sk-2")));
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(
            store_bindings(&f, "kimi-code"),
            None,
            "绑定模型被停用 → 绑定必须清掉"
        );
        assert!(
            !agent_config_text(&f, "kimi-code").contains("kaya-switch"),
            "停用同样收敛: {}",
            agent_config_text(&f, "kimi-code")
        );
        let _ = model_id;
    }

    /// M4 ④:删除一条**不存在**的 provider(前端视作「已删除」)→ 命令回
    /// not-found,但那条悬空绑定同样被清掉、agent 退出 kaya 配置(adopt 的
    /// v2 悬空收敛,跑在 CRUD 之前)。
    #[test]
    fn stale_delete_leaves_dangling_binding_for_authoritative_list() {
        let mut f = fixture();
        orchestration_home(&f);
        // 绑定指向一个库里没有的 provider(崩溃 / 非原子中断的残渣)。
        apply_for(&f, "kimi-code", KIMI_BASE, "sk-old", "kimi-for-coding");
        std::fs::write(
            &f.store,
            r#"{"version":2,"providers":[],"bindings":{"kimi-code":{"provider_id":"p_deadbeef","model_id":"kimi-for-coding","via_gateway":true}}}"#,
        )
        .unwrap();

        let (_, result) = mutate!(
            &mut f,
            LibraryOp::Delete {
                expected_revision: fixture_revision(&f, "p_deadbeef"),
                id: "p_deadbeef".into()
            },
        );
        assert_eq!(
            result.unwrap_err(),
            "model_provider_edit_conflict",
            "库里没有该编辑目标"
        );
        assert!(store_bindings(&f, "kimi-code").is_some());
        mutate!(&mut f, LibraryOp::List).1.unwrap();
        assert_eq!(
            store_bindings(&f, "kimi-code"),
            None,
            "由 List 收敛悬空绑定"
        );
        let text = agent_config_text(&f, "kimi-code");
        assert!(!text.contains("kaya-switch"), "got: {text}");
        assert!(!text.contains("sk-old"));
    }

    /// MAJOR-1(2026-09-10 复审):升级前删掉条目留下的**存量残迹** —— agent
    /// 配置里带 kaya 标记(kaya 写过)、库里已无任何 provider 与之对应、也
    /// 没有绑定记录。编排只记一条 warn 级 `agent_binding_stale` 供排查,
    /// **一个字都不写盘**(自动 un-apply 没有绑定做证据,会误删用户自己的
    /// 配置)。
    /// (2026-10-16 Task 6: stale 检测是 v1 引擎能力,只在非 v2 库上跑;
    /// 本用例的库文件不存在 → 空库按 v1 分支走,语义不变。v2 库的 stale
    /// 检测待 Task 8 重写。)
    #[test]
    fn mutate_reports_stale_kaya_config_without_touching_it() {
        let mut f = fixture();
        orchestration_home(&f);
        // 模拟「点过『使用』、之后条目被删、库文件里没有绑定」的升级用户:
        // 配置文件是 kaya 写的,库是空的。
        apply_for(&f, "kimi-code", KIMI_BASE, "sk-old", "kimi-for-coding");
        let before = agent_config_text(&f, "kimi-code");
        assert!(before.contains("kaya-switch"), "前置:配置必须带 kaya 标记");

        let (notes, result) = mutate!(&mut f, LibraryOp::List);

        assert!(result.unwrap().is_empty(), "库里本来就该是空的");
        assert!(
            notes.iter().any(|n| n.contains("agent_binding_stale")),
            "残迹必须留下可排查信号: {notes:?}"
        );
        // 只报不改:配置文件逐字未动,也没有凭空写出绑定。
        assert_eq!(agent_config_text(&f, "kimi-code"), before);
        assert_eq!(store_bindings(&f, "kimi-code"), None);
        // 「文本相同」还不足以证明没写盘(内容一致的重写同样会通过),再钉一条:
        // 没有静默重写就没有新的 `.bak`(apply_for 首次写文件不产生备份)。
        assert!(
            !agent_config_backup_path(&f, "kimi-code").exists(),
            "残迹只报不改:不得重写 agent 配置文件(重写会留下 .bak)"
        );
    }

    /// 2026-09-10 复审 M-1:陈旧残迹扫描是**库级**诊断,只在全量扫描
    /// (`adopt_locked(.., None)`)里跑 —— 单卡读取(`agents_model_config_get`
    /// → `adopt_binding_for(.., Some(id))`)每次开面板都会逐卡重跑一遍,再报
    /// 一次就只是噪音。这里把守卫的两面都钉住:单卡路径**不报**,全量路径
    /// **照报**,且两条路径都不碰配置文件。
    #[test]
    fn stale_kaya_config_warning_is_reported_only_by_the_full_scan() {
        let mut f = fixture();
        let home = orchestration_home(&f);
        // 升级用户现场:配置是 kaya 写的(kaya-switch 标记在)、库里空。
        apply_for(&f, "kimi-code", KIMI_BASE, "sk-old", "kimi-for-coding");
        let before = agent_config_text(&f, "kimi-code");

        // 单卡路径:登记 + 悬空绑定收敛,不做残迹扫描(也就没有这条 warn)。
        let (binding, notes, _changed) =
            adopt_binding_for(&f.store, &home, "kimi-code", &f.keys, || {
                GatewaySyncMode::Disabled
            });
        assert_eq!(binding, None);
        let rendered: Vec<String> = notes
            .iter()
            .map(|n| format!("{} {}", n.level, n.payload))
            .collect();
        assert!(
            !rendered.iter().any(|n| n.contains("agent_binding_stale")),
            "单卡读取不该重复上报库级残迹: {rendered:?}"
        );
        assert_eq!(agent_config_text(&f, "kimi-code"), before);

        // 全量路径(`model_library_list` 走的就是它):同一条残迹照报。
        let (notes, result) = mutate!(&mut f, LibraryOp::List);
        assert!(result.unwrap().is_empty(), "库里本来就该是空的");
        assert!(
            notes.iter().any(|n| n.contains("agent_binding_stale")),
            "全量扫描必须留下可排查信号: {notes:?}"
        );
        assert_eq!(agent_config_text(&f, "kimi-code"), before);
        assert!(
            !agent_config_backup_path(&f, "kimi-code").exists(),
            "两条路径都只报不改,也不重写 agent 配置文件(重写会留下 .bak)"
        );
    }

    /// 2026-09-12:catalog 生成失败这类**非致命警告**不能再静默 —— 收敛
    /// 结果里带出来,由这里转成 warn 级 app_log(tag models,经 `log_notes`
    /// 落盘),「配了模型但 catalog 没刷新」的现场才查得到。
    /// 2026-10-07 review R1:警告本体是 sentinel(agent_model_catalog_warning:*),
    /// 事件名与 sentinel 前缀同名,grep 不受语言影响。
    #[test]
    fn sync_warning_notes_render_as_warn_with_agent_and_reason() {
        let outcomes = vec![crate::agent_model_sync::AgentSyncOutcome {
            agent_id: "codex".into(),
            action: crate::agent_model_sync::SyncAction::Applied,
            warnings: vec!["agent_model_catalog_warning:no_binary".into()],
            notes: Vec::new(),
        }];
        let bindings =
            std::collections::BTreeMap::from([("codex".to_string(), "p_0000c002".to_string())]);
        let rendered: Vec<String> = sync_warning_notes(&outcomes, &bindings)
            .iter()
            .map(|n| format!("{} {}", n.level, n.payload))
            .collect();
        assert_eq!(rendered.len(), 1, "{rendered:?}");
        assert!(rendered[0].starts_with("warn "), "{rendered:?}");
        assert!(
            rendered[0].contains("agent_model_catalog_warning"),
            "{rendered:?}"
        );
        assert!(rendered[0].contains("codex"), "{rendered:?}");
        assert!(rendered[0].contains("p_0000c002"), "{rendered:?}");
        assert!(rendered[0].contains("no_binary"), "{rendered:?}");
    }

    /// agent-52 复审 Minor-1:网关类警告(`gateway_*` sentinel)记
    /// `agent_model_sync_warning`,不套用 catalog 事件名(检索口径分开);
    /// catalog 警告事件名不变。
    #[test]
    fn sync_warning_notes_split_event_name_for_gateway_warnings() {
        let outcomes = vec![
            crate::agent_model_sync::AgentSyncOutcome {
                agent_id: "claude-code".into(),
                action: crate::agent_model_sync::SyncAction::Applied,
                warnings: vec!["gateway_no_key_revoked:claude-code".into()],
                notes: Vec::new(),
            },
            crate::agent_model_sync::AgentSyncOutcome {
                agent_id: "codex".into(),
                action: crate::agent_model_sync::SyncAction::Applied,
                warnings: vec!["agent_model_catalog_warning:no_binary".into()],
                notes: Vec::new(),
            },
        ];
        let bindings = std::collections::BTreeMap::from([
            ("claude-code".to_string(), "p_0000c001".to_string()),
            ("codex".to_string(), "p_0000c002".to_string()),
        ]);
        let notes = sync_warning_notes(&outcomes, &bindings);
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].payload["event"], "agent_model_sync_warning");
        assert_eq!(
            notes[0].payload["message"],
            "gateway_no_key_revoked:claude-code"
        );
        assert_eq!(notes[1].payload["event"], "agent_model_catalog_warning");
    }

    /// 2026-10-15(快照接线收尾):`agent_config_snapshot_taken:*` 是每次接管
    /// 的正常留痕 —— info 级、独立事件名;snapshot 的 warn 类 sentinel 归
    /// `agent_model_sync_warning` 桶(warn 级)。
    #[test]
    fn sync_warning_notes_snapshot_sentinels_split_level_and_event() {
        let outcomes = vec![crate::agent_model_sync::AgentSyncOutcome {
            agent_id: "claude-code".into(),
            action: crate::agent_model_sync::SyncAction::Applied,
            warnings: vec![
                "agent_config_snapshot_taken:claude-code".into(),
                "snapshot_missing:claude-code".into(),
                "snapshot_restore_failed:claude-code".into(),
                "snapshot_capture_failed:claude-code".into(),
                "snapshot_path_moved:claude-code".into(),
            ],
            notes: Vec::new(),
        }];
        let bindings = std::collections::BTreeMap::new();
        let notes = sync_warning_notes(&outcomes, &bindings);
        assert_eq!(notes.len(), 5);
        assert_eq!(notes[0].level, "info");
        assert_eq!(notes[0].payload["event"], "agent_config_snapshot_taken");
        for n in &notes[1..] {
            assert_eq!(n.level, "warn", "{}", n.payload);
            assert_eq!(
                n.payload["event"], "agent_model_sync_warning",
                "{}",
                n.payload
            );
        }
    }

    /// 2026-10-19(全量目录 Task 17,sentinel 收口,spec §12 定级):
    /// `snapshot_merge_kept_current:<agent>:<count>` 是恢复合并的**正常
    /// 留痕**(当前优先 = §8.5 拍板语义,不是异常)——info 级、独立事件名,
    /// 并从 wire warnings 摘掉(与 snapshot_taken / via_revoked 同口径)。
    /// 此前它落 warn 桶(`agent_model_sync_warning`),把每次接管后恢复都会
    /// 发生的正常合并留痕以「警告」面目上屏/入日志,与 spec §12 的 info
    /// 定级相悖。
    #[test]
    fn sync_warning_notes_merge_kept_current_is_info() {
        let outcomes = vec![crate::agent_model_sync::AgentSyncOutcome {
            agent_id: "opencode".into(),
            action: crate::agent_model_sync::SyncAction::Applied,
            warnings: vec!["snapshot_merge_kept_current:opencode:2".into()],
            notes: Vec::new(),
        }];
        let bindings = std::collections::BTreeMap::new();
        let notes = sync_warning_notes(&outcomes, &bindings);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].level, "info", "{}", notes[0].payload);
        assert_eq!(
            notes[0].payload["event"], "snapshot_merge_kept_current",
            "{}",
            notes[0].payload
        );
        assert_eq!(
            notes[0].payload["message"],
            "snapshot_merge_kept_current:opencode:2"
        );
        // info-only:同步从 wire warnings 摘掉(前端不为正常合并留痕弹警告)。
        assert!(
            is_info_only_sync_sentinel("snapshot_merge_kept_current:opencode:2"),
            "合并留痕必须只落 app_log,不上屏"
        );
    }

    /// 2026-10-15:info 类 sentinel(快照留痕 / 主动取消通告)只落 app_log,
    /// 不进 wire warnings —— 「配置已生效,但有警告」不再为正常行为弹出。
    #[test]
    fn wire_warnings_drop_info_only_sentinels() {
        use crate::agent_model_sync::{AgentSyncOutcome, SyncAction};
        let outcomes = vec![AgentSyncOutcome {
            agent_id: "claude-code".into(),
            action: SyncAction::Applied,
            warnings: vec![
                "agent_config_snapshot_taken:claude-code".into(),
                "gateway_via_revoked:claude-code".into(),
                "snapshot_missing:claude-code".into(),
            ],
            notes: Vec::new(),
        }];
        let ok: Result<Vec<ModelProvider>, String> = Ok(Vec::new());
        assert_eq!(
            bind_target_warnings(Some("claude-code"), &ok, &outcomes),
            vec!["snapshot_missing:claude-code".to_string()],
            "info 类被摘掉,warn 类保留上屏"
        );
        let bindings = std::collections::BTreeMap::from([(
            "claude-code".to_string(),
            "p_0000c001".to_string(),
        )]);
        assert_eq!(
            upsert_target_warnings(Some("p_0000c001"), &bindings, &outcomes),
            vec!["snapshot_missing:claude-code".to_string()],
            "upsert 同口径"
        );
    }

    /// 2026-10-07 review P2:Bind 目标 agent 的收敛警告随 `agents_model_bind`
    /// 返回上屏 —— 只在 Bind 且成功时带,其余 op / 失败路径恒空。
    #[test]
    fn bind_target_warnings_scoped_to_bind_target_and_success() {
        use crate::agent_model_sync::{AgentSyncOutcome, SyncAction};
        let outcomes = vec![
            AgentSyncOutcome {
                agent_id: "codex".into(),
                action: SyncAction::Applied,
                warnings: vec!["agent_model_catalog_warning:no_binary".into()],
                notes: Vec::new(),
            },
            AgentSyncOutcome {
                agent_id: "kimi-code".into(),
                action: SyncAction::Applied,
                warnings: vec!["unrelated warning".into()],
                notes: Vec::new(),
            },
        ];
        // 目标 agent 的警告带出,其它 agent 的不带。
        let ok: Result<Vec<ModelProvider>, String> = Ok(Vec::new());
        assert_eq!(
            bind_target_warnings(Some("codex"), &ok, &outcomes),
            vec!["agent_model_catalog_warning:no_binary".to_string()]
        );
        // 非 Bind op(无目标)/ 绑定失败 / 目标无警告 → 恒空。
        assert!(bind_target_warnings(None, &ok, &outcomes).is_empty());
        let err: Result<Vec<ModelProvider>, String> = Err("sync failed".into());
        assert!(bind_target_warnings(Some("codex"), &err, &outcomes).is_empty());
        assert!(bind_target_warnings(Some("opencode"), &ok, &outcomes).is_empty());
    }

    /// wire 契约:`agents_model_bind` 的返回是 `{ status, warnings }`
    /// (snake_case),前端 `agentsModelBind` 与 e2e shim 按这个形状消费。
    #[test]
    fn model_bind_outcome_serializes_status_and_warnings() {
        let outcome = ModelBindOutcome {
            status: crate::agent_config::ModelConfigStatus {
                supported: true,
                base_url: Some("https://example.com".into()),
                model: Some("m".into()),
                has_api_key: true,
                config_path: None,
                entry_id: Some("p_ab12cd34".into()),
                model_id: Some("m".into()),
                entry_key_present: Some(true),
                form: None,
                via_gateway: Some(false),
                drift_conflict: false,
            },
            warnings: vec!["w".into()],
        };
        let v = serde_json::to_value(&outcome).unwrap();
        assert!(v.get("status").is_some(), "{v}");
        assert_eq!(v["warnings"], serde_json::json!(["w"]), "{v}");
        assert_eq!(v["status"]["entry_id"], "p_ab12cd34", "{v}");
        assert_eq!(v["status"]["entry_key_present"], true, "{v}");
    }

    /// wire 契约(2026-10-07 review P2 收尾;2026-10-16 Task 6 换 provider
    /// 形状):`model_library_upsert` 的返回是 `{ providers, warnings }`
    /// (snake_case)。
    #[test]
    fn model_library_upsert_outcome_serializes_providers_and_warnings() {
        let outcome = ModelLibraryUpsertOutcome {
            providers: vec![provider("p_ab12cd34", "Kimi")],
            warnings: vec!["agent_model_catalog_warning:no_binary".into()],
        };
        let v = serde_json::to_value(&outcome).unwrap();
        assert_eq!(v["providers"][0]["id"], "p_ab12cd34", "{v}");
        assert!(v["providers"][0].get("openai").is_some(), "{v}");
        assert_eq!(
            v["warnings"],
            serde_json::json!(["agent_model_catalog_warning:no_binary"]),
            "{v}"
        );
    }

    /// 2026-10-07 review P2 收尾:Upsert 的上屏警告 = 绑了本次 upsert
    /// provider 的**全部** agent 的收敛警告合集(按 outcome 顺序,按
    /// agent_id 去重);绑别的 provider 的 agent 的警告不带;无目标(非
    /// Upsert / 失败路径)恒空。
    #[test]
    fn upsert_target_warnings_scoped_to_agents_bound_to_provider() {
        use crate::agent_model_sync::{AgentSyncOutcome, SyncAction};
        let outcomes = vec![
            AgentSyncOutcome {
                agent_id: "codex".into(),
                action: SyncAction::Applied,
                warnings: vec!["agent_model_catalog_warning:no_binary".into()],
                notes: Vec::new(),
            },
            AgentSyncOutcome {
                agent_id: "kimi-code".into(),
                action: SyncAction::Applied,
                warnings: vec!["unrelated warning".into()],
                notes: Vec::new(),
            },
            AgentSyncOutcome {
                agent_id: "opencode".into(),
                action: SyncAction::Applied,
                warnings: vec!["w2".into()],
                notes: Vec::new(),
            },
        ];
        let bindings = std::collections::BTreeMap::from([
            ("codex".to_string(), "p_aaaa0001".to_string()),
            ("kimi-code".to_string(), "p_bbbb0002".to_string()),
            ("opencode".to_string(), "p_aaaa0001".to_string()),
        ]);
        // 绑该 provider 的全部 agent(codex + opencode)的警告按 outcome 顺序
        // 带出;绑别的 provider 的 kimi-code 不带。
        assert_eq!(
            upsert_target_warnings(Some("p_aaaa0001"), &bindings, &outcomes),
            vec![
                "agent_model_catalog_warning:no_binary".to_string(),
                "w2".to_string()
            ]
        );
        // 无目标 provider(非 Upsert op)/ provider 无任何绑定 → 恒空。
        assert!(upsert_target_warnings(None, &bindings, &outcomes).is_empty());
        assert!(upsert_target_warnings(Some("p_cccc0003"), &bindings, &outcomes).is_empty());
    }

    /// Upsert 目标 provider id 解析:自带 id 直接取用;空 id(新增)取结果
    /// 末尾(临界区内铸成的新 id 由 `upsert_provider_locked` push 在末尾)。
    #[test]
    fn upsert_target_id_of_resolves_generated_id() {
        let existing = provider("p_ab12cd34", "Kimi");
        let created = provider("p_0000ffff", "New");
        assert_eq!(
            upsert_target_id_of("p_ab12cd34", &[existing.clone()]),
            Some("p_ab12cd34".to_string())
        );
        assert_eq!(
            upsert_target_id_of("", &[existing, created]),
            Some("p_0000ffff".to_string())
        );
        assert_eq!(upsert_target_id_of("", &[]), None);
    }

    #[test]
    fn edit_failure_reason_uses_closed_zero_content_categories() {
        assert_eq!(
            edit_failure_reason("model_provider_edit_conflict"),
            "edit_conflict"
        );
        assert_eq!(
            edit_failure_reason("model_provider_configuration_changed"),
            "edit_conflict"
        );
        assert_eq!(
            edit_failure_reason("model_credential_write_unverified"),
            "credential_failed"
        );
        assert_eq!(
            edit_failure_reason("keychain unavailable (test)"),
            "credential_failed"
        );
        assert_eq!(
            edit_failure_reason("agent_model_sync_persist_failed"),
            "sync_failed"
        );
        assert_eq!(
            edit_failure_reason("model_provider_name_empty"),
            "edit_rejected"
        );
        assert_eq!(
            edit_failure_reason("private storage detail"),
            "storage_failed"
        );
    }

    /// 清 key 失败应阻断 upsert 并留下 warn,不把残留旧 key 配给新端点。
    #[test]
    fn clear_api_key_keychain_delete_failure_leaves_warn_note() {
        let mut f = fixture();
        orchestration_home(&f);
        let (_, created) = mutate!(&mut f, upsert_op(&f, provider("", "Kimi"), Some("sk-1")));
        let id = created.unwrap()[0].id.clone();
        f.keys.fail_delete = true;
        let (notes, result) = mutate!(
            &mut f,
            LibraryOp::Upsert {
                edit: fixture_edit(&f, &id),
                provider: Box::new(provider(&id, "Kimi")),
                api_key: None,
                clear_api_key: true,
            },
        );
        assert!(result.is_err(), "清 key 失败不得提交 provider");
        let hits: Vec<&String> = notes
            .iter()
            .filter(|n| n.contains("model_keychain_delete_failed"))
            .collect();
        assert_eq!(hits.len(), 1, "{notes:?}");
        assert!(hits[0].starts_with("warn "), "{hits:?}");
        assert!(hits[0].contains(&id), "{hits:?}");
    }

    /// 2026-10-07:删 provider 时 keychain 删除失败同样留 warn 级 LogNote
    /// (`model_keychain_delete_failed`),不再只 eprintln。
    #[test]
    fn delete_provider_keychain_delete_failure_leaves_warn_note() {
        let mut f = fixture();
        orchestration_home(&f);
        let (_, created) = mutate!(&mut f, upsert_op(&f, provider("", "Kimi"), Some("sk-1")));
        let id = created.unwrap()[0].id.clone();
        f.keys.fail_delete = true;
        let (notes, result) = mutate!(
            &mut f,
            LibraryOp::Delete {
                expected_revision: fixture_revision(&f, &(id.clone())),
                id: id.clone()
            }
        );
        assert!(
            result.is_ok(),
            "keychain 删除失败不得让删除命令失败: {result:?}"
        );
        let hits: Vec<&String> = notes
            .iter()
            .filter(|n| n.contains("model_keychain_delete_failed"))
            .collect();
        assert_eq!(hits.len(), 1, "{notes:?}");
        assert!(hits[0].starts_with("warn "), "{hits:?}");
        assert!(hits[0].contains(&id), "{hits:?}");
    }

    /// m2:绑定 provider 的 keychain key 是否存在(只回存在与否,不回 key
    /// 本身)。
    #[test]
    fn entry_key_present_reports_existence_only() {
        let mut f = fixture();
        assert_eq!(entry_key_present("p_ab12cd34", &mut f.keys), Some(false));
        f.keys.map.insert(api_key_name("p_ab12cd34"), "sk-1".into());
        assert_eq!(entry_key_present("p_ab12cd34", &mut f.keys), Some(true));
        // 空白值 = 没有 key(与各 *_get 的 has_api_key 口径一致)。
        f.keys.map.insert(api_key_name("p_ab12cd34"), "   ".into());
        assert_eq!(entry_key_present("p_ab12cd34", &mut f.keys), Some(false));
        // keychain 读失败 → None(降级,不是 false 这个「确定没有」的断言)。
        f.keys.fail_get = true;
        assert_eq!(entry_key_present("p_ab12cd34", &mut f.keys), None);
    }

    /// M-8(2026-10-17 review):「绑定条目的 key」键名解析 —— legacy 载体
    /// 绑定(迁移没改写完的 `m_` 目标)经归宿 provider 的 `legacy_entry_id`
    /// 解析到 `p_` 键名(迁移已搬 key 并删旧键);新形状直查 provider id;
    /// 归宿缺失 / 库损坏回退目标 id(窄态不回归)。
    #[test]
    fn binding_key_target_resolves_legacy_carrier_to_provider() {
        let store = serde_json::json!({
            "version": 2,
            "providers": [
                { "id": "p_ab12cd34", "name": "ds",
                  "legacy_entry_id": "m_ab12cd34",
                  "openai": { "base_url": "https://a.example/v1" },
                  "models": [ { "id": "m1" } ] }
            ]
        })
        .as_object()
        .unwrap()
        .clone();
        // 新形状:目标 id 即 provider id。
        let new = Binding {
            provider_id: "p_ab12cd34".into(),
            model_id: Some("m1".into()),
            via_gateway: Some(true),
            kaya_managed: None,
            only_bound_model: false,
            global_takeover: false,
            legacy: false,
        };
        assert_eq!(binding_key_target(&store, &new), "p_ab12cd34");
        // legacy 载体:解析到归宿 provider 的 p_ id。
        let legacy = Binding {
            provider_id: "m_ab12cd34".into(),
            model_id: None,
            via_gateway: Some(true),
            kaya_managed: None,
            only_bound_model: false,
            global_takeover: false,
            legacy: true,
        };
        assert_eq!(binding_key_target(&store, &legacy), "p_ab12cd34");
        // 悬空 legacy 载体(归宿 provider 不在库):回退 m_ id 直查。
        let dangling = Binding {
            provider_id: "m_99999999".into(),
            ..legacy.clone()
        };
        assert_eq!(binding_key_target(&store, &dangling), "m_99999999");
        // 库损坏(providers 读不出):同样回退目标 id。
        let broken = serde_json::json!({ "version": 2, "providers": "oops" })
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(binding_key_target(&broken, &legacy), "m_ab12cd34");
    }

    /// n1:清掉最后一条绑定后删键,而不是留一个空的 bindings 对象。
    #[test]
    fn clearing_last_binding_removes_the_key() {
        let mut store = serde_json::Map::new();
        set_binding_v2(&mut store, "kimi-code", "p_ab12cd34", "m1", true);
        assert!(clear_binding(&mut store, "kimi-code"));
        assert!(!store.contains_key("bindings"), "空表应删键: {store:?}");
        assert!(bindings_of(&store).is_empty());
        assert!(bindings_shape_warning(&store).is_none());
        // 还有别的绑定时照常保留对象形状。
        let mut store = serde_json::Map::new();
        set_binding_v2(&mut store, "kimi-code", "p_ab12cd34", "m1", true);
        set_binding_v2(&mut store, "codex", "p_00000001", "m2", true);
        assert!(clear_binding(&mut store, "kimi-code"));
        assert_eq!(bindings_of(&store).len(), 1);
    }

    // —— §17.2:bindings 三形状解析 + via_gateway 回填 ——

    #[test]
    fn bindings_object_shape_parses_and_invalid_via_gateway_drops_the_pair() {
        // 三种形状共存:新对象 / 老对象 / 裸字符串;via 缺字段 / null 视同
        // 待回填(None)。
        let store = obj(r#"{"bindings":{
                "kimi-code":{"provider_id":"p_ab12cd34","model_id":"m1","via_gateway":true},
                "opencode":{"entry_id":"m_00000002","via_gateway":false},
                "codex":{"entry_id":"m_00000003"},
                "claude-code":"m_00000004"
            }}"#);
        let detail = bindings_detail_of(&store);
        assert_eq!(detail["kimi-code"].via_gateway, Some(true));
        assert!(!detail["kimi-code"].legacy, "新形状不是 legacy 载体");
        assert_eq!(detail["kimi-code"].model_id.as_deref(), Some("m1"));
        assert_eq!(detail["opencode"].via_gateway, Some(false));
        assert!(detail["opencode"].legacy, "老对象是 legacy 载体");
        assert_eq!(detail["codex"].via_gateway, None);
        assert_eq!(detail["claude-code"].via_gateway, None);
        assert!(bindings_shape_warning(&store).is_none());
        // id 映射视图不变(日志 / overview / 陈旧判定的消费口径)。
        assert_eq!(
            bindings_of(&store).get("kimi-code").map(String::as_str),
            Some("p_ab12cd34")
        );
        assert_eq!(
            bindings_of(&store).get("claude-code").map(String::as_str),
            Some("m_00000004")
        );
        // via_gateway 类型非法(字符串 / 数字)→ 整对丢弃 + shape warning
        // (部分合法的猜测比丢弃更危险:猜错开关方向会改写用户配置形态);
        // id 形状非法同样整对丢弃(新形状同口径)。
        for bad in [
            r#"{"bindings":{"kimi-code":{"entry_id":"m_ab12cd34","via_gateway":"yes"}}}"#,
            r#"{"bindings":{"kimi-code":{"entry_id":"m_ab12cd34","via_gateway":1}}}"#,
            r#"{"bindings":{"kimi-code":{"entry_id":"nope","via_gateway":true}}}"#,
            r#"{"bindings":{"kimi-code":{"via_gateway":true}}}"#,
            r#"{"bindings":{"kimi-code":{"provider_id":"p_ab12cd34","model_id":"m","via_gateway":"yes"}}}"#,
            r#"{"bindings":{"kimi-code":{"provider_id":"p_ab12cd34","model_id":"m","via_gateway":1}}}"#,
        ] {
            let store = obj(bad);
            assert!(bindings_of(&store).is_empty(), "input: {bad}");
            assert!(bindings_shape_warning(&store).is_some(), "input: {bad}");
        }
        // set_via_gateway:翻转既有绑定的开关字段;无绑定 → false(不凭空造)。
        let mut store = obj(r#"{"bindings":{"kimi-code":"m_ab12cd34"}}"#);
        assert!(set_via_gateway(&mut store, "kimi-code", true));
        assert!(
            !set_via_gateway(&mut store, "kimi-code", true),
            "同值不算改动"
        );
        assert!(!set_via_gateway(&mut store, "codex", true));
        assert_eq!(
            bindings_detail_of(&store)["kimi-code"].via_gateway,
            Some(true)
        );
        // legacy 载体翻转后仍写老对象形状(不混入新字段)。
        let v = serde_json::to_value(&store["bindings"]["kimi-code"]).unwrap();
        assert_eq!(v["entry_id"], "m_ab12cd34");
        assert!(v.get("provider_id").is_none(), "legacy 写回保持老形状: {v}");
    }

    /// §17.2 回填三分支(经 mutate,漏斗内 v1→v2 迁移之后 adopt_locked
    /// 内):① 网关未启用 + 磁盘非网关形态 → false;② config.json
    /// enabled=true → true(零打扰);③ enabled=false + 磁盘网关形态
    /// (crash 残留)→ true(保参与者语义)。回填后字段不再是 None;幂等
    /// (第二次 List 零改动零写盘,不再记 backfill 日志)。
    /// 2026-10-16(Task 6,Task 5 review 移交项 a):fixture 是**裸字符串**
    /// 老 binding —— 漏斗迁移先把它改写成新形状 `{provider_id, model_id}`
    /// (via_gateway 缺省),adopt 的回填必须照样命中(写回 via_gateway)。
    #[test]
    fn backfill_via_gateway_three_branches_and_idempotent() {
        const LIB: &str = r#"{"version":1,"entries":[{"id":"m_ab12cd34","name":"k",
            "openai":{"base_url":"https://api.kimi.com/coding/v1","model":"kimi-for-coding"}}],
            "bindings":{"kimi-code":"m_ab12cd34"}}"#;

        // 分支 ①:无网关 config(容错读 → enabled=false)+ 磁盘无配置 → false。
        let mut f = fixture();
        orchestration_home(&f);
        std::fs::write(&f.store, LIB).unwrap();
        let (notes, result) = mutate_gw!(&mut f, LibraryOp::List, &GatewaySyncMode::Disabled);
        assert!(result.is_ok(), "{result:?}");
        // 迁移先发生:库文件已是 v2,绑定已改写新形状(Task 5 矩阵 5)。
        let migrated = std::fs::read_to_string(&f.store).unwrap();
        let migrated_v: serde_json::Value = serde_json::from_str(&migrated).unwrap();
        assert_eq!(migrated_v["version"], 2, "漏斗内迁移先生效: {migrated}");
        let binding = &migrated_v["bindings"]["kimi-code"];
        let pid = binding["provider_id"].as_str().expect("新形状 provider_id");
        assert!(pid.starts_with("p_"), "迁移改写为新形状: {binding}");
        assert_eq!(binding["model_id"], "kimi-for-coding");
        assert_eq!(
            store_via_gateway(&f, "kimi-code"),
            Some(false),
            "via=None 的迁移改写绑定必须被回填"
        );
        assert!(
            notes
                .iter()
                .any(|n| n.starts_with("info") && n.contains("gateway_via_backfill")),
            "回填必须留 info 级 gateway_via_backfill: {notes:?}"
        );
        let after_first = std::fs::read_to_string(&f.store).unwrap();
        assert!(
            after_first.contains(r#""via_gateway": false"#),
            "回填落盘: {after_first}"
        );
        // 幂等:第二次 List 零改动(文件逐字不变、不再记 backfill)。
        let (notes, result) = mutate_gw!(&mut f, LibraryOp::List, &GatewaySyncMode::Disabled);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(std::fs::read_to_string(&f.store).unwrap(), after_first);
        assert!(
            !notes.iter().any(|n| n.contains("gateway_via_backfill")),
            "回填后字段不再是 None,不再重复回填: {notes:?}"
        );

        // 分支 ②:网关 enabled=true → 磁盘无配置也回填 true。
        let mut f = fixture();
        orchestration_home(&f);
        std::fs::write(&f.store, LIB).unwrap();
        let cfg = kaya_core::gateway::config::GatewayConfig {
            enabled: true,
            ..Default::default()
        };
        kaya_core::gateway::config::save_config(&f.home, &cfg).unwrap();
        let (_notes, result) = mutate_gw!(&mut f, LibraryOp::List, &GatewaySyncMode::Disabled);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(true));

        // 分支 ③:enabled=false + 磁盘配置是网关形态(crash 残留)→ true。
        let mut f = fixture();
        orchestration_home(&f);
        std::fs::write(&f.store, LIB).unwrap();
        apply_for(
            &f,
            "kimi-code",
            "http://127.0.0.1:19737",
            "kayagw_kimi-code_0123456789abcdef",
            "kaya/m_ab12cd34",
        );
        let (_notes, result) = mutate_gw!(&mut f, LibraryOp::List, &GatewaySyncMode::Disabled);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(true));
    }

    /// T11 review 收口(读路径 mode 漏接)的 v2 平移:读路径
    /// (`agents_model_config_get` → `adopt_binding_for`)在 ForeignOwned 下
    /// 不得 un-apply 写配置 —— 悬空绑定保留(归 owner 的循环收敛),配置
    /// 逐字不变;对照 Disabled → 正常 un-apply + 清绑定。
    #[test]
    fn adopt_binding_for_foreign_owned_skips_dangling_reconcile() {
        let mut f = fixture();
        let home = orchestration_home(&f);
        let (pid, model_id) = bound_fixture(
            &mut f,
            "kimi-code",
            KIMI_BASE,
            "kimi-for-coding",
            Some("sk-real"),
        );
        // 悬空:绕过 mutate 直接改库文件删掉 provider,绑定仍在。
        let text = std::fs::read_to_string(&f.store).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        std::fs::write(
            &f.store,
            serde_json::to_string_pretty(&serde_json::json!({
                "version": v["version"],
                "providers": [],
                "bindings": v["bindings"],
            }))
            .unwrap(),
        )
        .unwrap();
        let cfg_before = agent_config_text(&f, "kimi-code");
        assert!(!cfg_before.is_empty(), "fixture 必须先有 kaya 配置");

        let (binding, _notes, changed) =
            adopt_binding_for(&f.store, &home, "kimi-code", &f.keys, || {
                GatewaySyncMode::ForeignOwned
            });
        assert_eq!(
            binding.as_deref(),
            Some(pid.as_str()),
            "ForeignOwned:绑定保留(归 owner 的循环收敛)"
        );
        assert!(!changed, "ForeignOwned:无绑定变更");
        assert_eq!(
            agent_config_text(&f, "kimi-code"),
            cfg_before,
            "ForeignOwned:配置逐字不变(不参与写配置)"
        );

        // 对照组:同现场的 Disabled → 悬空收敛照常(un-apply + 清绑定)。
        let (binding, _notes, changed) =
            adopt_binding_for(&f.store, &home, "kimi-code", &f.keys, || {
                GatewaySyncMode::Disabled
            });
        assert_eq!(binding, None, "Disabled:悬空绑定被清");
        assert!(changed, "Disabled:清绑定是绑定变更(M-b 推送信号)");
        assert_eq!(model_id, "kimi-for-coding");
    }

    // —— 绑定是唯一写入点(§3.4):Bind 校验(provider + model,2026-10-16
    //    Task 6;model 级校验原计划 Task 7,与 Bind 换形一并落地)——

    /// provider 不存在 → Err,且**已有绑定不被改动**(规格 §3.4 校验 1)。
    #[test]
    fn bind_rejects_unknown_provider_and_keeps_previous_binding() {
        let mut f = fixture();
        orchestration_home(&f);
        let created = upsert(
            &mut f,
            kimi_provider("", KIMI_BASE, "kimi-for-coding"),
            Some("sk-1"),
        )
        .unwrap();
        let id = created[0].id.clone();
        mutate!(&mut f, bind_op("kimi-code", &id, "kimi-for-coding"))
            .1
            .unwrap();

        let (_, result) = mutate!(
            &mut f,
            bind_op("kimi-code", "p_deadbeef", "kimi-for-coding"),
        );

        let err = result.unwrap_err();
        assert!(err.contains("model_provider_not_found:"), "got: {err}");
        assert_eq!(
            store_bindings(&f, "kimi-code").as_deref(),
            Some(id.as_str()),
            "校验失败不得改动已有绑定"
        );
    }

    /// provider 缺本 agent 协议端点 → Err + 不落绑定(§3.4 校验 3):
    /// claude-code 只认 anthropic 端点(不回退,kimi_provider 只有 openai
    /// 端点)。
    #[test]
    fn bind_rejects_provider_without_agent_protocol_endpoint() {
        let mut f = fixture();
        orchestration_home(&f);
        let created = upsert(
            &mut f,
            kimi_provider("", KIMI_BASE, "kimi-for-coding"),
            Some("sk-1"),
        )
        .unwrap();
        let id = created[0].id.clone();

        let (_, result) = mutate!(&mut f, bind_op("claude-code", &id, "kimi-for-coding"));

        let err = result.unwrap_err();
        assert!(
            err.contains("model_provider_no_endpoint:anthropic"),
            "got: {err}"
        );
        assert_eq!(store_bindings(&f, "claude-code"), None);
        assert!(
            !agent_config_path(&f, "claude-code").exists(),
            "校验失败不得写 agent 配置文件"
        );
        // 对照:同一 provider 在 openai 协议的 agent 上是合法绑定(codex 另有
        // wire 声明门,见 bind_codex_requires_responses_wire_declaration)。
        assert!(
            mutate!(&mut f, bind_op("kimi-code", &id, "kimi-for-coding"))
                .1
                .is_ok()
        );
        // 模型归属只有 openai 的模型对 claude-code 同样被拒(protocols 不
        // 覆盖;即便 provider 加了 anthropic 端点也一样)。
        let mut p = kimi_provider("", "https://api.kimi.com/anthropic-host", "kimi-for-coding");
        p.anthropic = Some(ep2("https://api.kimi.com/anthropic"));
        let id2 = upsert(&mut f, p, None).unwrap().last().unwrap().id.clone();
        let (_, result) = mutate!(&mut f, bind_op("claude-code", &id2, "kimi-for-coding"));
        let err = result.unwrap_err();
        assert!(
            err.starts_with("model_provider_model_protocol:"),
            "protocols 不覆盖必须拒: {err}"
        );
    }

    /// codex 绑定门 = **可服务切片**规则(2026-11-21 Responses→Chat 契约,
    /// 替代旧 wire 声明门):Chat-only provider(openai wire=chat 缺省 /
    /// 仅 provider.chat)经 Responses→Chat 适配**可建真实绑定**;原生
    /// responses / both 仍可绑;模型停用、protocols 不覆盖的明确错误不变;
    /// 手改库造成的「true 但无 Chat 切片」非法组合不得偷偷回原生 Responses,
    /// 报 `model_provider_no_endpoint:responses`。
    #[test]
    fn bind_codex_requires_responses_wire_declaration() {
        let mut f = fixture();
        orchestration_home(&f);
        // —— 正样本 1:openai wire 缺省(= chat)的 Chat-only provider ——
        let chat_default = upsert(
            &mut f,
            kimi_provider("", KIMI_BASE, "kimi-for-coding"),
            Some("sk-1"),
        )
        .unwrap()[0]
            .id
            .clone();
        let (_, result) = mutate!(&mut f, bind_op("codex", &chat_default, "kimi-for-coding"));
        assert!(
            result.is_ok(),
            "wire=chat 的 Chat-only provider 必须可绑: {result:?}"
        );
        assert_eq!(
            store_bindings(&f, "codex").as_deref(),
            Some(chat_default.as_str()),
            "必须建真实绑定(不是只过函数谓词)"
        );
        assert_eq!(
            store_binding_model(&f, "codex").as_deref(),
            Some("kimi-for-coding")
        );
        assert_eq!(
            store_via_gateway(&f, "codex"),
            Some(true),
            "新绑定默认 via_gateway=true"
        );
        // —— 正样本 2:仅 provider.chat(无 openai 切片)——
        let mut p = provider("", "DeepSeek Chat");
        p.anthropic = None;
        p.openai = None;
        p.chat = Some(chat_ep2());
        p.models = vec![model("deepseek-chat", &["chat"])];
        let chat_only = upsert(&mut f, p, Some("sk-chat"))
            .unwrap()
            .last()
            .unwrap()
            .id
            .clone();
        let (_, result) = mutate!(&mut f, bind_op("codex", &chat_only, "deepseek-chat"));
        assert!(
            result.is_ok(),
            "仅 chat 端点的 provider 必须可绑: {result:?}"
        );
        assert_eq!(
            store_bindings(&f, "codex").as_deref(),
            Some(chat_only.as_str())
        );
        assert_eq!(
            store_binding_model(&f, "codex").as_deref(),
            Some("deepseek-chat")
        );
        // —— 正样本 3:原生 responses / both 仍可绑(独立端点过查重)——
        for wire in ["responses", "both"] {
            let mut p = kimi_provider("", &format!("https://{wire}.example/v1"), "kimi-for-coding");
            p.openai.as_mut().unwrap().wire = wire.into();
            let id = upsert(&mut f, p, Some("sk-1"))
                .unwrap()
                .last()
                .unwrap()
                .id
                .clone();
            assert!(
                mutate!(&mut f, bind_op("codex", &id, "kimi-for-coding"))
                    .1
                    .is_ok(),
                "wire={wire} 必须可绑"
            );
        }
        // —— 负样本 1:模型停用 → 明确错误不变 ——
        let mut p = kimi_provider("", "https://disabled.example/v1", "off-model");
        p.models[0].enabled = false;
        let id = upsert(&mut f, p, Some("sk-1"))
            .unwrap()
            .last()
            .unwrap()
            .id
            .clone();
        let err = mutate!(&mut f, bind_op("codex", &id, "off-model"))
            .1
            .unwrap_err();
        assert!(
            err.starts_with("model_provider_model_disabled:"),
            "got: {err}"
        );
        // —— 负样本 2:模型 protocols 不覆盖 openai → 明确错误不变 ——
        let mut p = kimi_provider("", "https://proto.example/v1", "anthropic-only");
        p.models[0].protocols = vec!["anthropic".into()];
        let id = upsert(&mut f, p, Some("sk-1"))
            .unwrap()
            .last()
            .unwrap()
            .id
            .clone();
        let err = mutate!(&mut f, bind_op("codex", &id, "anthropic-only"))
            .1
            .unwrap_err();
        assert!(
            err.starts_with("model_provider_model_protocol:"),
            "got: {err}"
        );
        // —— 负样本 3:手改库「responses_via_chat=true 但无 Chat 切片」——
        // 选路不得偷偷回原生 Responses:无精确切片 → 固定 sentinel。
        let mut p = kimi_provider("p_0bad0001", "https://handedit.example/v1", "flagged");
        p.openai.as_mut().unwrap().wire = "responses".into();
        let mut value = serde_json::to_value(&p).unwrap();
        value["models"][0]["responses_via_chat"] = serde_json::json!(true);
        std::fs::write(
            &f.store,
            serde_json::to_string_pretty(&serde_json::json!({
                "version": 2,
                "providers": [value],
            }))
            .unwrap(),
        )
        .unwrap();
        let err = mutate!(&mut f, bind_op("codex", "p_0bad0001", "flagged"))
            .1
            .unwrap_err();
        assert_eq!(err, "model_provider_no_endpoint:responses");
        assert_eq!(store_bindings(&f, "codex"), None, "非法组合不得落绑定");
    }

    /// 2026-09-13 review 的 v2 平移:绑定门的协议可用性与(未来的 v2)sync /
    /// 前端同口径 —— 仅 chat 端点(anthropic / openai 都缺)的 provider 在
    /// openai 协议 agent(kimi-code)上是合法绑定(回退 chat);codex 自
    /// 2026-11-21 起同样可绑(chat 回退经 Responses→Chat 适配服务)。
    #[test]
    fn bind_chat_only_provider_falls_back_for_openai_protocol_agents() {
        let mut f = fixture();
        orchestration_home(&f);
        let mut p = provider("", "DeepSeek Chat");
        p.anthropic = None;
        p.openai = None;
        p.chat = Some(chat_ep2());
        p.models = vec![model("deepseek-chat", &["chat"])];
        let id = upsert(&mut f, p, Some("sk-chat")).unwrap()[0].id.clone();

        // kimi-code(openai 协议):chat 回退 → 绑定成功,落新形状。
        let (_, result) = mutate!(&mut f, bind_op("kimi-code", &id, "deepseek-chat"));
        assert!(result.is_ok(), "chat 回退必须可绑: {result:?}");
        assert_eq!(
            store_bindings(&f, "kimi-code").as_deref(),
            Some(id.as_str())
        );
        assert_eq!(
            store_binding_model(&f, "kimi-code").as_deref(),
            Some("deepseek-chat")
        );
        assert_eq!(
            store_via_gateway(&f, "kimi-code"),
            Some(true),
            "新绑定默认 via_gateway=true"
        );

        // codex 边界(2026-11-21 新契约):chat 回退经 Responses→Chat 适配
        // 同样可建真实绑定 —— Chat-only 模型可以设为 Codex 默认模型。
        let (_, result) = mutate!(&mut f, bind_op("codex", &id, "deepseek-chat"));
        assert!(
            result.is_ok(),
            "chat-only provider 对 codex 必须可绑: {result:?}"
        );
        assert_eq!(store_bindings(&f, "codex").as_deref(), Some(id.as_str()));
        assert_eq!(
            store_binding_model(&f, "codex").as_deref(),
            Some("deepseek-chat")
        );
        assert_eq!(store_via_gateway(&f, "codex"), Some(true));
    }

    /// `responses_via_chat` 落盘契约(2026-11-21):旧输入(不带键)保存后
    /// 库文件**不写**该键(旧库零字节变化);用不引用新字段的 JSON 构造
    /// 置 `true` → upsert 后落盘保留、读回仍为 true;置回 `false` → 清除
    /// 该键;不带键的 JSON 反序列化(旧读法)合法。
    #[test]
    fn responses_via_chat_persists_true_and_clears_false() {
        let mut f = fixture();
        orchestration_home(&f);
        // 旧输入(构造路径不引用新字段)→ 保存后无该键。
        let p = kimi_provider("", "https://legacy.example/v1", "m1");
        let saved = upsert(&mut f, p, Some("sk-1")).unwrap();
        let v = serde_json::to_value(&saved[0]).unwrap();
        assert!(
            v["models"][0].get("responses_via_chat").is_none(),
            "缺省不得落盘: {v}"
        );
        // 旧读法:无键 JSON 反序列化合法(缺省 false),序列化仍无键。
        let mut bare: ModelProvider = serde_json::from_value(v.clone()).unwrap();
        let roundtrip = serde_json::to_value(&bare).unwrap();
        assert!(roundtrip["models"][0].get("responses_via_chat").is_none());

        // JSON 构造置 true(不经 struct 字段)→ upsert → 落盘保留。
        let mut value = v;
        value["models"][0]["responses_via_chat"] = serde_json::json!(true);
        let edited: ModelProvider = serde_json::from_value(value).unwrap();
        bare = edited;
        let saved = upsert(&mut f, bare, None).unwrap();
        assert_eq!(
            serde_json::to_value(&saved[0]).unwrap()["models"][0]["responses_via_chat"],
            true,
            "显式 true 必须落盘"
        );
        // 盘上文件里也有键(持久化,不只是读路径投影)。
        let on_disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&f.store).unwrap()).unwrap();
        assert_eq!(
            on_disk["providers"][0]["models"][0]["responses_via_chat"],
            true
        );

        // false 清除该键(回到缺省形态)。
        let mut value = serde_json::to_value(&saved[0]).unwrap();
        value["models"][0]["responses_via_chat"] = serde_json::json!(false);
        let edited: ModelProvider = serde_json::from_value(value).unwrap();
        let saved = upsert(&mut f, edited, None).unwrap();
        assert!(
            serde_json::to_value(&saved[0]).unwrap()["models"][0]
                .get("responses_via_chat")
                .is_none(),
            "false 必须清除该键"
        );
    }

    /// `responses_via_chat` 写入校验(2026-11-21):普通供应商显式 `true`
    /// 但无可用 Chat 切片(openai wire=responses 且无 chat 端点)或模型
    /// protocols 不覆盖 openai 时,保存拒绝固定 sentinel
    /// `model_provider_responses_via_chat_unavailable`(前端据此提示
    /// 「关闭选项或补 Chat 端点」)。
    #[test]
    fn responses_via_chat_save_requires_chat_slice_and_openai_coverage() {
        let mut f = fixture();
        orchestration_home(&f);
        // true + openai wire=responses(原生)+ 无 chat 端点 → 拒。
        let mut p = kimi_provider("", "https://native-only.example/v1", "m1");
        p.openai.as_mut().unwrap().wire = "responses".into();
        let mut value = serde_json::to_value(&p).unwrap();
        value["models"][0]["responses_via_chat"] = serde_json::json!(true);
        let edited: ModelProvider = serde_json::from_value(value).unwrap();
        let err = upsert(&mut f, edited, Some("sk-1")).unwrap_err();
        assert_eq!(err, "model_provider_responses_via_chat_unavailable");

        // true + 唯一 Chat 端点(chat)停用 → 同样拒(停用视同缺席;
        // openai wire=responses,openai 自身不覆盖 Chat)。
        let mut p = kimi_provider("", "https://chat-disabled.example/v1", "m2");
        p.openai.as_mut().unwrap().wire = "responses".into();
        p.chat = Some(ChatEndpointV2 {
            base_url: "https://chat-disabled.example/chat".into(),
            reasoning_model: None,
            thinking: "auto".into(),
            max_context_messages: None,
            enabled: false,
        });
        let mut value = serde_json::to_value(&p).unwrap();
        value["models"][0]["responses_via_chat"] = serde_json::json!(true);
        let edited: ModelProvider = serde_json::from_value(value).unwrap();
        let err = upsert(&mut f, edited, Some("sk-1")).unwrap_err();
        assert_eq!(err, "model_provider_responses_via_chat_unavailable");

        // true + 模型 protocols 不覆盖 openai → 拒。
        let mut p = kimi_provider("", "https://no-coverage.example/v1", "m3");
        p.models[0].protocols = vec!["anthropic".into()];
        let mut value = serde_json::to_value(&p).unwrap();
        value["models"][0]["responses_via_chat"] = serde_json::json!(true);
        let edited: ModelProvider = serde_json::from_value(value).unwrap();
        let err = upsert(&mut f, edited, Some("sk-1")).unwrap_err();
        assert_eq!(err, "model_provider_responses_via_chat_unavailable");

        // 对照:同形状但带可用 chat 端点 → 保存成功且保留 true。
        let mut p = kimi_provider("", "https://with-chat.example/v1", "m4");
        p.openai.as_mut().unwrap().wire = "responses".into();
        p.chat = Some(ChatEndpointV2 {
            base_url: "https://with-chat.example/chat".into(),
            reasoning_model: None,
            thinking: "auto".into(),
            max_context_messages: None,
            enabled: true,
        });
        let mut value = serde_json::to_value(&p).unwrap();
        value["models"][0]["responses_via_chat"] = serde_json::json!(true);
        let edited: ModelProvider = serde_json::from_value(value).unwrap();
        let saved = upsert(&mut f, edited, Some("sk-1")).unwrap();
        assert_eq!(
            serde_json::to_value(&saved[0]).unwrap()["models"][0]["responses_via_chat"],
            true
        );
    }

    /// model 级校验(Task 7 随 Bind 换形一并落地):model_id 必须在
    /// provider.models 里、enabled、且 protocols 覆盖该 agent 协议(空
    /// protocols = 缺省全可用;openai 族接受 "chat" 归属)。
    #[test]
    fn bind_validates_model_membership_enabled_and_protocols() {
        let mut f = fixture();
        orchestration_home(&f);
        let mut p = kimi_provider("", KIMI_BASE, "kimi-for-coding");
        p.models.push(model("kimi-k2", &["openai"]));
        p.models.push({
            let mut m = model("disabled-model", &["openai"]);
            m.enabled = false;
            m
        });
        p.models.push(model("chat-only-model", &["chat"]));
        let id = upsert(&mut f, p, Some("sk-1")).unwrap()[0].id.clone();

        // 不存在的 model → Err,不落绑定。
        let (_, result) = mutate!(&mut f, bind_op("kimi-code", &id, "no-such-model"));
        let err = result.unwrap_err();
        assert!(
            err.starts_with("model_provider_model_not_found:"),
            "got: {err}"
        );
        assert_eq!(store_bindings(&f, "kimi-code"), None);
        // 停用的 model → Err。
        let (_, result) = mutate!(&mut f, bind_op("kimi-code", &id, "disabled-model"));
        let err = result.unwrap_err();
        assert!(
            err.starts_with("model_provider_model_disabled:"),
            "got: {err}"
        );
        // protocols 不覆盖(anthropic-only 模型绑 openai 协议 agent)→ Err。
        let mut f2 = fixture();
        orchestration_home(&f2);
        let mut p2 = provider("", "Kimi");
        p2.models = vec![model("kimi-for-coding", &["anthropic"])];
        let id2 = upsert(&mut f2, p2, None).unwrap()[0].id.clone();
        let (_, result) = mutate!(&mut f2, bind_op("kimi-code", &id2, "kimi-for-coding"));
        let err = result.unwrap_err();
        assert!(
            err.starts_with("model_provider_model_protocol:"),
            "got: {err}"
        );
        // 空 protocols(缺省 = 全部启用端点)→ 可绑。
        let mut p3 = provider("", "Kimi Default");
        p3.anthropic = Some(ep2("https://api.kimi.com/anthropic-2"));
        p3.openai = Some(ep2("https://api.kimi.com/v1-2"));
        p3.models = vec![ProviderModel {
            id: "anywhere".into(),
            vision: None,
            enabled: true,
            responses_via_chat: false,
            source: "manual".into(),
            protocols: Vec::new(),
            slug: None,
            context_window: None,
            max_output_tokens: None,
            display_name: None,
            capabilities: Vec::new(),
            thinking: None,
            effective_thinking: None,
            thinking_efforts: Vec::new(),
            thinking_default: None,
            effective_thinking_efforts: Vec::new(),
        }];
        let id3 = upsert(&mut f2, p3, None)
            .unwrap()
            .last()
            .unwrap()
            .id
            .clone();
        assert!(mutate!(&mut f2, bind_op("kimi-code", &id3, "anywhere"))
            .1
            .is_ok());
        // chat 归属模型对 openai 族可绑(chat 回退同口径)—— 第一 fixture 的
        // chat-only-model 走这里(provider 有启用 openai 端点)。
        assert!(mutate!(&mut f, bind_op("opencode", &id, "chat-only-model"))
            .1
            .is_ok());
        // 同 provider 多模型:每个 agent 各绑各的,绑定互不干扰。
        assert!(mutate!(&mut f, bind_op("kimi-code", &id, "kimi-k2"))
            .1
            .is_ok());
        assert_eq!(
            store_binding_model(&f, "kimi-code").as_deref(),
            Some("kimi-k2")
        );
    }

    /// agent 不受支持 → Err + 不落绑定(§3.4 校验 2)。
    #[test]
    fn bind_rejects_unsupported_agent() {
        let mut f = fixture();
        orchestration_home(&f);
        let created = upsert(
            &mut f,
            kimi_provider("", KIMI_BASE, "kimi-for-coding"),
            Some("sk-1"),
        )
        .unwrap();
        let id = created[0].id.clone();

        let (_, result) = mutate!(&mut f, bind_op("unknown-agent", &id, "kimi-for-coding"));

        let err = result.unwrap_err();
        assert!(err.contains("model_agent_unsupported:"), "got: {err}");
        let text = std::fs::read_to_string(&f.store).unwrap_or_default();
        assert!(
            !text.contains("unknown-agent"),
            "不受支持的 agent 不得落绑定: {text}"
        );
    }

    /// 2026-10-15 发版 review round-1 A1 的 v2 平移:重绑**同一
    /// provider+model** 保留既有 via_gateway(via=false 是用户显式退出网关,
    /// 再点「使用」不应静默接回);换 model / 换 provider 仍按新绑定默认
    /// via=true。
    #[test]
    fn rebind_same_provider_model_preserves_via_gateway() {
        let mut f = fixture();
        orchestration_home(&f);
        let mut p = kimi_provider("", KIMI_BASE, "kimi-for-coding");
        p.models.push(model("kimi-k2", &["openai"]));
        let id_a = upsert(&mut f, p, Some("sk-real")).unwrap()[0].id.clone();
        let id_b = upsert(
            &mut f,
            kimi_provider("p_bbbb0002", "https://b.example/v1", "model-b"),
            Some("sk-b"),
        )
        .unwrap()
        .last()
        .unwrap()
        .id
        .clone();

        mutate!(&mut f, bind_op("kimi-code", &id_a, "kimi-for-coding"))
            .1
            .unwrap();
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(true));

        // 显式退出网关。
        let (_n, r) = mutate!(
            &mut f,
            LibraryOp::SetViaGateway {
                agent_id: "kimi-code".into(),
                via_gateway: false,
            },
        );
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(false));

        // 重绑同一 provider+model → via 保留 false(不静默接回网关)。
        let (_n, r) = mutate!(&mut f, bind_op("kimi-code", &id_a, "kimi-for-coding"));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(
            store_via_gateway(&f, "kimi-code"),
            Some(false),
            "重绑同 provider+model 不得扳回 via=true"
        );

        // 同 provider 换 model → 新绑定默认 via=true。
        let (_n, r) = mutate!(&mut f, bind_op("kimi-code", &id_a, "kimi-k2"));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(true));

        // 退出后换 provider 绑定 → 新绑定默认 via=true。
        let (_n, r) = mutate!(
            &mut f,
            LibraryOp::SetViaGateway {
                agent_id: "kimi-code".into(),
                via_gateway: false,
            },
        );
        assert!(r.is_ok(), "{r:?}");
        let (_n, r) = mutate!(&mut f, bind_op("kimi-code", &id_b, "model-b"));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(true));
        assert_eq!(
            store_binding_model(&f, "kimi-code").as_deref(),
            Some("model-b")
        );
    }

    /// §17.3:SetViaGateway 置位 + 落盘(Task 6 过渡态:配置收敛待 Task 8,
    /// 这里钉库文件语义)。无绑定 → Err(model_agent_not_bound sentinel)。
    #[test]
    fn set_via_gateway_flips_switch_and_persists() {
        let mut f = fixture();
        orchestration_home(&f);
        let created = upsert(
            &mut f,
            kimi_provider("", KIMI_BASE, "kimi-for-coding"),
            Some("sk-real"),
        )
        .unwrap();
        let id = created[0].id.clone();
        let via_op = |agent_id: &str, via: bool| LibraryOp::SetViaGateway {
            agent_id: agent_id.to_string(),
            via_gateway: via,
        };

        let (_notes, result) = mutate!(&mut f, bind_op("kimi-code", &id, "kimi-for-coding"));
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(true));

        // 置 false → 落盘;置 true(重新接入)→ 落盘。往返幂等。
        let (_notes, result) = mutate!(&mut f, via_op("kimi-code", false));
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(false));
        let (_notes, result) = mutate!(&mut f, via_op("kimi-code", true));
        assert!(result.is_ok(), "重新接入: {result:?}");
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(true));

        // 无绑定 → Err(sentinel 供前端本地化),库不动。
        let (_notes, result) = mutate!(&mut f, via_op("opencode", true));
        let err = result.expect_err("无绑定必须 Err");
        assert!(err.starts_with("model_agent_not_bound:"), "{err}");
        assert_eq!(store_via_gateway(&f, "opencode"), None);
    }

    /// 2026-10-19(Task 2):`SetModelScope` 置位 + 落盘。false **不落盘**
    /// (`skip_serializing_if` 口径:老绑定 / 默认形态零新键),true 写盘;
    /// 重绑同一 provider+model 保留开关(与 via_gateway 同口径);无绑定 →
    /// Err(model_agent_not_bound sentinel)。
    #[test]
    fn set_model_scope_persists_false_omitted_and_true_written() {
        let mut f = fixture();
        orchestration_home(&f);
        let created = upsert(
            &mut f,
            kimi_provider("", KIMI_BASE, "kimi-for-coding"),
            Some("sk-real"),
        )
        .unwrap();
        let id = created[0].id.clone();
        let scope_op = |agent_id: &str, only: bool| LibraryOp::SetModelScope {
            agent_id: agent_id.to_string(),
            only_bound_model: only,
        };

        let (_notes, result) = mutate!(&mut f, bind_op("kimi-code", &id, "kimi-for-coding"));
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(
            store_only_bound_model(&f, "kimi-code"),
            None,
            "新绑定默认 false 必须不落盘"
        );

        // true → 写盘。
        let (_notes, result) = mutate!(&mut f, scope_op("kimi-code", true));
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(store_only_bound_model(&f, "kimi-code"), Some(true));

        // 重绑同一 provider+model → 开关保留(不静默扳回 false)。
        let (_notes, result) = mutate!(&mut f, bind_op("kimi-code", &id, "kimi-for-coding"));
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(
            store_only_bound_model(&f, "kimi-code"),
            Some(true),
            "重绑同 provider+model 不得丢失 only_bound_model"
        );

        // false → 键从盘上消失(不是写 false)。
        let (_notes, result) = mutate!(&mut f, scope_op("kimi-code", false));
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(
            store_only_bound_model(&f, "kimi-code"),
            None,
            "false 必须省略而不是写 false"
        );

        // 无绑定 → Err(sentinel 供前端本地化),库不动。
        let (_notes, result) = mutate!(&mut f, scope_op("opencode", true));
        let err = result.expect_err("无绑定必须 Err");
        assert!(err.starts_with("model_agent_not_bound:"), "{err}");
        assert_eq!(store_only_bound_model(&f, "opencode"), None);
    }

    /// 2026-10-19(全量模型目录 Task 13,spec §7.4):`SetGlobalTakeover` 置位 +
    /// 落盘。只对 codex 生效(其它 agent → `model_agent_unsupported` sentinel);
    /// 无绑定 → `model_agent_not_bound`;false **不落盘**(缺省形态,与
    /// only_bound_model 同 `skip_serializing_if` 口径);重绑同一
    /// provider+model 保留开关。
    #[test]
    fn set_global_takeover_persists_for_codex_and_rejects_others() {
        let mut f = fixture();
        orchestration_home(&f);
        // codex 绑定需要 Responses 能力声明(responses / both wire)。
        let mut p = kimi_provider("", "https://both.example/v1", "kimi-for-coding");
        p.openai.as_mut().unwrap().wire = "both".into();
        let id = upsert(&mut f, p, Some("sk-1")).unwrap()[0].id.clone();
        let takeover_op = |agent_id: &str, enabled: bool| LibraryOp::SetGlobalTakeover {
            agent_id: agent_id.to_string(),
            enabled,
        };

        let (_notes, result) = mutate!(&mut f, bind_op("codex", &id, "kimi-for-coding"));
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(
            store_global_takeover(&f, "codex"),
            None,
            "新绑定默认 false 必须不落盘"
        );

        // true → 写盘。
        let (_notes, result) = mutate!(&mut f, takeover_op("codex", true));
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(store_global_takeover(&f, "codex"), Some(true));

        // 重绑同一 provider+model → 开关保留(不静默扳回 false)。
        let (_notes, result) = mutate!(&mut f, bind_op("codex", &id, "kimi-for-coding"));
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(
            store_global_takeover(&f, "codex"),
            Some(true),
            "重绑同 provider+model 不得丢失 global_takeover"
        );

        // false → 键从盘上消失(不是写 false)。
        let (_notes, result) = mutate!(&mut f, takeover_op("codex", false));
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(
            store_global_takeover(&f, "codex"),
            None,
            "false 必须省略而不是写 false"
        );

        // 其它 agent(有绑定也一样)→ model_agent_unsupported。
        let (_notes, result) = mutate!(&mut f, bind_op("kimi-code", &id, "kimi-for-coding"));
        assert!(result.is_ok(), "got: {result:?}");
        let (_notes, result) = mutate!(&mut f, takeover_op("kimi-code", true));
        let err = result.expect_err("非 codex 必须 Err");
        assert!(err.starts_with("model_agent_unsupported:"), "got: {err}");
        let text = std::fs::read_to_string(&f.store).unwrap_or_default();
        assert!(
            !text.contains("global_takeover"),
            "拒写路径不得落键: {text}"
        );

        // 无绑定 codex → model_agent_not_bound。
        let mut f2 = fixture();
        orchestration_home(&f2);
        let (_notes, result) = mutate!(&mut f2, takeover_op("codex", true));
        let err = result.expect_err("无绑定必须 Err");
        assert!(err.starts_with("model_agent_not_bound:"), "{err}");
    }

    // —— 显式解绑(§3.4):un-apply 目标 agent + 清绑定 ——

    /// 显式解绑:un-apply 目标 agent + 清绑定;provider 与其它 agent 的
    /// 绑定与配置逐字不动。
    #[test]
    fn unbind_unapplies_and_clears_only_target() {
        let mut f = fixture();
        orchestration_home(&f);
        let mut p = kimi_provider("", KIMI_BASE, "kimi-for-coding");
        p.openai.as_mut().unwrap().wire = "both".into();
        let id = upsert(&mut f, p, Some("sk-1")).unwrap()[0].id.clone();
        // codex + kimi-code 都绑到同一 provider(Active 快照下 Bind 即收敛
        // 出网关形态配置,2026-10-16 Task 8 起 sync 恢复,无需手工落配置)。
        let gw = gw_active(&["codex", "kimi-code"]);
        mutate_gw!(&mut f, bind_op("codex", &id, "kimi-for-coding"), &gw)
            .1
            .unwrap();
        mutate_gw!(&mut f, bind_op("kimi-code", &id, "kimi-for-coding"), &gw)
            .1
            .unwrap();
        assert!(
            agent_config_text(&f, "kimi-code").contains("127.0.0.1:19737"),
            "前置:Bind 已收敛出网关形态"
        );

        let (notes, result) = mutate_gw!(&mut f, unbind_op("codex"), &gw);

        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(result.unwrap().len(), 1, "provider 本身不动");
        assert_eq!(store_bindings(&f, "codex"), None);
        assert_eq!(
            store_bindings(&f, "kimi-code").as_deref(),
            Some(id.as_str())
        );
        // 2026-09-13 review:成功解绑必须留审计轨迹 —— 编排用 unbind 返回的
        // 目标 id 补一条与 sync 同形状的 agent_model_sync/unapplied 记录。
        assert!(
            notes.iter().any(|n| n.contains("agent_model_sync")
                && n.contains("\"action\":\"unapplied\"")
                && n.contains("\"agent_id\":\"codex\"")
                && n.contains(&format!("\"provider_id\":\"{id}\""))),
            "成功解绑必须补 agent_model_sync/unapplied 日志: {notes:?}"
        );
        assert!(
            !agent_config_text(&f, "codex").contains("127.0.0.1"),
            "目标 agent 的 kaya 配置必须退出: {}",
            agent_config_text(&f, "codex")
        );
        assert!(
            agent_config_text(&f, "kimi-code").contains("127.0.0.1:19737"),
            "其它 agent 的绑定与配置逐字不动"
        );
    }

    /// 未绑定 → 幂等 no-op:不报错、不写 agent 配置(无 .bak)、不产生解绑
    /// 审计日志。
    #[test]
    fn unbind_without_binding_is_idempotent() {
        let mut f = fixture();
        orchestration_home(&f);
        let (notes, result) = mutate!(&mut f, unbind_op("codex"));
        assert!(result.is_ok(), "got: {result:?}");
        assert!(
            !notes.iter().any(|n| n.contains("agent_model_sync")),
            "幂等 no-op 不得产生 agent_model_sync 审计日志: {notes:?}"
        );
        assert!(
            !agent_config_backup_path(&f, "codex").exists(),
            "未绑定解绑不得写 agent 配置"
        );
        assert!(mutate!(&mut f, unbind_op("codex")).1.is_ok());
    }

    /// 不支持的 agent → Err(与 Bind 同款校验)。
    #[test]
    fn unbind_rejects_unsupported_agent() {
        let mut f = fixture();
        orchestration_home(&f);
        let (_, result) = mutate!(&mut f, unbind_op("unknown-agent"));
        assert!(result.unwrap_err().contains("model_agent_unsupported:"));
    }

    /// 2026-10-21 review Important-2(a):显式解绑必须摘除该 agent 的陈旧
    /// 投影诊断 —— 解绑后 sync_agent 再也不会为它跑,诊断不清会挂到进程
    /// 结束(`gateway_get_status.projection_diag` 持续显示已解绑 agent)。
    /// 哨兵值(`included = usize::MAX`)是真实投影永远到不了的数,断言
    /// 「被摘除」而非「恰好不在」—— 并行用例若恰好重写同 agent 的诊断
    /// 也不会造成假绿 / 假红。
    #[test]
    fn unbind_clears_stale_projection_diag() {
        let mut f = fixture();
        orchestration_home(&f);
        let mut p = kimi_provider("", KIMI_BASE, "kimi-for-coding");
        p.openai.as_mut().unwrap().wire = "both".into();
        let id = upsert(&mut f, p, Some("sk-1")).unwrap()[0].id.clone();
        let gw = gw_active(&["codex"]);
        mutate_gw!(&mut f, bind_op("codex", &id, "kimi-for-coding"), &gw)
            .1
            .unwrap();
        crate::agent_model_sync::record_projection_diag(
            "codex",
            crate::agent_model_sync::ProjectionDiag {
                included_by_provider: Default::default(),
                included: usize::MAX,
                excluded: Vec::new(),
                authoritative: true,
            },
        );

        let (_, result) = mutate_gw!(&mut f, unbind_op("codex"), &gw);

        assert!(result.is_ok(), "got: {result:?}");
        assert_ne!(
            crate::agent_model_sync::all_projection_diags()
                .get("codex")
                .map(|d| d.included),
            Some(usize::MAX),
            "解绑后陈旧投影诊断必须摘除"
        );
    }

    // —— Task 6 新增:漏斗内迁移 / 写盘不变量 / 迁移失败守卫 / 零切片迁移 ——

    /// 漏斗收编(Task 6):第一个 LibraryOp 就在同一把锁内完成 v1→v2 迁移
    /// (entries → providers、keychain 搬键、bindings 改写新形状),命令结果
    /// 直接是迁移后的 provider 列表;迁移留 info 级 note + `.migrated-v1-*`
    /// 留底;第二次操作幂等(零写盘、零 note)。
    #[test]
    fn funnel_migrates_v1_store_before_ops() {
        let mut f = fixture();
        orchestration_home(&f);
        std::fs::write(
            &f.store,
            r#"{"version":1,"entries":[{"id":"m_ab12cd34","name":"Kimi","openai":{"base_url":"https://api.kimi.com/coding/v1","model":"kimi-for-coding"}}],"bindings":{"kimi-code":{"entry_id":"m_ab12cd34","via_gateway":true}}}"#,
        )
        .unwrap();
        f.keys.set(&api_key_name("m_ab12cd34"), "sk-live").unwrap();

        let (notes, result) = mutate!(&mut f, LibraryOp::List);
        let providers = result.unwrap();
        assert_eq!(providers.len(), 1);
        let pid = providers[0].id.clone();
        assert!(pid.starts_with("p_"), "迁移铸 p_ id: {pid}");
        assert_eq!(providers[0].legacy_entry_id.as_deref(), Some("m_ab12cd34"));
        assert_eq!(
            providers[0].models[0].id, "kimi-for-coding",
            "模型从切片归并"
        );
        // keychain 搬键:新键有值、旧键删除。
        assert_eq!(
            f.keys.get(&api_key_name(&pid)).unwrap().as_deref(),
            Some("sk-live")
        );
        assert_eq!(f.keys.get(&api_key_name("m_ab12cd34")).unwrap(), None);
        // 绑定改写新形状(model_id = openai 切片模型)。
        assert_eq!(
            store_bindings(&f, "kimi-code").as_deref(),
            Some(pid.as_str())
        );
        assert_eq!(
            store_binding_model(&f, "kimi-code").as_deref(),
            Some("kimi-for-coding")
        );
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(true));
        assert!(
            notes
                .iter()
                .any(|n| n.contains("model_library_v2_migration")),
            "迁移必须留 info note: {notes:?}"
        );
        // 留底存在。
        let backup = std::fs::read_dir(f.store.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("model-library.json.migrated-v1-")
            });
        assert!(backup, "必须留底 .migrated-v1-<ts>");
        // 幂等:第二次 List 逐字节不变、不再有迁移 note。
        let after = std::fs::read_to_string(&f.store).unwrap();
        let (notes, result) = mutate!(&mut f, LibraryOp::List);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(std::fs::read_to_string(&f.store).unwrap(), after);
        assert!(
            !notes
                .iter()
                .any(|n| n.contains("model_library_v2_migration")),
            "v2 文件不再触发迁移: {notes:?}"
        );
    }

    /// 「全同一个字都不写盘」不变量(v2 平移):无变更的 List 不重写库文件
    /// (逐字节相同 + 不产生新的 .bak)。
    #[test]
    fn list_on_unchanged_v2_store_writes_nothing() {
        let mut f = fixture();
        orchestration_home(&f);
        let (_, result) = mutate!(&mut f, upsert_op(&f, provider("", "Kimi"), Some("sk-1")));
        let providers = result.unwrap();
        assert_eq!(providers.len(), 1);
        // 绑定 + via 翻转也走一遍(把 bindings 落定),再快照。
        let pid = providers[0].id.clone();
        mutate!(&mut f, bind_op("kimi-code", &pid, "kimi-for-coding"))
            .1
            .unwrap();
        let bytes = std::fs::read_to_string(&f.store).unwrap();
        let bak = f.store.with_extension("json.bak");
        let _ = std::fs::remove_file(&bak);

        let (_notes, result) = mutate!(&mut f, LibraryOp::List);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            std::fs::read_to_string(&f.store).unwrap(),
            bytes,
            "无变更 List 不得重写库文件"
        );
        assert!(!bak.exists(), "无变更 List 不得产生 .bak");
        // 同值更新（不显式写 Key）也不重写或推进版本。
        let (_notes, result) = mutate!(&mut f, upsert_op(&f, provider(&pid, "Kimi"), None));
        assert!(result.is_ok(), "{result:?}");
        let after = std::fs::read_to_string(&f.store).unwrap();
        let v_before: serde_json::Value = serde_json::from_str(&bytes).unwrap();
        let v_after: serde_json::Value = serde_json::from_str(&after).unwrap();
        assert_eq!(v_before, v_after, "同值 upsert 内容等价");
    }

    /// 迁移失败的 v1 残留文件:List 按空 provider 列表降级(不丢数据、留
    /// error note),写路径(Bind / Upsert / Delete)fail-closed 拒写 —
    /// 绝不在 v1 文件上写出 v1/v2 混杂文件;恢复后重试迁移自愈。
    #[test]
    fn unmigrated_v1_store_degrades_read_and_refuses_writes() {
        let mut f = fixture();
        orchestration_home(&f);
        std::fs::write(
            &f.store,
            r#"{"version":1,"entries":[{"id":"m_ab12cd34","name":"Kimi","openai":{"base_url":"https://api.kimi.com/coding/v1","model":"kimi-for-coding"}}],"bindings":{"kimi-code":{"entry_id":"m_ab12cd34","via_gateway":true}}}"#,
        )
        .unwrap();
        // 确定性注入迁移写盘失败:write_with_backup 的 tmp 路径被目录占位。
        let tmp_dir = f.store.with_extension("kaya-tmp");
        std::fs::create_dir(&tmp_dir).unwrap();
        let original = std::fs::read_to_string(&f.store).unwrap();

        let (notes, result) = mutate!(&mut f, LibraryOp::List);
        assert_eq!(result.unwrap(), vec![], "迁移失败按空 provider 降级");
        assert!(
            notes
                .iter()
                .any(|n| n.starts_with("error") && n.contains("model_library_v2_migration")),
            "迁移失败必须留 error note: {notes:?}"
        );
        let (_strict_notes, strict_result) = mutate!(&mut f, LibraryOp::Sync);
        assert_eq!(
            strict_result.unwrap_err(),
            "model_library_migration_pending",
            "严格同步不得把 v1 迁移失败降级成成功"
        );
        assert_eq!(std::fs::read_to_string(&f.store).unwrap(), original);
        // 写路径 fail-closed。
        let (_n, result) = mutate!(&mut f, upsert_op(&f, provider("", "New"), None));
        assert_eq!(result.unwrap_err(), "model_library_migration_pending");
        let (_n, result) = mutate!(
            &mut f,
            LibraryOp::Delete {
                expected_revision: fixture_revision(&f, "p_x"),
                id: "p_x".into()
            }
        );
        assert_eq!(result.unwrap_err(), "model_library_migration_pending");
        let (_n, result) = mutate!(&mut f, bind_op("kimi-code", "p_ab12cd34", "m"));
        assert_eq!(result.unwrap_err(), "model_library_migration_pending");
        // 恢复(挪走占位目录)后重试:迁移成功,绑定改写 + 保留。
        std::fs::remove_dir(&tmp_dir).unwrap();
        let (_notes, result) = mutate!(&mut f, LibraryOp::List);
        let providers = result.unwrap();
        assert_eq!(providers.len(), 1, "重试迁移自愈");
        let pid = providers[0].id.clone();
        assert_eq!(
            store_bindings(&f, "kimi-code").as_deref(),
            Some(pid.as_str())
        );
    }

    /// Task 5 review 移交项 b:零切片的 legacy entry(三端点全缺)迁移成
    /// **零模型零端点**的 provider —— 保留在库(不丢用户数据;它绑不了
    /// 任何 agent,等有模型 / 端点后可用);同一形状作为**新输入**走 upsert
    /// 则是垃圾输入被拒(见 upsert_rejects_provider_without_models_and_endpoints)。
    #[test]
    fn migrate_v2_zero_slice_entry_keeps_empty_provider() {
        let mut f = fixture();
        write_v1_store(
            &f,
            r#"[{"id":"m_ab12cd34","name":"空壳(手改/旧版残留)"}]"#,
            None,
        );
        migrate_v2(&mut f).expect("必须触发迁移");
        let providers = migrated_providers(&f);
        assert_eq!(providers.len(), 1, "零切片 entry 的 provider 保留");
        let p = &providers[0];
        assert_eq!(p.name, "空壳(手改/旧版残留)");
        assert_eq!(p.legacy_entry_id.as_deref(), Some("m_ab12cd34"));
        assert!(p.models.is_empty());
        assert!(p.chat.is_none() && p.anthropic.is_none() && p.openai.is_none());
        // 零模型零端点的 provider 绑不了任何 agent(绑定校验拦)。
        orchestration_home(&f);
        let (_n, result) = mutate!(&mut f, bind_op("kimi-code", &p.id, "m"));
        let err = result.unwrap_err();
        assert!(
            err.starts_with("model_provider_no_endpoint:")
                || err.starts_with("model_provider_model_not_found:"),
            "零出口 provider 不可绑: {err}"
        );
    }

    // ------------------------------------------------------------------
    // agent 配置收敛(sync)断言块(2026-10-16 Task 8 恢复:引擎已换
    // provider+model 语义,以下用例全部 LIVE)。
    // ------------------------------------------------------------------

    /// 模型别名(Task 8/9 判定前的测试内投影):slug 优先,其次 legacy
    /// `kaya/<m_id>`,全新 provider 回退 `kaya/<p_id>`。
    fn model_alias(p: &ModelProvider, model_id: &str) -> String {
        let m = p.models.iter().find(|m| m.id == model_id).unwrap();
        match (&m.slug, &p.legacy_entry_id) {
            (Some(s), _) => format!("kaya/{s}"),
            (None, Some(m_id)) => format!("kaya/{m_id}"),
            (None, None) => format!("kaya/{}", p.id),
        }
    }

    /// M4 ①:改一条**正被绑定**的 provider → 绑定保留;2026-10-14 严格边界:
    /// 网关形态配置是静态投影(loopback + 别名),端点编辑**不需要也不允许**
    /// 写 agent 配置 —— 新端点经网关路由快照生效,真实 base_url / key 永不
    /// 落配置(Unchanged 零写盘)。
    #[test]
    fn mutate_upsert_propagates_edit_to_bound_agent() {
        let mut f = fixture();
        let (pid, model_id) = bound_fixture(
            &mut f,
            "kimi-code",
            KIMI_BASE,
            "kimi-for-coding",
            Some("sk-1"),
        );
        assert_eq!(
            store_bindings(&f, "kimi-code").as_deref(),
            Some(pid.as_str())
        );
        let gateway_form = agent_config_text(&f, "kimi-code");
        assert!(gateway_form.contains("127.0.0.1:19737"), "{gateway_form}");
        let bak = agent_config_backup_path(&f, "kimi-code");
        let _ = std::fs::remove_file(&bak);

        let mut edited = kimi_provider(&pid, "https://api.moonshot.cn/v1", "kimi-k2-0905");
        edited.models = vec![
            model("kimi-for-coding", &["openai"]),
            model("kimi-k2-0905", &["openai"]),
        ];
        let (_notes, result) = mutate_gw!(
            &mut f,
            upsert_op(&f, edited, Some("sk-1")),
            &gw_active(&["kimi-code"]),
        );
        let providers = result.unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(
            providers[0].openai.as_ref().unwrap().base_url,
            "https://api.moonshot.cn/v1"
        );
        // 绑定保留(改而不是删/重加)。
        assert_eq!(
            store_bindings(&f, "kimi-code").as_deref(),
            Some(pid.as_str())
        );
        assert_eq!(
            store_binding_model(&f, "kimi-code").as_deref(),
            Some(model_id.as_str())
        );
        // 2026-10-20(全量目录 Task 11 + 最终评审 triage 2):kimi 配置是
        // **全量投影**,不是「只有绑定模型」的静态投影 —— 库里新增的模型
        // 必须落进 agent 的模型面(否则用户看不到它,这正是本轮全量目录
        // 的目的;与 claude Task 10 的 picker 全量投影同款行为)。两条
        // 底线不变:
        // ① **用户真实 base_url / 真实 key 永不落配置**(只有回环端点 +
        //    别名 + 占位 token);
        // ② **非绑定行不被静默删除** —— 库里的其它模型行必须在(用户
        //    自有条目的接管语义由 `agent_config` 的
        //    `kimi_apply_takeover_removes_only_snapshot_foreign_entries`
        //    与 `kimi_apply_takeover_without_snapshot_writes_kaya_namespace_only`
        //    两个专测守:接管时已存在的快照后删除可恢复,接管后新增的保留)。
        let text = agent_config_text(&f, "kimi-code");
        assert!(
            text.contains("127.0.0.1:19737"),
            "配置里的端点恒为网关回环: {text}"
        );
        assert!(
            text.contains("kaya/kimi-for-coding"),
            "绑定模型必须在配置里: {text}"
        );
        assert!(
            text.contains("kaya/kimi-k2-0905"),
            "底线② 非绑定行(库里的其它模型)不得被静默删除: {text}"
        );
        assert!(
            !text.contains("api.moonshot.cn"),
            "底线① 真实 base_url 不落配置: {text}"
        );
        assert!(!text.contains("sk-1"), "底线① 真实 key 不落配置: {text}");
        assert_ne!(
            text, gateway_form,
            "模型面变了 → 配置必须重写(全量投影自愈): {text}"
        );
    }

    /// M4 ③(M1 的复现场景):一个 agent 配置损坏时,命令仍返回 providers,
    /// **且后续 agent 仍然被同步**。
    #[test]
    fn mutate_survives_one_broken_agent_and_still_syncs_the_rest() {
        let mut f = fixture();
        orchestration_home(&f);
        // claude-code 的配置损坏(它在 SUPPORTED_AGENT_IDS 里排第一 → 后续
        // agent 有没有被处理,看 kimi-code 有没有拿到新端点)。
        let claude_path = agent_config_path(&f, "claude-code");
        std::fs::create_dir_all(claude_path.parent().unwrap()).unwrap();
        std::fs::write(&claude_path, "{ not json").unwrap();

        let (_, created) = mutate!(
            &mut f,
            upsert_op(
                &f,
                kimi_provider("", KIMI_BASE, "kimi-for-coding"),
                Some("sk-1"),
            ),
        );
        let kimi_id = created.unwrap()[0].id.clone();
        let (_, created) = mutate!(
            &mut f,
            upsert_op(
                &f,
                kimi_provider("p_5eed0100", "https://a.example/v1", "am"),
                Some("sk-c"),
            ),
        );
        assert_eq!(created.unwrap().len(), 2);
        // claude-code 绑定 → 命令**报错**(provider 只有 openai 端点,
        // claude-code 只认 anthropic、不回退,校验阶段被拒),库照常可用。
        let (_, claude_bind) = mutate!(&mut f, bind_op("claude-code", "p_5eed0100", "am"));
        assert!(
            claude_bind.is_err(),
            "目标 agent 校验失败必须让命令报错: {claude_bind:?}"
        );
        assert!(
            mutate_gw!(
                &mut f,
                bind_op("kimi-code", &kimi_id, "kimi-for-coding"),
                &gw_active(&["kimi-code"]),
            )
            .1
            .is_ok(),
            "另一个 agent 的绑定不受影响"
        );

        // 编辑端点:新 base_url + 追加新模型;**绑定模型保留**(v2 起摘掉
        // 绑定模型 = 模型级悬空,会被收敛清绑定 —— 那是另一条路径,见
        // mutate_upsert_removing_bound_model_reconciles_dangling)。
        let mut edited = kimi_provider(&kimi_id, "https://api.moonshot.cn/v1", "kimi-k2-0905");
        edited.models = vec![
            model("kimi-for-coding", &["openai"]),
            model("kimi-k2-0905", &["openai"]),
        ];
        let (notes, result) = mutate_gw!(
            &mut f,
            upsert_op(&f, edited, Some("sk-1")),
            &gw_active(&["kimi-code"]),
        );
        assert!(
            result.is_ok(),
            "单个 agent 失败不得让库变更命令失败: {result:?}"
        );
        // 损坏 agent 的失败逐条带 agent id 留痕。
        assert!(
            notes
                .iter()
                .any(|n| n.contains("claude-code") && n.contains("failed")),
            "got: {notes:?}"
        );
        // 后续 agent(kimi-code)照常收敛:网关形态静态投影(loopback +
        // 别名),条目编辑经网关路由生效,真实 base_url 不落配置。
        let alias = model_alias(
            result
                .as_ref()
                .unwrap()
                .iter()
                .find(|p| p.id == kimi_id)
                .unwrap(),
            "kimi-for-coding",
        );
        let text = agent_config_text(&f, "kimi-code");
        assert!(text.contains("127.0.0.1:19737"), "got: {text}");
        assert!(text.contains(&alias), "got: {text}");
        assert!(
            !text.contains("api.moonshot.cn"),
            "真实 base_url 不落配置: {text}"
        );
        assert_eq!(
            store_bindings(&f, "kimi-code").as_deref(),
            Some(kimi_id.as_str())
        );
    }

    /// m5:keychain 读失败时该 agent 只记失败(M1),库命令照常成功,其它
    /// agent 不受影响;绑定保留(失败不清绑定 → 下次重试)。
    #[test]
    fn mutate_survives_keychain_read_failure() {
        let mut f = fixture();
        orchestration_home(&f);
        let (pid, _) = bound_fixture(
            &mut f,
            "kimi-code",
            KIMI_BASE,
            "kimi-for-coding",
            Some("sk-1"),
        );
        f.keys.fail_get = true;
        // 编辑端点:新 base_url + 追加新模型;**绑定模型保留**(摘掉绑定
        // 模型 = 模型级悬空,会在 sync 的 keychain 读之前先走悬空收敛,
        // 本用例考的是 keychain 失败路径)。
        let mut edited = kimi_provider(&pid, "https://api.moonshot.cn/v1", "kimi-k2-0905");
        edited.models = vec![
            model("kimi-for-coding", &["openai"]),
            model("kimi-k2-0905", &["openai"]),
        ];
        // 只改模型/端点,不触发写 key 的事务;本用例验证 sync 的读失败降级。
        let (notes, result) = mutate!(&mut f, upsert_op(&f, edited, None));
        assert!(result.is_ok(), "keychain 读失败不得让命令失败");
        assert!(
            notes
                .iter()
                .any(|n| n.contains("kimi-code") && n.contains("keychain")),
            "got: {notes:?}"
        );
        // 绑定保留(失败不清绑定 → 下次重试)。
        assert_eq!(
            store_bindings(&f, "kimi-code").as_deref(),
            Some(pid.as_str())
        );
    }

    /// 绑定一次调用内完成「登记绑定 + 收敛 agent 配置」——调用方(面板「使用」)
    /// 不再解析端点、不再读 keychain,也不再自己写 agent 配置文件。
    /// 2026-10-14 严格边界:新绑定**默认 via_gateway=true** 落盘;Active
    /// 快照下收敛出网关形态(loopback + 别名 + 占位 token),真实 base_url /
    /// key 不落配置。
    #[test]
    fn bind_registers_and_converges_in_one_pass() {
        let mut f = fixture();
        orchestration_home(&f);
        let created = upsert(
            &mut f,
            kimi_provider("", KIMI_BASE, "kimi-for-coding"),
            Some("sk-1"),
        )
        .unwrap();
        let id = created[0].id.clone();

        let (notes, result) = mutate_gw!(
            &mut f,
            bind_op("kimi-code", &id, "kimi-for-coding"),
            &gw_active(&["kimi-code"]),
        );

        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(
            store_bindings(&f, "kimi-code").as_deref(),
            Some(id.as_str())
        );
        assert_eq!(
            store_via_gateway(&f, "kimi-code"),
            Some(true),
            "新绑定默认 via_gateway=true 落盘"
        );
        // 配置已按绑定收敛(端点来自库、凭据是占位 token;调用方一个字段都
        // 没传)。别名取 Bind 落定后(upsert 定格 slug 后)回写的 provider 集。
        let bound_provider = result
            .as_ref()
            .unwrap()
            .iter()
            .find(|p| p.id == id)
            .unwrap();
        let text = agent_config_text(&f, "kimi-code");
        assert!(text.contains("http://127.0.0.1:19737"), "got: {text}");
        assert!(
            text.contains(&model_alias(bound_provider, "kimi-for-coding")),
            "got: {text}"
        );
        assert!(
            text.contains("kayagw_kimi-code_0123456789abcdef"),
            "got: {text}"
        );
        assert!(!text.contains(KIMI_BASE), "真实 base_url 不落配置: {text}");
        assert!(!text.contains("sk-1"), "真实 key 不落配置: {text}");
        assert!(
            notes.iter().any(|n| n.contains("agent_model_sync")),
            "收敛动作必须进 app_log(排查入口): {notes:?}"
        );
    }

    /// 2026-09-10 终审 I3:旗舰能力「只有 anthropic 端点的 provider →
    /// claude-code 收敛」在**编排层**(`LibraryOp::Bind`)。
    /// 断言配置**逐字段**来自 provider 与 keychain,不是「文件非空」。
    #[test]
    fn bind_anthropic_only_provider_converges_claude_code() {
        let mut f = fixture();
        orchestration_home(&f);
        // 只有 anthropic 端点(chat / openai 都缺)。
        let mut p = provider("", "Kimi Coding");
        p.chat = None;
        p.openai = None;
        let created = upsert(&mut f, p, Some("sk-anthropic")).unwrap();
        let id = created[0].id.clone();

        let (notes, result) = mutate_gw!(
            &mut f,
            bind_op("claude-code", &id, "kimi-for-coding"),
            &gw_active(&["claude-code"]),
        );

        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(
            store_bindings(&f, "claude-code").as_deref(),
            Some(id.as_str())
        );
        let v: serde_json::Value =
            serde_json::from_str(&agent_config_text(&f, "claude-code")).unwrap();
        // 2026-10-14 严格边界:收敛产物是网关形态;凭据是占位 token
        // (真实 key 只在 keychain,不进配置)。
        assert_eq!(v["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:19737");
        let bound_provider = result
            .as_ref()
            .unwrap()
            .iter()
            .find(|p| p.id == id)
            .unwrap();
        let gateway_alias = model_alias(bound_provider, "kimi-for-coding");
        assert_eq!(
            v["env"]["ANTHROPIC_MODEL"],
            serde_json::Value::String(format!("{gateway_alias}[1m]")),
            "Claude 配置使用 Agent 专有 wire model；网关绑定仍保留纯 alias"
        );
        assert_eq!(
            v["env"]["ANTHROPIC_AUTH_TOKEN"],
            "kayagw_claude-code_0123456789abcdef"
        );
        let text = agent_config_text(&f, "claude-code");
        assert!(
            !text.contains("api.kimi.com"),
            "真实 base_url 不落配置: {text}"
        );
        assert!(!text.contains("sk-anthropic"), "真实 key 不落配置: {text}");
        assert!(
            notes.iter().any(|n| n.contains("agent_model_sync")),
            "收敛动作必须进 app_log(排查入口): {notes:?}"
        );
    }

    /// 模型网关 §15.3 + §17.2/§17.3(2026-10-14 严格边界):新绑定默认
    /// `via_gateway = true` —— Active 快照下 Bind 即收敛网关形态;快照撤掉
    /// (网关关停)→ 下一次编排按 Revoke 收敛:**撤除** kaya 托管配置
    /// (不写回直连)。
    #[test]
    fn bind_converges_gateway_form_when_snapshot_present() {
        let mut f = fixture();
        orchestration_home(&f);
        let created = upsert(
            &mut f,
            kimi_provider("", KIMI_BASE, "kimi-for-coding"),
            Some("sk-real"),
        )
        .unwrap();
        let id = created[0].id.clone();

        let (_notes, result) = mutate_gw!(
            &mut f,
            bind_op("kimi-code", &id, "kimi-for-coding"),
            &gw_active(&["kimi-code"]),
        );

        // 新绑定默认经网关接入:Active 快照下 Bind 直接收敛网关形态,
        // 库里落 via_gateway = true。
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(true));
        let text = agent_config_text(&f, "kimi-code");
        assert!(text.contains("http://127.0.0.1:19737"), "got: {text}");
        let bound_provider = result
            .as_ref()
            .unwrap()
            .iter()
            .find(|p| p.id == id)
            .unwrap();
        assert!(
            text.contains(&model_alias(bound_provider, "kimi-for-coding")),
            "model 是自描述别名: {text}"
        );
        assert!(
            text.contains("kayagw_kimi-code_0123456789abcdef"),
            "got: {text}"
        );
        assert!(!text.contains(KIMI_BASE), "真实 base_url 不落配置: {text}");
        assert!(!text.contains("sk-real"), "真实 key 不落配置: {text}");
        // 快照撤掉(网关关停)→ 下一次编排按 Revoke 收敛:撤除 kaya 托管
        // 配置(严格边界:不写回直连;绑定与 via_gateway 不动,重新启用即接回)。
        let (_notes, result) = mutate_gw!(&mut f, LibraryOp::List, &GatewaySyncMode::Disabled);
        assert!(result.is_ok(), "got: {result:?}");
        let text = agent_config_text(&f, "kimi-code");
        assert!(!text.contains("kaya-switch"), "kaya 痕迹必须撤除: {text}");
        assert!(!text.contains("127.0.0.1"), "{text}");
        assert!(!text.contains(KIMI_BASE), "严格边界:不写回直连: {text}");
        assert!(
            !text.contains("sk-real"),
            "严格边界:真实 key 不落配置: {text}"
        );
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(true), "开关不动");
    }

    /// §17.3(2026-10-14 严格边界):`LibraryOp::SetViaGateway` 编排 —— 锁内
    /// 置位 + force 全量 sync(显式用户动作,绕过裁决与 Skipped 落点)。
    /// via=true → 网关形态;via=false → **Revoke**(撤除 kaya 托管配置)。
    /// 含「重新接入」往返:冲突态下置 true 直接按期望形态重写。
    #[test]
    fn set_via_gateway_flips_switch_and_force_converges() {
        let mut f = fixture();
        orchestration_home(&f);
        let created = upsert(
            &mut f,
            kimi_provider("", KIMI_BASE, "kimi-for-coding"),
            Some("sk-real"),
        )
        .unwrap();
        let id = created[0].id.clone();
        let gw = gw_active(&["kimi-code"]);
        let via_op = |agent_id: &str, via: bool| LibraryOp::SetViaGateway {
            agent_id: agent_id.to_string(),
            via_gateway: via,
        };

        // 绑定(默认 via=true → 直接收敛网关形态)。
        let (_notes, result) =
            mutate_gw!(&mut f, bind_op("kimi-code", &id, "kimi-for-coding"), &gw);
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(true));
        let text = agent_config_text(&f, "kimi-code");
        assert!(text.contains("http://127.0.0.1:19737"), "{text}");
        assert!(!text.contains("sk-real"), "真实 key 不落网关形态: {text}");

        // 置 false → force Revoke:撤除 kaya 托管配置(不写回直连)。
        let (_notes, result) = mutate_gw!(&mut f, via_op("kimi-code", false), &gw);
        assert!(result.is_ok(), "got: {result:?}");
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(false));
        let text = agent_config_text(&f, "kimi-code");
        assert!(!text.contains("kaya-switch"), "via=false → 撤除: {text}");
        assert!(!text.contains("127.0.0.1"), "{text}");
        assert!(!text.contains(KIMI_BASE), "严格边界:不写回直连: {text}");
        assert!(!text.contains("sk-real"), "真实 key 不落配置: {text}");

        // 置 true(重新接入)→ force 收敛回网关形态(撤除后零标记零配置,
        // force 绕过「主动取消」裁决)。
        let (_notes, result) = mutate_gw!(&mut f, via_op("kimi-code", true), &gw);
        assert!(result.is_ok(), "重新接入: {result:?}");
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(true));
        let text = agent_config_text(&f, "kimi-code");
        assert!(
            text.contains("kayagw_kimi-code_0123456789abcdef"),
            "重新接入回网关形态: {text}"
        );

        // 外部改动(占位 token 被换)→ 裸 List 判冲突(不覆盖);
        // 显式「重新接入」(再置 true)force 重写回网关形态。
        let tampered = agent_config_text(&f, "kimi-code")
            .replace("kayagw_kimi-code_0123456789abcdef", "sk-real");
        std::fs::write(agent_config_path(&f, "kimi-code"), &tampered).unwrap();
        let bak = agent_config_backup_path(&f, "kimi-code");
        let _ = std::fs::remove_file(&bak);
        let (notes, result) = mutate_gw!(&mut f, LibraryOp::List, &gw);
        assert!(result.is_ok(), "{result:?}");
        assert!(
            notes.iter().any(|n| n.contains("drift_conflict:kimi-code")),
            "裸 sync 判冲突: {notes:?}"
        );
        assert_eq!(agent_config_text(&f, "kimi-code"), tampered, "冲突不覆盖");
        assert!(!bak.exists());
        let (_notes, result) = mutate_gw!(&mut f, via_op("kimi-code", true), &gw);
        assert!(result.is_ok(), "重新接入: {result:?}");
        let text = agent_config_text(&f, "kimi-code");
        assert!(
            text.contains("kayagw_kimi-code_0123456789abcdef"),
            "重新接入回网关形态: {text}"
        );

        // 无绑定 → Err(sentinel 供前端本地化),库不动。
        let (_notes, result) = mutate_gw!(&mut f, via_op("opencode", true), &gw);
        let err = result.expect_err("无绑定必须 Err");
        assert!(err.starts_with("model_agent_not_bound:"), "{err}");
        assert_eq!(store_via_gateway(&f, "opencode"), None);
    }

    /// §14.5(T10 review 收口):活异 variant 持有 owner 时,LibraryOp 的
    /// **CRUD 与 bindings 落盘照常**(库文件互斥归 STORE_LOCK),但 sync
    /// 整个跳过 —— 配置逐字不变、无 .bak、绑定不被 sync 收敛改动。对照:
    /// 同 fixture 的 Disabled(无 owner)→ 按 Revoke 期望态收敛(撤除)。
    #[test]
    fn foreign_owned_skips_sync_but_crud_and_bindings_persist() {
        let mut f = fixture();
        orchestration_home(&f);
        let (id, _) = bound_fixture(
            &mut f,
            "kimi-code",
            KIMI_BASE,
            "kimi-for-coding",
            Some("sk-real"),
        );
        let gateway_form = agent_config_text(&f, "kimi-code");
        assert!(gateway_form.contains("127.0.0.1:19737"), "{gateway_form}");
        // 清掉 fixture 阶段可能产生的 .bak(配置文件现已存在,此后任何
        // 写盘都必然留 .bak —— 后续「零写盘」断言才有判别力)。
        let bak = agent_config_backup_path(&f, "kimi-code");
        let _ = std::fs::remove_file(&bak);

        // owner 被活异 variant 持有(三态 ForeignOwned)→ List 全量收敛跳过:
        let foreign = GatewaySyncMode::ForeignOwned;
        let (_notes, result) = mutate_gw!(&mut f, LibraryOp::List, &foreign);
        assert!(result.is_ok(), "CRUD/读路径照常: {result:?}");
        assert_eq!(
            agent_config_text(&f, "kimi-code"),
            gateway_form,
            "ForeignOwned 一个字都不写(不撤除、不改网关形态)"
        );
        assert!(!bak.exists(), "零写盘(无 .bak)");
        assert_eq!(
            store_bindings(&f, "kimi-code").as_deref(),
            Some(id.as_str()),
            "绑定不被 sync 改动"
        );
        // 悬空绑定场景:sync 不清(归 owner 的循环);但显式 Unbind(CRUD)
        // 仍照常落 bindings —— 两类写路径互不混淆。
        let mut f2 = fixture();
        orchestration_home(&f2);
        let (id2, _) = bound_fixture(
            &mut f2,
            "kimi-code",
            KIMI_BASE,
            "kimi-for-coding",
            Some("sk-real"),
        );
        // 把 provider 从库里删掉(绕过 mutate,直接写库文件),制造悬空绑定。
        let text = std::fs::read_to_string(&f2.store).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        std::fs::write(
            &f2.store,
            serde_json::to_string_pretty(&serde_json::json!({
                "version": v["version"],
                "providers": [],
                "bindings": v["bindings"],
            }))
            .unwrap(),
        )
        .unwrap();
        let cfg_before = agent_config_text(&f2, "kimi-code");
        let (_notes, result) = mutate_gw!(&mut f2, LibraryOp::List, &foreign);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            store_bindings(&f2, "kimi-code").as_deref(),
            Some(id2.as_str()),
            "悬空绑定在 ForeignOwned 下保留(owner 的循环负责收敛)"
        );
        assert_eq!(agent_config_text(&f2, "kimi-code"), cfg_before);

        // 对照组:同 fixture 的 Disabled(无 owner)→ 正常收敛(悬空 → un-apply
        // + 清绑定;网关形态 → Revoke 撤除,2026-10-14 严格边界)。
        let (_notes, result) = mutate_gw!(&mut f2, LibraryOp::List, &GatewaySyncMode::Disabled);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            store_bindings(&f2, "kimi-code"),
            None,
            "Disabled 下悬空收敛"
        );
        let (_notes, result) = mutate_gw!(&mut f, LibraryOp::List, &GatewaySyncMode::Disabled);
        assert!(result.is_ok(), "{result:?}");
        let revoked = agent_config_text(&f, "kimi-code");
        assert!(
            !revoked.contains("kaya-switch"),
            "Disabled 下按 Revoke 撤除 kaya 托管配置: {revoked}"
        );
        assert!(
            !revoked.contains(KIMI_BASE),
            "严格边界:Disabled 不写回直连: {revoked}"
        );
    }

    /// §17.4 事件分流(mutate 全链路):冲突 → warn 级
    /// `agent_model_sync_warning`(message 带 `drift_conflict:<agent>`);
    /// 主动取消 → **info** 级独立事件 `gateway_via_revoked`,且库里
    /// via_gateway 落 false、配置零写盘。
    #[test]
    fn gateway_drift_conflict_and_revocation_notes_route_through_mutate() {
        let mut f = fixture();
        orchestration_home(&f);
        let created = upsert(
            &mut f,
            kimi_provider("", KIMI_BASE, "kimi-for-coding"),
            Some("sk-real"),
        )
        .unwrap();
        let id = created[0].id.clone();
        let gw = GatewaySnapshot {
            enabled: true,
            port: 19737,
            claude_direct: false,
            tokens: std::collections::HashMap::from([(
                "kimi-code".to_string(),
                "kayagw_kimi-code_0123456789abcdef".to_string(),
            )]),
            ..GatewaySnapshot::default()
        };
        let (_notes, result) = mutate_gw!(
            &mut f,
            bind_op("kimi-code", &id, "kimi-for-coding"),
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert!(result.is_ok(), "got: {result:?}");
        // 新绑定默认 via_gateway=true,Bind 即收敛网关形态。
        assert!(agent_config_text(&f, "kimi-code").contains("127.0.0.1:19737"));
        let bak = agent_config_backup_path(&f, "kimi-code");
        let _ = std::fs::remove_file(&bak);

        // 冲突:外部把占位 token 换成真 key(标记还在)→ warn + 零写盘。
        // 直接写文件模拟外部编辑 —— 不能用 apply_for(自带 .bak,会污染
        // 「零写盘」断言)。
        let tampered = agent_config_text(&f, "kimi-code")
            .replace("kayagw_kimi-code_0123456789abcdef", "sk-real");
        std::fs::write(agent_config_path(&f, "kimi-code"), &tampered).unwrap();
        let (notes, result) = mutate_gw!(
            &mut f,
            LibraryOp::List,
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert!(result.is_ok(), "{result:?}");
        assert!(
            notes.iter().any(|n| n.starts_with("warn")
                && n.contains("agent_model_sync_warning")
                && n.contains("drift_conflict:kimi-code")),
            "冲突必须记 warn 级 agent_model_sync_warning: {notes:?}"
        );
        assert_eq!(
            agent_config_text(&f, "kimi-code"),
            tampered,
            "冲突不覆盖不改回"
        );
        assert!(!bak.exists(), "冲突零写盘");
        assert_eq!(
            store_via_gateway(&f, "kimi-code"),
            Some(true),
            "冲突不动开关"
        );

        let (_strict_notes, strict_result) = mutate_gw!(
            &mut f,
            LibraryOp::Sync,
            &GatewaySyncMode::Active(gw.clone()),
        );
        let strict_error = strict_result.unwrap_err();
        assert!(
            strict_error.contains("agent_model_sync_conflict:kimi-code"),
            "严格同步必须把未收敛的 Conflict 冒给调用方: {strict_error}"
        );
        assert_eq!(agent_config_text(&f, "kimi-code"), tampered);

        // 主动取消:完整移除(删配置文件)→ info 级独立事件 + via 落 false。
        std::fs::remove_file(agent_config_path(&f, "kimi-code")).unwrap();
        let (notes, result) = mutate_gw!(&mut f, LibraryOp::List, &GatewaySyncMode::Active(gw));
        assert!(result.is_ok(), "{result:?}");
        assert!(
            notes.iter().any(|n| n.starts_with("info")
                && n.contains("gateway_via_revoked")
                && n.contains("gateway_via_revoked:kimi-code")),
            "取消必须记 info 级 gateway_via_revoked: {notes:?}"
        );
        assert_eq!(store_via_gateway(&f, "kimi-code"), Some(false));
        assert!(!agent_config_path(&f, "kimi-code").exists(), "取消零写盘");
    }

    /// keychain 读失败 → 命令报错(绑定已落、配置没跟上,用户必须知道没生效),
    /// **不当「provider 没有 key」处理**(§3.4)。
    /// 2026-10-16(Task 8)落地形态:v2 的 Bind 自身不读 keychain(校验全在
    /// provider 侧),keychain 失败由 **sync 层**冒到命令层 —— sync_agent 读
    /// 绑定 provider 的 key 失败 → `Failed` → 编排把 Bind 目标 agent 的失败
    /// 上冒为命令 Err(绑定保留、配置逐字不动、无 .bak)。
    #[test]
    fn bind_fails_on_keychain_read_error_without_rewriting_config() {
        let mut f = fixture();
        orchestration_home(&f);
        // 「使用」写过一份**值对不上任何 provider** 的配置(adoption 认不到,
        // 于是下面这一步走的确实是「新登记绑定」而不是「认领已有配置」)。
        apply_for(
            &f,
            "kimi-code",
            "https://old.example/v1",
            "sk-old",
            "old-model",
        );
        let before = agent_config_text(&f, "kimi-code");
        let created = upsert(
            &mut f,
            kimi_provider("", KIMI_BASE, "kimi-for-coding"),
            Some("sk-1"),
        )
        .unwrap();
        let id = created[0].id.clone();

        f.keys.fail_get = true;
        let (notes, result) = mutate!(&mut f, bind_op("kimi-code", &id, "kimi-for-coding"));

        let err = result.unwrap_err();
        assert!(err.contains("keychain"), "got: {err}");
        // 绑定保留(下次运行自然重试;清掉会让用户以为没绑上)。
        assert_eq!(
            store_bindings(&f, "kimi-code").as_deref(),
            Some(id.as_str())
        );
        // 配置逐字未动:读不到 key 绝不按「没有 key」重写(那会删掉明文 key)。
        assert_eq!(agent_config_text(&f, "kimi-code"), before);
        assert!(
            !agent_config_backup_path(&f, "kimi-code").exists(),
            "没有写盘就不该多出 .bak"
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains("agent_model_sync_agent_failed")),
            "失败必须留痕(带 agent id): {notes:?}"
        );
    }

    #[test]
    fn strict_sync_fails_on_agent_sync_error() {
        let mut f = fixture();
        orchestration_home(&f);
        apply_for(
            &f,
            "kimi-code",
            "https://old.example/v1",
            "sk-old",
            "old-model",
        );
        let created = upsert(
            &mut f,
            kimi_provider("", KIMI_BASE, "kimi-for-coding"),
            Some("sk-1"),
        )
        .unwrap();
        let id = created[0].id.clone();
        mutate!(&mut f, bind_op("kimi-code", &id, "kimi-for-coding"))
            .1
            .unwrap();

        f.keys.fail_get = true;
        let (notes, result) = mutate!(&mut f, LibraryOp::Sync);
        assert!(result.unwrap_err().contains("keychain"));
        assert!(
            notes
                .iter()
                .any(|n| n.contains("agent_model_sync_agent_failed")),
            "严格同步仍须保留逐 Agent 失败留痕: {notes:?}"
        );
    }

    #[test]
    fn scoped_sync_only_fails_for_the_target_agent() {
        let mut f = fixture();
        orchestration_home(&f);
        apply_for(
            &f,
            "kimi-code",
            "https://old.example/v1",
            "sk-old",
            "old-model",
        );
        let created = upsert(
            &mut f,
            kimi_provider("", KIMI_BASE, "kimi-for-coding"),
            Some("sk-1"),
        )
        .unwrap();
        let id = created[0].id.clone();
        mutate!(&mut f, bind_op("kimi-code", &id, "kimi-for-coding"))
            .1
            .unwrap();

        f.keys.fail_get = true;
        let (_notes, scoped) = mutate!(
            &mut f,
            LibraryOp::SyncScoped {
                agent_id: "claude-code".into(),
            },
        );
        assert!(
            scoped.is_ok(),
            "其它 agent 的收敛失败不得让当前 agent 的同步失败: {scoped:?}"
        );
        let (_notes, targeted) = mutate!(
            &mut f,
            LibraryOp::SyncScoped {
                agent_id: "kimi-code".into(),
            },
        );
        assert!(
            targeted.unwrap_err().contains("keychain"),
            "目标 agent 自己的收敛失败仍须冒到命令层"
        );
    }

    #[test]
    fn model_library_sync_ipc_key_is_snake_case() {
        // 源码级回归锁:命令必须带 rename_all = "snake_case",否则
        // tauri-macros 把 `agent_id` 期望成 `agentId`,TS wrapper 发的
        // snake_case 参数被 Option 静默吞成 None —— SyncScoped 不可达。
        let src = include_str!("model_library.rs");
        let marker = "pub async fn model_library_sync(";
        let idx = src.find(marker).expect("model_library_sync 命令必须存在");
        let before = &src[..idx];
        let attr_start = before
            .rfind("#[tauri::command")
            .expect("model_library_sync 必须有 tauri::command 属性");
        assert!(
            before[attr_start..].starts_with("#[tauri::command(rename_all = \"snake_case\")]"),
            "model_library_sync 顶层参数必须用 snake_case wire 键: {:?}",
            &before[attr_start..]
        );
    }

    #[test]
    fn strict_sync_fails_when_running_gateway_route_push_fails() {
        let mut out = Outcome {
            notes: Vec::new(),
            result: Ok(Vec::new()),
            route_inputs_changed: true,
            warnings: Vec::new(),
        };
        complete_strict_sync_after_route_push(
            &mut out,
            Err("gateway_route_snapshot_failed".to_string()),
        );
        assert_eq!(out.result.unwrap_err(), "gateway_route_snapshot_failed");
    }

    #[test]
    fn library_reads_gateway_mode_after_acquiring_store_lock() {
        let mut f = fixture();
        let mut reads = 0;
        let out = run_library_op_with_mode(
            &f.store,
            &f.legacy,
            &f.home,
            LibraryOp::Sync,
            &mut f.keys,
            || {
                assert!(
                    STORE_LOCK.try_lock().is_none(),
                    "mode sampled before store lock"
                );
                reads += 1;
                if reads == 1 {
                    GatewaySyncMode::Disabled
                } else {
                    GatewaySyncMode::ForeignOwned
                }
            },
        );
        assert_eq!(reads, 2);
        assert_eq!(out.result.unwrap_err(), "agent_model_sync_foreign_owned");
    }

    #[test]
    fn strict_sync_refuses_foreign_owned_without_touching_agent_config() {
        let mut f = fixture();
        orchestration_home(&f);
        bound_fixture(
            &mut f,
            "kimi-code",
            KIMI_BASE,
            "kimi-for-coding",
            Some("sk-real"),
        );
        let before = agent_config_text(&f, "kimi-code");
        let (_notes, result) = mutate_gw!(&mut f, LibraryOp::Sync, &GatewaySyncMode::ForeignOwned);
        assert_eq!(result.unwrap_err(), "agent_model_sync_foreign_owned");
        assert_eq!(agent_config_text(&f, "kimi-code"), before);
    }

    #[test]
    fn strict_sync_fails_on_snapshot_restore_warning_but_list_stays_best_effort() {
        for (op, should_fail) in [(LibraryOp::List, false), (LibraryOp::Sync, true)] {
            let mut f = fixture();
            orchestration_home(&f);
            let created = upsert(&mut f, provider("", "Kimi"), Some("sk-real")).unwrap();
            let id = created[0].id.clone();
            mutate_gw!(
                &mut f,
                bind_op("claude-code", &id, "kimi-for-coding"),
                &gw_active(&["claude-code"]),
            )
            .1
            .unwrap();
            std::fs::write(
                kaya_core::agents::config_snapshot::lock_path(
                    &orchestration_home(&f).join(".kaya"),
                    "claude-code",
                ),
                "1 9999999999\n",
            )
            .unwrap();

            let (_notes, result) = mutate_gw!(&mut f, op, &GatewaySyncMode::Disabled);
            if should_fail {
                assert_eq!(result.unwrap_err(), "snapshot_restore_failed:claude-code");
            } else {
                assert!(result.is_ok(), "普通 List 必须保持 best-effort: {result:?}");
            }
        }
    }

    #[test]
    fn strict_sync_fails_on_snapshot_restore_mismatch() {
        for op in [
            LibraryOp::Sync,
            LibraryOp::SyncScoped {
                agent_id: "opencode".into(),
            },
        ] {
            let mut f = fixture();
            orchestration_home(&f);
            let created = upsert(&mut f, provider("", "Kimi"), Some("sk-real")).unwrap();
            let id = created[0].id.clone();
            std::fs::create_dir_all(agent_config_path(&f, "opencode").parent().unwrap()).unwrap();
            std::fs::write(
                agent_config_path(&f, "opencode"),
                r#"{"provider":{"original":{"name":"preserve"}}}"#,
            )
            .unwrap();
            mutate_gw!(
                &mut f,
                bind_op("opencode", &id, "kimi-for-coding"),
                &gw_active(&["opencode"]),
            )
            .1
            .unwrap();
            assert!(store_bindings(&f, "opencode").is_some());
            assert!(agent_config_path(&f, "opencode").exists());
            assert!(kaya_core::agents::config_snapshot::snapshot_path(
                &orchestration_home(&f).join(".kaya"),
                "opencode",
            )
            .exists());
            std::fs::write(
                agent_config_path(&f, "opencode"),
                r#"{"model":"kaya/kimi-for-coding","provider":"user-owned"}"#,
            )
            .unwrap();

            let (notes, result) = mutate_gw!(&mut f, op, &GatewaySyncMode::Disabled);
            let error = result.expect_err(&format!("sync notes: {notes:?}"));
            assert_eq!(error, "snapshot_restore_mismatch:opencode:1");
            assert!(
                kaya_core::agents::config_snapshot::snapshot_path(
                    &orchestration_home(&f).join(".kaya"),
                    "opencode",
                )
                .exists(),
                "恢复未收敛时必须保留快照等待重试"
            );
        }
    }

    #[test]
    fn strict_sync_fails_on_takeover_not_restorable() {
        let mut f = fixture();
        orchestration_home(&f);
        let created = upsert(&mut f, provider("", "Kimi"), Some("sk-real")).unwrap();
        let id = created[0].id.clone();
        let gw = gw_active(&["claude-code"]);
        let (_notes, result) =
            mutate_gw!(&mut f, bind_op("claude-code", &id, "kimi-for-coding"), &gw);
        assert!(result.is_ok(), "got: {result:?}");

        let tampered = agent_config_text(&f, "claude-code")
            .replace("http://127.0.0.1:19737", "http://127.0.0.1:11434/v1");
        assert_ne!(tampered, agent_config_text(&f, "claude-code"));
        std::fs::write(agent_config_path(&f, "claude-code"), &tampered).unwrap();

        let (_notes, result) = mutate_gw!(&mut f, LibraryOp::Sync, &gw);
        assert_eq!(
            result.unwrap_err(),
            "takeover_not_restorable:claude-code",
            "严格同步不得把不可恢复的降级接管当作已收敛"
        );
        assert_eq!(agent_config_text(&f, "claude-code"), tampered);
    }

    #[test]
    fn strict_sync_fails_when_revoke_leaves_kaya_marks() {
        let mut f = fixture();
        orchestration_home(&f);
        let created = upsert(&mut f, provider("", "Kimi"), Some("sk-real")).unwrap();
        let id = created[0].id.clone();
        mutate_gw!(
            &mut f,
            bind_op("claude-code", &id, "kimi-for-coding"),
            &gw_active(&["claude-code"]),
        )
        .1
        .unwrap();
        let root = orchestration_home(&f).join(".kaya");
        let snapshot_path = kaya_core::agents::config_snapshot::snapshot_path(&root, "claude-code");
        let mut snapshot: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&snapshot_path).unwrap()).unwrap();
        snapshot["keys"]["env.ANTHROPIC_AUTH_TOKEN"] = serde_json::json!("kayagw_claude-code_test");
        std::fs::write(
            &snapshot_path,
            serde_json::to_string_pretty(&snapshot).unwrap(),
        )
        .unwrap();

        let (notes, result) = mutate_gw!(&mut f, LibraryOp::Sync, &GatewaySyncMode::Disabled);
        let error = result.expect_err(&format!("撤除未收敛必须冒错: {notes:?}"));
        assert_eq!(error, "verify_failed:claude-code");
        assert!(snapshot_path.exists(), "未恢复快照必须保留供后续重试");
    }

    // ------------------------------------------------------------------
    // v2 数据模型 serde(2026-10-16,model-provider-hierarchy Task 4)
    // ------------------------------------------------------------------

    fn v2_provider_fixture() -> ModelProvider {
        ModelProvider {
            id: "p_ab12cd34".into(),
            name: "DeepSeek".into(),
            preset_id: None,
            chat: Some(ChatEndpointV2 {
                base_url: "https://api.deepseek.com".into(),
                reasoning_model: None,
                thinking: "auto".into(),
                max_context_messages: None,
                enabled: true,
            }),
            anthropic: None,
            openai: Some(ProviderEndpointV2 {
                base_url: "https://api.deepseek.com".into(),
                wire: default_wire(),
                enabled: true,
            }),
            auth_kind: None,
            legacy_entry_id: None,
            models: vec![ProviderModel {
                id: "deepseek-chat".into(),
                vision: None,
                enabled: true,
                responses_via_chat: false,
                source: default_model_source(),
                protocols: Vec::new(),
                slug: None,
                context_window: None,
                max_output_tokens: None,
                display_name: None,
                capabilities: Vec::new(),
                thinking: None,
                effective_thinking: None,
                thinking_efforts: Vec::new(),
                thinking_default: None,
                effective_thinking_efforts: Vec::new(),
            }],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: BTreeMap::new(),
        }
    }

    /// 全缺省字段往返:auth_kind(api_key)/ source:"manual" / enabled:true /
    /// 空 protocols / vision(auto)/ wire:"chat" 一律不落盘;反序列化后
    /// 缺省值逐字段还原,往返相等。
    #[test]
    fn v2_provider_defaults_round_trip_omits_default_keys() {
        let provider = v2_provider_fixture();
        let json = serde_json::to_value(&provider).unwrap();
        assert!(json.get("auth_kind").is_none(), "api_key 不落盘: {json}");
        assert!(json.get("preset_id").is_none(), "None 不落盘: {json}");
        assert!(json.get("legacy_entry_id").is_none());
        assert!(json.get("models_fetched_at").is_none());
        assert!(json.get("models_fetch_error").is_none());
        let chat = json.get("chat").expect("chat 端点必须落盘");
        assert!(chat.get("enabled").is_none(), "enabled:true 不落盘: {chat}");
        let openai = json.get("openai").expect("openai 端点必须落盘");
        assert!(openai.get("wire").is_none(), "wire:chat 不落盘: {openai}");
        assert!(openai.get("enabled").is_none());
        let model = &json["models"][0];
        assert!(model.get("enabled").is_none(), "model enabled:true 不落盘");
        assert!(model.get("source").is_none(), "source:manual 不落盘");
        assert!(model.get("protocols").is_none(), "空 protocols 不落盘");
        assert!(model.get("vision").is_none(), "vision 缺省(auto)不落盘");
        assert!(model.get("slug").is_none());
        let back: ModelProvider = serde_json::from_value(json).unwrap();
        assert_eq!(back, provider);
    }

    /// 非缺省值全部落盘并往返:auth_kind:"oauth"、enabled:false、
    /// source:"auto"、受限 protocols、vision:"on"、wire:"both"、
    /// legacy_entry_id / slug / preset_id / 拉取时间戳与错误。
    #[test]
    fn v2_provider_non_defaults_round_trip_persisted() {
        let mut provider = v2_provider_fixture();
        provider.preset_id = Some("deepseek".into());
        provider.auth_kind = Some("oauth".into());
        provider.legacy_entry_id = Some("m_ab12cd34".into());
        provider.models_fetched_at = Some("2026-10-16T00:00:00Z".into());
        provider.models_fetch_error = Some("timeout".into());
        if let Some(openai) = &mut provider.openai {
            openai.wire = "both".into();
            openai.enabled = false;
        }
        provider.models[0].source = "auto".into();
        provider.models[0].enabled = false;
        provider.models[0].protocols = vec!["chat".into(), "openai".into()];
        provider.models[0].vision = Some("on".into());
        provider.models[0].slug = Some("deepseek".into());
        let json = serde_json::to_value(&provider).unwrap();
        assert_eq!(json["auth_kind"], "oauth", "oauth 必须落盘");
        assert_eq!(json["legacy_entry_id"], "m_ab12cd34");
        assert_eq!(json["preset_id"], "deepseek");
        assert_eq!(json["openai"]["wire"], "both");
        assert_eq!(json["openai"]["enabled"], false);
        assert_eq!(json["models"][0]["source"], "auto");
        assert_eq!(json["models"][0]["enabled"], false);
        assert_eq!(
            json["models"][0]["protocols"],
            serde_json::json!(["chat", "openai"])
        );
        assert_eq!(json["models"][0]["vision"], "on");
        let back: ModelProvider = serde_json::from_value(json).unwrap();
        assert_eq!(back, provider);
    }

    /// v2 库形状:version 恒 2,providers 缺省为空数组可反序列化。
    #[test]
    fn v2_library_round_trip() {
        let lib = ModelLibraryV2 {
            version: 2,
            providers: vec![v2_provider_fixture()],
        };
        let json = serde_json::to_value(&lib).unwrap();
        assert_eq!(json["version"], 2);
        let back: ModelLibraryV2 = serde_json::from_value(json).unwrap();
        assert_eq!(back, lib);
        let empty: ModelLibraryV2 =
            serde_json::from_value(serde_json::json!({ "version": 2 })).unwrap();
        assert!(empty.providers.is_empty());
    }

    /// 三种历史形状都能经 `binding_pair` 读出(M-10 后唯一解析器):
    /// 裸字符串与 `{entry_id, ...}` 进 legacy 迁移通道(provider_id 装
    /// 老 entry id、model_id 恒 None),via_gateway / kaya_managed 原样
    /// 保留;新形状进正式字段。
    #[test]
    fn binding_pair_reads_all_three_shapes() {
        let bare = binding_pair(&serde_json::json!("m_ab12cd34")).unwrap();
        assert!(bare.legacy);
        assert_eq!(bare.provider_id, "m_ab12cd34");
        assert_eq!(bare.model_id, None);
        assert_eq!(bare.via_gateway, None);
        assert_eq!(bare.kaya_managed, None);

        let obj = binding_pair(&serde_json::json!({
            "entry_id": "m_ab12cd34",
            "via_gateway": true,
            "kaya_managed": true,
        }))
        .unwrap();
        assert!(obj.legacy);
        assert_eq!(obj.provider_id, "m_ab12cd34");
        assert_eq!(obj.via_gateway, Some(true));
        assert_eq!(obj.kaya_managed, Some(true));

        let new = binding_pair(&serde_json::json!({
            "provider_id": "p_ab12cd34",
            "model_id": "deepseek-chat",
            "via_gateway": false,
        }))
        .unwrap();
        assert!(!new.legacy);
        assert_eq!(new.provider_id, "p_ab12cd34");
        assert_eq!(new.model_id.as_deref(), Some("deepseek-chat"));
        assert_eq!(new.via_gateway, Some(false));
        assert_eq!(new.kaya_managed, None);
    }

    /// 2026-10-19(Task 2):`only_bound_model` 是新增可选字段 —— 老绑定
    /// 缺省读 false(向后兼容),显式 true / false 都原样读出。
    #[test]
    fn binding_pair_reads_only_bound_model_and_defaults_false() {
        let missing = binding_pair(&serde_json::json!({
            "provider_id": "p_aaaa0001",
            "model_id": "deepseek-v4",
            "via_gateway": true
        }))
        .unwrap();
        assert!(!missing.only_bound_model, "老绑定缺省必须读成 false");

        let on = binding_pair(&serde_json::json!({
            "provider_id": "p_aaaa0001",
            "model_id": "deepseek-v4",
            "via_gateway": true,
            "only_bound_model": true
        }))
        .unwrap();
        assert!(on.only_bound_model);

        let off = binding_pair(&serde_json::json!({
            "provider_id": "p_aaaa0001",
            "model_id": "deepseek-v4",
            "via_gateway": true,
            "only_bound_model": false
        }))
        .unwrap();
        assert!(!off.only_bound_model);
    }

    /// 序列化只写新形状:读入再写回不出现 entry_id / legacy_entry_id;
    /// None 的 via_gateway / kaya_managed 与 false 的 only_bound_model 不落盘。
    #[test]
    fn binding_v2_serializes_new_shape_only() {
        // legacy 形状经 `binding_pair` 读出、迁移改写后以 BindingV2 落盘。
        let legacy = BindingV2 {
            provider_id: "p_ab12cd34".into(),
            model_id: "deepseek-chat".into(),
            via_gateway: Some(true),
            kaya_managed: None,
            only_bound_model: false,
            global_takeover: false,
            legacy_entry_id: None,
        };
        let json = serde_json::to_value(&legacy).unwrap();
        assert!(json.get("entry_id").is_none(), "老形状字段不落盘: {json}");
        assert!(json.get("legacy_entry_id").is_none());
        assert_eq!(json["via_gateway"], true);
        assert!(
            json.get("only_bound_model").is_none(),
            "false 不落盘: {json}"
        );
        assert!(
            json.get("global_takeover").is_none(),
            "false 不落盘: {json}"
        );

        let minimal = BindingV2 {
            provider_id: "p_ab12cd34".into(),
            model_id: "deepseek-chat".into(),
            via_gateway: None,
            kaya_managed: None,
            only_bound_model: false,
            global_takeover: false,
            legacy_entry_id: None,
        };
        assert_eq!(
            serde_json::to_value(&minimal).unwrap(),
            serde_json::json!({
                "provider_id": "p_ab12cd34",
                "model_id": "deepseek-chat",
            }),
            "Option 缺省不落盘"
        );

        let scoped = BindingV2 {
            provider_id: "p_ab12cd34".into(),
            model_id: "deepseek-chat".into(),
            via_gateway: Some(true),
            kaya_managed: None,
            only_bound_model: true,
            global_takeover: true,
            legacy_entry_id: None,
        };
        assert_eq!(
            serde_json::to_value(&scoped).unwrap()["only_bound_model"],
            serde_json::Value::Bool(true),
            "true 必须落盘"
        );
        assert_eq!(
            serde_json::to_value(&scoped).unwrap()["global_takeover"],
            serde_json::Value::Bool(true),
            "true 必须落盘"
        );
    }

    // ------------------------------------------------------------------
    // v1→v2 迁移矩阵(2026-10-16,model-provider-hierarchy Task 5)
    // ------------------------------------------------------------------

    /// 写一份 v1 库文件(entries JSON 原文 + 可选 bindings 对象原文)。
    fn write_v1_store(f: &Fixture, entries: &str, bindings: Option<&str>) {
        let bindings = bindings
            .map(|b| format!(r#","bindings":{b}"#))
            .unwrap_or_default();
        std::fs::write(
            &f.store,
            format!(r#"{{"version":1,"entries":{entries}{bindings}}}"#),
        )
        .unwrap();
    }

    fn migrate_v2(f: &mut Fixture) -> Option<String> {
        migrate_store_v1_to_v2(&f.store, &mut f.keys).unwrap()
    }

    fn migrated_providers(f: &Fixture) -> Vec<ModelProvider> {
        let store = read_store(&f.store).unwrap();
        providers_of(&store).unwrap()
    }

    /// 矩阵 1:单 chat 切片 entry → 一个 provider + 1 model
    ///(protocols=["chat"]);端点去 model 归并、extras 保留;旧文件留底
    /// `.migrated-v1-<ts>`。
    #[test]
    fn migrate_v2_single_chat_slice_entry() {
        let mut f = fixture();
        write_v1_store(
            &f,
            r#"[{"id":"m_ab12cd34","name":"DeepSeek","chat":{"base_url":"https://api.deepseek.com","model":"deepseek-chat","reasoning_model":"deepseek-reasoner","thinking":"auto","max_context_messages":20}}]"#,
            None,
        );
        let msg = migrate_v2(&mut f).expect("v1 库必须触发迁移");
        assert!(msg.contains("1 v1 entries"), "got: {msg}");
        let store = read_store(&f.store).unwrap();
        assert_eq!(store["version"], 2);
        assert!(store.get("entries").is_none(), "entries 键必须移除");
        let providers = migrated_providers(&f);
        assert_eq!(providers.len(), 1);
        let p = &providers[0];
        assert!(
            p.id.starts_with("p_") && p.id.len() == 10,
            "provider id 必须是 p_+8hex, got: {}",
            p.id
        );
        assert_eq!(p.name, "DeepSeek");
        assert_eq!(p.legacy_entry_id.as_deref(), Some("m_ab12cd34"));
        let chat = p.chat.as_ref().expect("chat 端点必须保留");
        assert_eq!(chat.base_url, "https://api.deepseek.com");
        assert_eq!(chat.reasoning_model.as_deref(), Some("deepseek-reasoner"));
        assert_eq!(chat.thinking, "auto");
        assert_eq!(chat.max_context_messages, Some(20));
        assert!(p.anthropic.is_none() && p.openai.is_none());
        assert_eq!(p.models.len(), 1);
        assert_eq!(p.models[0].id, "deepseek-chat");
        assert_eq!(p.models[0].protocols, vec!["chat".to_string()]);
        assert_eq!(p.models[0].source, "manual");
        // 旧文件留底(同 rename_migrated 先例的「不丢原件」)。
        let backup = std::fs::read_dir(f.store.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("model-library.json.migrated-v1-")
            });
        assert!(backup, "必须留底 .migrated-v1-<ts>");
    }

    /// 矩阵 2:三切片同 model → 1 model、protocols 全;三端点都去 model
    /// 归并,openai 的 wire 声明保留。
    #[test]
    fn migrate_v2_same_model_across_slices_merges_protocols() {
        let mut f = fixture();
        write_v1_store(
            &f,
            r#"[{"id":"m_ab12cd34","name":"Kimi","chat":{"base_url":"https://api.kimi.com","model":"kimi-for-coding","thinking":"auto"},"anthropic":{"base_url":"https://api.kimi.com/anthropic","model":"kimi-for-coding"},"openai":{"base_url":"https://api.kimi.com/v1","model":"kimi-for-coding","wire":"both"}}]"#,
            None,
        );
        migrate_v2(&mut f).expect("必须触发迁移");
        let p = &migrated_providers(&f)[0];
        assert_eq!(p.models.len(), 1);
        assert_eq!(p.models[0].id, "kimi-for-coding");
        assert_eq!(
            p.models[0].protocols,
            vec![
                "chat".to_string(),
                "anthropic".to_string(),
                "openai".to_string()
            ]
        );
        assert_eq!(p.openai.as_ref().unwrap().wire, "both", "wire 声明保留");
        assert!(p.anthropic.is_some() && p.chat.is_some());
    }

    /// 矩阵 3:三切片不同 model → 3 models 各自 protocols;仅首个
    ///(chat/anthropic/openai 优先级)继承 entry.slug,其余由库级 backfill
    /// 按 model id 派生(`ensure_model_slugs`)。
    #[test]
    fn migrate_v2_distinct_models_per_slice() {
        let mut f = fixture();
        write_v1_store(
            &f,
            r#"[{"id":"m_ab12cd34","name":"Multi","slug":"multi","chat":{"base_url":"https://a","model":"m-chat","thinking":"on"},"anthropic":{"base_url":"https://b","model":"m-anth"},"openai":{"base_url":"https://c","model":"m-oai"}}]"#,
            None,
        );
        migrate_v2(&mut f).expect("必须触发迁移");
        let p = &migrated_providers(&f)[0];
        assert_eq!(p.models.len(), 3);
        assert_eq!(p.models[0].id, "m-chat");
        assert_eq!(p.models[0].protocols, vec!["chat".to_string()]);
        assert_eq!(
            p.models[0].slug.as_deref(),
            Some("multi"),
            "首个模型继承 slug"
        );
        assert_eq!(p.models[1].id, "m-anth");
        assert_eq!(p.models[1].protocols, vec!["anthropic".to_string()]);
        assert_eq!(
            p.models[1].slug.as_deref(),
            Some("m-anth"),
            "非首个模型 backfill 派生(model id)"
        );
        assert_eq!(p.models[2].id, "m-oai");
        assert_eq!(p.models[2].protocols, vec!["openai".to_string()]);
        assert_eq!(p.models[2].slug.as_deref(), Some("m-oai"));
    }

    /// 矩阵 4:keychain 迁移 —— `llm_api_key_<m_id>` 读旧、写
    /// `llm_api_key_<p_id>`、删旧;key 值逐字节不变。
    #[test]
    fn migrate_v2_moves_keychain_key() {
        let mut f = fixture();
        write_v1_store(
            &f,
            r#"[{"id":"m_ab12cd34","name":"DeepSeek","chat":{"base_url":"https://api.deepseek.com","model":"deepseek-chat","thinking":"auto"}}]"#,
            None,
        );
        f.keys
            .set(&api_key_name("m_ab12cd34"), "sk-live-secret")
            .unwrap();
        migrate_v2(&mut f).expect("必须触发迁移");
        assert_eq!(
            f.keys.get(&api_key_name("m_ab12cd34")).unwrap(),
            None,
            "旧键必须删除"
        );
        let pid = migrated_providers(&f)[0].id.clone();
        assert_eq!(
            f.keys.get(&api_key_name(&pid)).unwrap().as_deref(),
            Some("sk-live-secret"),
            "新键有值且逐字节不变"
        );
    }

    /// 矩阵 5:bindings 改写 —— 对象形状与裸字符串老 binding 同形改写为
    /// `{provider_id, model_id}`(model_id = 该 agent 协议端点的 model;
    /// claude-code→anthropic,kimi-code→openai);via_gateway / kaya_managed
    /// 原样保留(裸字符串老 binding 两旗标缺省不落盘)。
    #[test]
    fn migrate_v2_rewrites_bindings_to_provider_model() {
        let mut f = fixture();
        write_v1_store(
            &f,
            r#"[{"id":"m_ab12cd34","name":"Multi","chat":{"base_url":"https://a","model":"m-chat","thinking":"auto"},"anthropic":{"base_url":"https://b","model":"m-anth"},"openai":{"base_url":"https://c","model":"m-oai"}}]"#,
            Some(
                r#"{"claude-code":{"entry_id":"m_ab12cd34","via_gateway":true,"kaya_managed":true},"kimi-code":"m_ab12cd34"}"#,
            ),
        );
        migrate_v2(&mut f).expect("必须触发迁移");
        let pid = migrated_providers(&f)[0].id.clone();
        let store = read_store(&f.store).unwrap();
        let bindings = store["bindings"].as_object().unwrap();
        let claude = &bindings["claude-code"];
        assert_eq!(claude["provider_id"], pid);
        assert_eq!(
            claude["model_id"], "m-anth",
            "claude-code 取 anthropic 切片模型"
        );
        assert_eq!(claude["via_gateway"], true);
        assert_eq!(claude["kaya_managed"], true);
        assert!(claude.get("entry_id").is_none(), "老形状字段不得残留");
        let kimi = &bindings["kimi-code"];
        assert_eq!(kimi["provider_id"], pid);
        assert_eq!(kimi["model_id"], "m-oai", "kimi-code 取 openai 切片模型");
        assert!(
            kimi.get("via_gateway").is_none(),
            "裸字符串老 binding 两旗标缺省不落盘"
        );
        assert!(kimi.get("kaya_managed").is_none());
    }

    /// 矩阵 6:slug 冲突 —— 两 entry 各带同名 slug,第二个(库内唯一闸)
    /// 追加 `-<provider_id 后4位>`。
    #[test]
    fn migrate_v2_slug_conflict_gets_provider_id_suffix() {
        let mut f = fixture();
        write_v1_store(
            &f,
            r#"[
            {"id":"m_aaaa0001","name":"A","slug":"deepseek","chat":{"base_url":"https://a","model":"m1","thinking":"auto"}},
            {"id":"m_bbbb0002","name":"B","slug":"deepseek","chat":{"base_url":"https://b","model":"m2","thinking":"auto"}}
        ]"#,
            None,
        );
        migrate_v2(&mut f).expect("必须触发迁移");
        let providers = migrated_providers(&f);
        assert_eq!(providers.len(), 2);
        assert_eq!(providers[0].models[0].slug.as_deref(), Some("deepseek"));
        let second = &providers[1];
        let suffix = &second.id[second.id.len() - 4..];
        let expected = format!("deepseek-{suffix}");
        assert_eq!(second.models[0].slug.as_deref(), Some(expected.as_str()));
    }

    /// 矩阵 7:legacy 别名连续性 —— provider 定格 `legacy_entry_id` = 原
    /// m_id(legacy 别名 `kaya/<m_id>` 网关永久可解析);无 slug 老 entry 的
    /// 继承模型由库级 backfill 派生 slug(2026-10-19 Task 1),新投影别名
    /// 收敛到 `kaya/<slug>`。
    #[test]
    fn migrate_v2_legacy_alias_continuity() {
        let mut f = fixture();
        write_v1_store(
            &f,
            r#"[
            {"id":"m_aaaa0001","name":"有 slug","slug":"deepseek","chat":{"base_url":"https://a","model":"m1","thinking":"auto"}},
            {"id":"m_bbbb0002","name":"无 slug","chat":{"base_url":"https://b","model":"m2","thinking":"auto"}}
        ]"#,
            None,
        );
        migrate_v2(&mut f).expect("必须触发迁移");
        let providers = migrated_providers(&f);
        assert_eq!(providers[0].legacy_entry_id.as_deref(), Some("m_aaaa0001"));
        assert_eq!(providers[0].models[0].slug.as_deref(), Some("deepseek"));
        assert_eq!(providers[1].legacy_entry_id.as_deref(), Some("m_bbbb0002"));
        assert_eq!(
            providers[1].models[0].slug.as_deref(),
            Some("m2"),
            "无 slug 老 entry 的继承模型由 backfill 按 model id 派生"
        );
        // legacy 别名仍由 legacy_entry_id 永久可解析(网关双查),slug 只是
        // 让新投影有稳定别名。
        assert_eq!(
            provider_model_alias(&providers[1], &providers[1].models[0]),
            "kaya/m2"
        );
    }

    /// 矩阵 8:version 2 文件幂等 —— 再跑迁移 no-op,文件逐字节不变。
    #[test]
    fn migrate_v2_is_idempotent_on_v2_store() {
        let mut f = fixture();
        write_v1_store(
            &f,
            r#"[{"id":"m_ab12cd34","name":"DeepSeek","chat":{"base_url":"https://api.deepseek.com","model":"deepseek-chat","thinking":"auto"}}]"#,
            None,
        );
        migrate_v2(&mut f).expect("第一次必须迁移");
        let bytes = std::fs::read_to_string(&f.store).unwrap();
        assert!(migrate_v2(&mut f).is_none(), "v2 文件再跑必须 no-op");
        assert_eq!(
            std::fs::read_to_string(&f.store).unwrap(),
            bytes,
            "no-op 不得改写文件"
        );
    }

    // ── fix round 1(2026-10-16,review Important):留底 / 写盘失败回滚 keychain ──

    /// 留底失败(fs::copy 到已存在目录):已搬移的 keychain key 必须回滚 ——
    /// 旧键仍在(值逐字节不变)、新键已清、库文件逐字节未变;重试自愈。
    #[test]
    fn migrate_v2_backup_failure_rolls_back_keychain() {
        let mut f = fixture();
        write_v1_store(
            &f,
            r#"[{"id":"m_ab12cd34","name":"DeepSeek","chat":{"base_url":"https://api.deepseek.com","model":"deepseek-chat","thinking":"auto"}}]"#,
            None,
        );
        f.keys
            .set(&api_key_name("m_ab12cd34"), "sk-live-secret")
            .unwrap();
        let original = std::fs::read_to_string(&f.store).unwrap();
        // 留底路径是已存在目录 → fs::copy 必失败(跨平台确定性注入)。
        let backup_dir = f.store.parent().unwrap().join("backup-is-a-dir");
        std::fs::create_dir(&backup_dir).unwrap();
        let err =
            migrate_store_v1_to_v2_with_backup(&f.store, &backup_dir, &mut f.keys).unwrap_err();
        assert!(err.contains("backup"), "got: {err}");
        assert_eq!(
            std::fs::read_to_string(&f.store).unwrap(),
            original,
            "库文件逐字节未变"
        );
        assert_eq!(
            f.keys.get(&api_key_name("m_ab12cd34")).unwrap().as_deref(),
            Some("sk-live-secret"),
            "旧键必须回滚还原"
        );
        assert!(
            !f.keys.map.keys().any(|k| k != &api_key_name("m_ab12cd34")),
            "新键不得残留: {:?}",
            f.keys.map.keys()
        );
        // 重试(留底路径正常)必须成功:key 落在新 p_id 键下,旧键删除。
        let ok_backup = f.store.parent().unwrap().join("ok.migrated-v1-test");
        migrate_store_v1_to_v2_with_backup(&f.store, &ok_backup, &mut f.keys)
            .unwrap()
            .expect("重试必须成功");
        assert_eq!(f.keys.get(&api_key_name("m_ab12cd34")).unwrap(), None);
        let pid = migrated_providers(&f)[0].id.clone();
        assert_eq!(
            f.keys.get(&api_key_name(&pid)).unwrap().as_deref(),
            Some("sk-live-secret")
        );
    }

    /// 写盘失败(`write_atomic` 的 tmp 路径被目录占位):同样回滚 ——
    /// 旧键仍在、新键已清、库文件未变(留底已产生,重试会覆盖,无害)。
    #[test]
    fn migrate_v2_write_failure_rolls_back_keychain() {
        let mut f = fixture();
        write_v1_store(
            &f,
            r#"[{"id":"m_ab12cd34","name":"DeepSeek","chat":{"base_url":"https://api.deepseek.com","model":"deepseek-chat","thinking":"auto"}}]"#,
            None,
        );
        f.keys
            .set(&api_key_name("m_ab12cd34"), "sk-live-secret")
            .unwrap();
        let original = std::fs::read_to_string(&f.store).unwrap();
        // write_atomic 的 tmp 路径(<store 去 .json>.kaya-tmp)被目录占位 →
        // open 必失败(跨平台确定性注入)。
        let tmp_dir = f.store.with_extension("kaya-tmp");
        std::fs::create_dir(&tmp_dir).unwrap();
        let backup = f.store.parent().unwrap().join("ok.migrated-v1-test");
        let err = migrate_store_v1_to_v2_with_backup(&f.store, &backup, &mut f.keys).unwrap_err();
        assert!(err.contains("kaya-tmp"), "got: {err}");
        assert!(backup.exists(), "留底在写盘前已产生");
        assert_eq!(
            std::fs::read_to_string(&f.store).unwrap(),
            original,
            "库文件逐字节未变"
        );
        assert_eq!(
            f.keys.get(&api_key_name("m_ab12cd34")).unwrap().as_deref(),
            Some("sk-live-secret"),
            "旧键必须回滚还原"
        );
        assert!(
            !f.keys.map.keys().any(|k| k != &api_key_name("m_ab12cd34")),
            "新键不得残留: {:?}",
            f.keys.map.keys()
        );
    }

    /// Phase 3 Task 6 review M5:`oauth_token_present` 把空白 / 空格 access
    /// token 与「无包」同口径(网关装配同样 trim 后判空),避免两处漂移。
    #[test]
    fn oauth_token_present_trims_blank_access_tokens() {
        struct K(Option<&'static str>);
        impl KeyStore for K {
            fn set(&mut self, _key: &str, _value: &str) -> Result<(), String> {
                Ok(())
            }
            fn delete(&mut self, _key: &str) -> Result<(), String> {
                Ok(())
            }
            fn get(&self, _key: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn oauth_access_token(&self, _provider_id: &str) -> Result<Option<String>, String> {
                Ok(self.0.map(str::to_string))
            }
        }
        assert_eq!(
            K(Some("ACCESS")).oauth_credential("p").unwrap_err(),
            "model_oauth_credential_unimplemented"
        );
        for (value, expected) in [
            (Some("ACCESS"), true),
            (Some("  ACCESS  "), true),
            (Some(""), false),
            (Some("   "), false),
            (None, false),
        ] {
            assert_eq!(
                K(value).oauth_token_present("p_x").unwrap(),
                expected,
                "{value:?}"
            );
        }
    }

    // ── PR#105 review C1(2026-10-17):迁移两阶段重排 + 回滚安全闸 ──────

    /// 重排钉死:map 级迁移本体只「读旧 → 写新」,旧键保留到调用方提交
    /// v2 文件成功之后才删(崩溃窗口内旧凭据仍可用,重试可再搬)。
    #[test]
    fn migrate_v2_phase_a_writes_new_key_but_keeps_old() {
        let mut f = fixture();
        write_v1_store(
            &f,
            r#"[{"id":"m_ab12cd34","name":"DeepSeek","chat":{"base_url":"https://api.deepseek.com","model":"deepseek-chat","thinking":"auto"}}]"#,
            None,
        );
        f.keys
            .set(&api_key_name("m_ab12cd34"), "sk-live-secret")
            .unwrap();
        let mut store = read_store(&f.store).unwrap();
        let outcome = migrate_v1_to_v2(&mut store, &mut f.keys).unwrap();
        assert_eq!(outcome.moved_keys.len(), 1);
        let (old, new) = &outcome.moved_keys[0];
        assert_eq!(old, &api_key_name("m_ab12cd34"));
        assert_eq!(
            f.keys.get(old).unwrap().as_deref(),
            Some("sk-live-secret"),
            "第一阶段旧键必须保留(删旧是提交后的第二阶段)"
        );
        assert_eq!(
            f.keys.get(new).unwrap().as_deref(),
            Some("sk-live-secret"),
            "新键已写且逐字节不变"
        );
    }

    /// 核心回归(旧序的丢 key 场景):第一阶段完成后、提交 v2 文件前
    /// 「崩溃」(map 级本体跑完、触发器未落盘)→ 重试必须自愈且零丢失:
    /// 旧序下此刻旧键已删、新键挂在上一趟随机 p_id 下永久孤儿。
    #[test]
    fn migrate_v2_crash_before_commit_then_retry_loses_nothing() {
        let mut f = fixture();
        write_v1_store(
            &f,
            r#"[{"id":"m_ab12cd34","name":"DeepSeek","chat":{"base_url":"https://api.deepseek.com","model":"deepseek-chat","thinking":"auto"}}]"#,
            None,
        );
        f.keys
            .set(&api_key_name("m_ab12cd34"), "sk-live-secret")
            .unwrap();
        // 崩溃点:新键已写、文件未提交(盘上仍是 v1)。
        let mut store = read_store(&f.store).unwrap();
        migrate_v1_to_v2(&mut store, &mut f.keys).unwrap();
        assert_eq!(
            read_store(&f.store).unwrap()["version"],
            1,
            "盘上仍是 v1(崩溃在提交前)"
        );
        // 重试(完整触发):成功;旧键由第二阶段删除,值落在最终 p_id 键下。
        migrate_v2(&mut f).expect("重试必须成功");
        assert_eq!(
            f.keys.get(&api_key_name("m_ab12cd34")).unwrap(),
            None,
            "提交成功后旧键删除"
        );
        let pid = migrated_providers(&f)[0].id.clone();
        assert_eq!(
            f.keys.get(&api_key_name(&pid)).unwrap().as_deref(),
            Some("sk-live-secret"),
            "key 值零丢失"
        );
    }

    /// 第二阶段删旧失败(故障注入 fail_delete):迁移仍算成功(v2 文件已
    /// 提交),warn 级 LogNote 带出,新旧键都在 —— 孤儿旧键是卫生问题,
    /// 不丢凭据、不阻断。
    #[test]
    fn migrate_v2_old_key_delete_failure_degrades_to_warn() {
        let mut f = fixture();
        write_v1_store(
            &f,
            r#"[{"id":"m_ab12cd34","name":"DeepSeek","chat":{"base_url":"https://api.deepseek.com","model":"deepseek-chat","thinking":"auto"}}]"#,
            None,
        );
        f.keys
            .set(&api_key_name("m_ab12cd34"), "sk-live-secret")
            .unwrap();
        f.keys.fail_delete = true;
        let backup = f.store.parent().unwrap().join("ok.migrated-v1-test");
        let report = {
            let _guard = STORE_LOCK.lock();
            migrate_store_v1_to_v2_locked(&f.store, &backup, &mut f.keys).unwrap()
        }
        .expect("删旧失败不得阻断已提交的迁移");
        assert!(
            report
                .warnings
                .iter()
                .any(|n| n.event_is("model_keychain_delete_failed")),
            "删旧失败必须 warn 留痕"
        );
        assert_eq!(read_store(&f.store).unwrap()["version"], 2, "文件已提交 v2");
        let pid = migrated_providers(&f)[0].id.clone();
        assert_eq!(
            f.keys.map.get(&api_key_name(&pid)).map(String::as_str),
            Some("sk-live-secret"),
            "新键在"
        );
        assert_eq!(
            f.keys
                .map
                .get(&api_key_name("m_ab12cd34"))
                .map(String::as_str),
            Some("sk-live-secret"),
            "删旧失败 → 旧键保留(卫生问题,非丢失)"
        );
    }

    /// 回滚安全闸:旧键缺失且恢复失败(全操作故障)时,新键是最后一份
    /// 凭据 —— 不得删。旧序实现忽略恢复失败仍删新键,此即丢 key 本体。
    #[test]
    fn rollback_keeps_new_key_when_old_unrecoverable() {
        let mut keys = FakeKeyStore {
            fail: true,
            ..Default::default()
        };
        keys.map
            .insert("llm_api_key_p_new00001".into(), "sk-only-copy".into());
        rollback_migrated_keys(
            &mut keys,
            &[(
                "llm_api_key_m_ab12cd34".into(),
                "llm_api_key_p_new00001".into(),
            )],
        );
        assert_eq!(
            keys.map.get("llm_api_key_p_new00001").map(String::as_str),
            Some("sk-only-copy"),
            "旧键无法确认 / 恢复时新键必须保留"
        );
    }

    /// 回滚常路径:旧键在 → 删新键;旧键缺失但可从新键恢复 → 先恢复再删。
    #[test]
    fn rollback_restores_then_deletes_new_key() {
        // 旧键在:直接删新键,旧键不动。
        let mut keys = FakeKeyStore::default();
        keys.map
            .insert("llm_api_key_m_ab12cd34".into(), "sk-old".into());
        keys.map
            .insert("llm_api_key_p_new00001".into(), "sk-new".into());
        rollback_migrated_keys(
            &mut keys,
            &[(
                "llm_api_key_m_ab12cd34".into(),
                "llm_api_key_p_new00001".into(),
            )],
        );
        assert_eq!(keys.map.get("llm_api_key_p_new00001"), None);
        assert_eq!(
            keys.map.get("llm_api_key_m_ab12cd34").map(String::as_str),
            Some("sk-old")
        );
        // 旧键缺失:从新键值恢复后再删新键。
        let mut keys = FakeKeyStore::default();
        keys.map
            .insert("llm_api_key_p_new00001".into(), "sk-new".into());
        rollback_migrated_keys(
            &mut keys,
            &[(
                "llm_api_key_m_ab12cd34".into(),
                "llm_api_key_p_new00001".into(),
            )],
        );
        assert_eq!(
            keys.map.get("llm_api_key_m_ab12cd34").map(String::as_str),
            Some("sk-new"),
            "旧键必须先恢复"
        );
        assert_eq!(
            keys.map.get("llm_api_key_p_new00001"),
            None,
            "恢复后才删新键"
        );
    }

    // ── PR#105 review I-2(2026-10-17):legacy_entry_id 定格保留 + 全库唯一闸 ──

    fn v2_provider(id: &str, name: &str, legacy: Option<&str>) -> ModelProvider {
        ModelProvider {
            id: id.into(),
            name: name.into(),
            preset_id: None,
            chat: Some(ChatEndpointV2 {
                // base_url 带 name:同测试内多 provider 互不触发查重闸。
                base_url: format!("https://{name}.example.com/v1"),
                reasoning_model: None,
                thinking: "auto".into(),
                max_context_messages: None,
                enabled: true,
            }),
            anthropic: None,
            openai: None,
            auth_kind: None,
            legacy_entry_id: legacy.map(str::to_string),
            models: vec![ProviderModel {
                id: "m1".into(),
                vision: None,
                enabled: true,
                responses_via_chat: false,
                source: default_model_source(),
                protocols: vec!["chat".to_string()],
                slug: None,
                context_window: None,
                max_output_tokens: None,
                display_name: None,
                capabilities: Vec::new(),
                thinking: None,
                effective_thinking: None,
                thinking_efforts: Vec::new(),
                thinking_default: None,
                effective_thinking_efforts: Vec::new(),
            }],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: BTreeMap::new(),
        }
    }

    /// 更新整体替换不得洗掉 / 改写迁移定格的 legacy_entry_id(与 slug /
    /// auth_kind 同口径):草稿不回传(None)或回传他值,一律保留原值。
    #[test]
    fn upsert_update_preserves_legacy_entry_id() {
        let mut f = fixture();
        let created = upsert(&mut f, v2_provider("", "Alpha", Some("m_ab12cd34")), None).unwrap();
        let pid = created[0].id.clone();
        // 不回传(None):不得洗掉。
        let out = upsert(&mut f, v2_provider(&pid, "Alpha2", None), None).unwrap();
        assert_eq!(
            out.iter()
                .find(|p| p.id == pid)
                .unwrap()
                .legacy_entry_id
                .as_deref(),
            Some("m_ab12cd34"),
            "不回传不得洗掉"
        );
        // 回传库外自由值:不得改写(定格)。
        let out = upsert(
            &mut f,
            v2_provider(&pid, "Alpha2", Some("m_ffff9999")),
            None,
        )
        .unwrap();
        assert_eq!(
            out.iter()
                .find(|p| p.id == pid)
                .unwrap()
                .legacy_entry_id
                .as_deref(),
            Some("m_ab12cd34"),
            "回传他值不得改写"
        );
    }

    /// 全库唯一闸:新增自带与别人撞车的 legacy_entry_id → sentinel 拒绝。
    #[test]
    fn upsert_insert_rejects_duplicate_legacy_entry_id() {
        let mut f = fixture();
        upsert(&mut f, v2_provider("", "Alpha", Some("m_ab12cd34")), None).unwrap();
        let err = upsert(&mut f, v2_provider("", "Beta", Some("m_ab12cd34")), None).unwrap_err();
        assert!(
            err.starts_with("model_provider_duplicate_legacy_entry_id:"),
            "got: {err}"
        );
        assert!(err.contains("m_ab12cd34"));
    }

    /// B-I-1(2026-10-18 发版 review):入库形态闸 —— legacy_entry_id 只认
    /// v1 迁移定格的 `m_`+8hex 形态;任意值 / 空串一律滤为 None(否则会
    /// 在网关 legacy 解析里遮蔽同字面 slug 的别名空间,空串铸出 `kaya/`)。
    #[test]
    fn upsert_insert_drops_malformed_legacy_entry_id() {
        let mut f = fixture();
        // 任意非 m_ 值 → None。用 slug 派生为空的 model id 复现「遮蔽 slug
        // 别名空间」的原始 bug 形态(模型有 slug 时别名本就取 slug,遮不住):
        // 修复前 legacy=Some("deepseek") 会让 `provider_model_alias` 产出
        // kaya/deepseek;修复后回退 kaya/<provider_id>。
        let mut alpha = v2_provider("", "Alpha", Some("deepseek"));
        alpha.models[0].id = "___".into();
        let out = upsert(&mut f, alpha, None).unwrap();
        let alpha = out.iter().find(|p| p.name == "Alpha").unwrap();
        assert_eq!(alpha.legacy_entry_id, None, "非 m_ 形态必须滤掉");
        assert_eq!(
            provider_model_alias(alpha, &alpha.models[0]),
            format!("kaya/{}", alpha.id),
            "被滤掉的 legacy 值不得成为网关别名"
        );
        // 空串 → None(修复前会铸出畸形别名 `kaya/`)。
        let mut beta = v2_provider("", "Beta", Some(""));
        beta.models[0].id = "___".into();
        let out = upsert(&mut f, beta, None).unwrap();
        let beta = out.iter().find(|p| p.name == "Beta").unwrap();
        assert_eq!(beta.legacy_entry_id, None, "空串必须滤掉");
        assert_eq!(
            provider_model_alias(beta, &beta.models[0]),
            format!("kaya/{}", beta.id),
            "不得铸出畸形别名 kaya/"
        );
        // 合法 m_+8hex 原样保留(前端 legacy 草稿路径不受影响)。
        let out = upsert(&mut f, v2_provider("", "Gamma", Some("m_ab12cd34")), None).unwrap();
        let gamma = out.iter().find(|p| p.name == "Gamma").unwrap();
        assert_eq!(gamma.legacy_entry_id.as_deref(), Some("m_ab12cd34"));
    }

    /// 更新改成与别人撞车同样拒(调用方意图不能静默吞掉);自带原值更新
    /// 放行(撞自己不算冲突)。
    #[test]
    fn upsert_update_rejects_colliding_legacy_entry_id() {
        let mut f = fixture();
        upsert(&mut f, v2_provider("", "Alpha", Some("m_ab12cd34")), None).unwrap();
        let created = upsert(&mut f, v2_provider("", "Beta", Some("m_bbbb0002")), None).unwrap();
        let pid_b = created
            .iter()
            .find(|p| p.name == "Beta")
            .unwrap()
            .id
            .clone();
        let err = upsert(
            &mut f,
            v2_provider(&pid_b, "Beta", Some("m_ab12cd34")),
            None,
        )
        .unwrap_err();
        assert!(
            err.starts_with("model_provider_duplicate_legacy_entry_id:"),
            "got: {err}"
        );
        let ok = upsert(
            &mut f,
            v2_provider(&pid_b, "Beta", Some("m_bbbb0002")),
            None,
        )
        .unwrap();
        assert_eq!(
            ok.iter()
                .find(|p| p.id == pid_b)
                .unwrap()
                .legacy_entry_id
                .as_deref(),
            Some("m_bbbb0002"),
            "自带原值更新必须放行"
        );
    }

    // ─── 2026-10-28:一次性迁移(自动发现行的 protocols 恢复「继承 Provider
    // 端点」)─────────────────────────────────────────────────────────────
    //
    // 旧在线发现把「本次抓取走哪条协议」当成了「模型只支持该协议」:Provider
    // 明明配了 anthropic 端点,auto 行却只认 chat → Claude Code 选不到那些
    // 模型。缺省(空 protocols)= 继承 Provider 的全部启用端点,那才是自动
    // 发现应有的语义。

    /// 造一份带历史 auto 行协议白名单的 v2 库。
    #[test]
    fn overview_migration_real_wiring_only_cleared_rows_sync_and_push() {
        let mut f = fixture();
        orchestration_home(&f);
        let created = upsert(
            &mut f,
            kimi_provider("", KIMI_BASE, "kimi-for-coding"),
            Some("sk-fake"),
        )
        .unwrap();
        let id = created[0].id.clone();
        mutate_gw!(
            &mut f,
            bind_op("kimi-code", &id, "kimi-for-coding"),
            &gw_active(&["kimi-code"]),
        )
        .1
        .unwrap();
        for cleared in [false, true] {
            let mut disk = disk_json(&f);
            disk.as_object_mut()
                .unwrap()
                .remove(AUTO_PROTOCOLS_MIGRATION_KEY);
            disk["providers"][0]["models"][0]["source"] =
                serde_json::json!(if cleared { "auto" } else { "manual" });
            disk["providers"][0]["models"][0]["protocols"] = serde_json::json!(["chat"]);
            std::fs::write(&f.store, serde_json::to_vec(&disk).unwrap()).unwrap();
            let mode = gw_active(&["kimi-code"]);
            let mut pushes = 0;
            let before = f.keys.get_calls.get();
            let (_, result) = overview_with(
                &f.store,
                &f.legacy,
                &f.home,
                &mut f.keys,
                || mode.clone(),
                |_| {
                    pushes += 1;
                },
            );
            result.unwrap();
            let reads = f.keys.get_calls.get() - before;
            assert_eq!(pushes, usize::from(cleared));
            // 正常overview仍读取状态凭据;迁移=0时与后续no-op成本相同。
            let before = f.keys.get_calls.get();
            let (_, result) = overview_with(
                &f.store,
                &f.legacy,
                &f.home,
                &mut f.keys,
                || mode.clone(),
                |_| panic!("no-op must not push"),
            );
            result.unwrap();
            let normal_reads = f.keys.get_calls.get() - before;
            if cleared {
                assert!(reads > normal_reads, "实际sync必须读取凭据");
            } else {
                assert_eq!(reads, normal_reads);
            }
            assert!(agent_config_text(&f, "kimi-code").contains("kayagw_kimi-code"));
        }
    }

    #[test]
    fn overview_protocols_migration_rewrites_actual_claude_picker() {
        let mut f = fixture();
        orchestration_home(&f);
        let p = provider("", "Provider");
        let model = p.models[0].id.clone();
        let created = upsert(&mut f, p, Some("sk-fake")).unwrap();
        let id = created[0].id.clone();
        let mode = gw_active(&["claude-code"]);
        mutate_gw!(&mut f, bind_op("claude-code", &id, &model), &mode)
            .1
            .unwrap();
        assert!(!agent_config_text(&f, "claude-code").contains("kaya/extra-auto"));
        let mut disk = disk_json(&f);
        disk.as_object_mut()
            .unwrap()
            .remove(AUTO_PROTOCOLS_MIGRATION_KEY);
        disk["providers"][0]["models"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "id":"extra-auto", "slug":"extra-auto", "source":"auto", "protocols":["chat"]
            }));
        std::fs::write(&f.store, serde_json::to_vec(&disk).unwrap()).unwrap();
        let mut pushes = 0;
        let (_, result) = overview_with(
            &f.store,
            &f.legacy,
            &f.home,
            &mut f.keys,
            || mode.clone(),
            |_| pushes += 1,
        );
        result.unwrap();
        assert_eq!(pushes, 1);
        assert!(agent_config_text(&f, "claude-code").contains("kaya/extra-auto"));
    }

    #[test]
    fn auto_protocols_migration_preserves_bad_values_and_log_deduplicates_by_category() {
        let f = fixture();
        let bad = serde_json::json!([null, false, "bad", {"models": false}, {"models": [null, {"source":"auto","protocols":42}]}]);
        let mut values = bad.as_array().unwrap().clone();
        values.push(serde_json::json!({"models":[{"source":"auto","protocols":["chat"]}]}));
        std::fs::write(
            &f.store,
            serde_json::to_vec(&serde_json::json!({"version":2,"providers":values})).unwrap(),
        )
        .unwrap();
        let report =
            migrate_auto_protocols_with_backup(&f.store, &f.store.with_extension("backup"))
                .unwrap()
                .unwrap();
        assert_eq!(report.cleared, 1);
        assert_eq!(
            &disk_json(&f)["providers"].as_array().unwrap()[..bad.as_array().unwrap().len()],
            bad.as_array().unwrap()
        );
        let path = &f.store;
        assert_eq!(
            migration_auto_protocols_note(path, Err("auto_protocols_read_failed:private 1".into()))
                .len(),
            1
        );
        assert!(migration_auto_protocols_note(
            path,
            Err("auto_protocols_read_failed:private 2".into())
        )
        .is_empty());
        assert_eq!(
            migration_auto_protocols_note(path, Err("backup failed".into())).len(),
            1
        );
        assert!(migration_auto_protocols_note(path, Ok(None)).is_empty());
        assert_eq!(
            migration_auto_protocols_note(path, Err("backup failed".into())).len(),
            1
        );
        let notes = migration_auto_protocols_note(
            path,
            Ok(Some(AutoProtocolsMigrationReport {
                cleared: 0,
                backup: None,
            })),
        );
        assert!(notes[0].payload.get("backup").is_none());
    }

    #[test]
    fn strict_sync_priority_foreign_then_migration_then_agent_errors() {
        let mut f = fixture();
        orchestration_home(&f);
        seed_auto_protocols_store(&f);
        inject_write_store_failure(&f);
        f.keys.fail_get = true;
        let (_, result) = mutate_gw!(&mut f, LibraryOp::Sync, &GatewaySyncMode::ForeignOwned);
        assert_eq!(result.unwrap_err(), "agent_model_sync_foreign_owned");
        let (_, result) = mutate_gw!(&mut f, LibraryOp::Sync, &GatewaySyncMode::Disabled);
        assert_eq!(result.unwrap_err(), "model_library_migration_pending");
    }

    #[test]
    fn strict_capture_failure_is_error_but_endpoint_bookkeeping_remains_warning() {
        let mut f = fixture();
        orchestration_home(&f);
        let created = upsert(
            &mut f,
            kimi_provider("", KIMI_BASE, "kimi-for-coding"),
            Some("sk-fake"),
        )
        .unwrap();
        let id = created[0].id.clone();
        let mode = gw_active(&["kimi-code"]);
        mutate_gw!(&mut f, bind_op("kimi-code", &id, "kimi-for-coding"), &mode)
            .1
            .unwrap();
        let snapshot =
            kaya_core::agents::config_snapshot::snapshot_path(&f.home.join(".kaya"), "kimi-code");
        std::fs::write(&snapshot, "corrupt").unwrap();
        // 已达期望形态时只补端点证据,失败仍属告警。
        assert!(mutate_gw!(&mut f, LibraryOp::Sync, &mode).1.is_ok());
        let mut disk = disk_json(&f);
        disk["providers"][0]["models"][0]["context_window"] = serde_json::json!(262144);
        std::fs::write(&f.store, serde_json::to_vec(&disk).unwrap()).unwrap();
        let (notes, result) = mutate_gw!(&mut f, LibraryOp::Sync, &mode);
        assert!(result.is_err(), "未完成接管不得报同步成功: {notes:?}");
        assert!(
            notes.iter().any(|n| n.contains("snapshot_capture_failed")),
            "{notes:?}"
        );
        assert_eq!(std::fs::read_to_string(snapshot).unwrap(), "corrupt");
    }

    #[test]
    fn removing_one_million_model_restores_default_picker_and_projection() {
        let mut f = fixture();
        orchestration_home(&f);
        let mut p = provider("", "Claude");
        p.models[0].id = "large".into();
        p.models[0].context_window = Some(1_048_576);
        let mut small = p.models[0].clone();
        small.id = "small".into();
        small.context_window = Some(200_000);
        p.models.push(small);
        let created = upsert(&mut f, p, Some("sk-fake")).unwrap();
        let id = created[0].id.clone();
        let mode = gw_active(&["claude-code"]);
        mutate_gw!(&mut f, bind_op("claude-code", &id, "large"), &mode)
            .1
            .unwrap();
        let large_alias = model_alias(&created[0], "large");
        assert!(agent_config_text(&f, "claude-code").contains("[1m]"));
        // 先把默认绑定切回保留模型,再删除1M行;picker及路由目录不留陈旧变体。
        mutate_gw!(&mut f, bind_op("claude-code", &id, "small"), &mode)
            .1
            .unwrap();
        let mut p = providers_of(&load_library(&f.store).unwrap())
            .unwrap()
            .remove(0);
        p.models.retain(|m| m.id != "large");
        let (_, result) = mutate_gw!(
            &mut f,
            LibraryOp::Upsert {
                edit: fixture_edit(&f, &p.id),
                provider: Box::new(p),
                api_key: None,
                clear_api_key: false,
            },
            &mode,
        );
        let providers = result.unwrap();
        let text = agent_config_text(&f, "claude-code");
        assert!(!text.contains("[1m]"), "{text}");
        assert!(!text.contains(&large_alias), "{text}");
        let small_alias = model_alias(&providers[0], "small");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["env"]["ANTHROPIC_MODEL"], small_alias);
        let rows = crate::agent_model_sync::project_catalog_rows(
            &providers,
            "claude-code",
            &id,
            "small",
            &crate::agent_model_sync::CredentialGate::authoritative(
                &std::collections::HashSet::from([id.clone()]),
            ),
            false,
        );
        assert!(rows.iter().any(|r| r.alias == small_alias));
        assert!(rows
            .iter()
            .all(|r| r.alias != large_alias && r.context_window != Some(1_048_576)));
    }

    #[test]
    fn deleting_bound_one_million_model_revokes_route_and_default() {
        let mut f = fixture();
        orchestration_home(&f);
        let mut p = provider("", "Large");
        p.models[0].context_window = Some(1_048_576);
        let model_id = p.models[0].id.clone();
        let created = upsert(&mut f, p, Some("sk-fake")).unwrap();
        let id = created[0].id.clone();
        let mode = gw_active(&["claude-code"]);
        mutate_gw!(&mut f, bind_op("claude-code", &id, &model_id), &mode)
            .1
            .unwrap();
        assert!(agent_config_text(&f, "claude-code").contains("[1m]"));
        let mut p = created[0].clone();
        p.models.clear();
        mutate_gw!(
            &mut f,
            LibraryOp::Upsert {
                edit: fixture_edit(&f, &p.id),
                provider: Box::new(p),
                api_key: None,
                clear_api_key: false,
            },
            &mode,
        )
        .1
        .unwrap();
        assert!(store_bindings(&f, "claude-code").is_none());
        let text = agent_config_text(&f, "claude-code");
        assert!(!text.contains("[1m]") && !text.contains("kaya/"), "{text}");
    }

    #[test]
    fn missing_preset_contract_is_noop() {
        for preset in [None, Some("unknown-preset")] {
            let mut p = provider("p_ab12cd34", "Custom");
            p.preset_id = preset.map(str::to_string);
            let before = serde_json::to_value(&p).unwrap();
            enforce_chatgpt_upstream_contract(&mut p);
            assert_eq!(serde_json::to_value(&p).unwrap(), before);
        }
    }

    /// 目录 preset 不存在时固定契约必须 no-op,并且经**写盘漏斗**零副作用
    /// (2026-11-15,台账 #144 后续复审:既有用例只调纯函数,不证明落盘)。
    ///
    /// 契约的事实源是目录 preset;preset 缺失(未知 id / None)时没有
    /// canonical 端点可依 —— 只能原样保留草稿,不得写回 canonical 常量、
    /// 不得改 wire、不得把停用的切片悄悄启用。
    #[test]
    fn missing_preset_contract_is_noop_through_the_write_funnel() {
        let mut f = fixture();
        let mut p = provider("p_ab12cd34", "Custom");
        p.preset_id = Some("unknown-preset".into());
        // 与 ChatGPT canonical 明显不同的草稿:契约若误按硬编码常量处理,
        // 这些值会被改写。
        p.chat = Some(ChatEndpointV2 {
            base_url: "https://draft.example/v1".into(),
            reasoning_model: None,
            thinking: "auto".into(),
            max_context_messages: None,
            enabled: false,
        });
        p.anthropic = Some(ProviderEndpointV2 {
            base_url: "https://draft.example/anthropic".into(),
            wire: "chat".into(),
            enabled: false,
        });
        p.openai = Some(ProviderEndpointV2 {
            base_url: "https://draft.example/openai".into(),
            wire: "chat".into(),
            enabled: false,
        });
        let draft = serde_json::json!({
            "chat": {"base_url": "https://draft.example/v1", "enabled": false, "thinking": "auto"},
            "anthropic": {"base_url": "https://draft.example/anthropic", "wire": "chat", "enabled": false},
            "openai": {"base_url": "https://draft.example/openai", "wire": "chat", "enabled": false},
        });

        let stored = upsert(&mut f, p, Some("sk-fake")).expect("未知 preset 不得让保存失败");
        assert_eq!(stored[0].preset_id.as_deref(), Some("unknown-preset"));
        let on_disk = disk_json(&f);
        let saved = &on_disk["providers"][0];
        for (slice, expected) in draft.as_object().unwrap() {
            for (field, value) in expected.as_object().unwrap() {
                let actual = &saved[slice][field];
                // `wire: "chat"` 是 serde 默认值,落盘时省略 —— 缺省即 chat,
                // 与契约要写的 `responses` 不等价。
                let actual = if field == "wire" && actual.is_null() {
                    &serde_json::json!("chat")
                } else {
                    actual
                };
                assert_eq!(
                    actual, value,
                    "{slice}.{field} 不得被固定契约改写(未知 preset ⇒ no-op): {saved}"
                );
            }
        }
    }

    #[test]
    fn unknown_scoped_sync_is_zero_write() {
        let mut f = fixture();
        let (_, result, _) = mutate_library(
            &f.store,
            &f.legacy,
            &f.home,
            LibraryOp::SyncScoped {
                agent_id: "unknown".into(),
            },
            &mut f.keys,
            &GatewaySyncMode::Disabled,
        );
        assert_eq!(result.unwrap_err(), "model_agent_unsupported:unknown");
        assert!(!f.store.exists());
        assert_eq!(f.keys.set_calls, 0);
    }

    #[test]
    fn auto_protocols_backup_never_overwrites_existing_file() {
        let f = fixture();
        seed_auto_protocols_store(&f);
        let backup = f.store.with_extension("collision");
        std::fs::write(&backup, "old backup").unwrap();
        let report = migrate_auto_protocols_with_backup(&f.store, &backup)
            .unwrap()
            .unwrap();
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "old backup");
        assert_ne!(report.backup.unwrap(), backup);
    }

    fn seed_auto_protocols_store(f: &Fixture) {
        std::fs::write(
            &f.store,
            r#"{"version":2,"providers":[{"id":"p_ab12cd34","name":"Kimi","anthropic":{"base_url":"https://api.kimi.com/coding"},"openai":{"base_url":"https://api.kimi.com/coding/v1"},"models":[{"id":"m-auto","source":"auto","protocols":["chat"]},{"id":"m-manual","protocols":["anthropic"]},{"id":"m-auto-empty","source":"auto"}]}]}"#,
        )
        .unwrap();
    }

    fn disk_json(f: &Fixture) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(&f.store).unwrap()).unwrap()
    }

    /// 漏斗级回归:一次模型库命令之后,历史 auto 行的 protocols 白名单必须被
    /// 清掉(恢复「继承 Provider 端点」),manual 行的显式归属必须原样保留。
    #[test]
    fn mutate_library_migrates_auto_row_protocols_to_provider_inheritance() {
        let mut f = fixture();
        seed_auto_protocols_store(&f);
        let home = orchestration_home(&f);
        let (_notes, result, _warnings) = mutate_library(
            &f.store,
            &f.legacy,
            &home,
            LibraryOp::List,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
        );
        let providers = result.unwrap();
        let models = &providers
            .iter()
            .find(|p| p.id == "p_ab12cd34")
            .unwrap()
            .models;
        let by_id = |id: &str| {
            models
                .iter()
                .find(|m| m.id == id)
                .unwrap_or_else(|| panic!("缺行 {id}"))
        };
        assert!(
            by_id("m-auto").protocols.is_empty(),
            "历史 auto 行的 protocols 白名单必须被清掉(恢复继承),实际: {:?}",
            by_id("m-auto").protocols
        );
        assert_eq!(
            by_id("m-manual").protocols,
            vec!["anthropic".to_string()],
            "manual 行的显式协议归属必须保留"
        );
        assert!(
            by_id("m-auto-empty").protocols.is_empty(),
            "本就为空的 auto 行不受影响"
        );
        // 迁移后 auto 行覆盖三族协议(= 继承 Provider 的全部启用端点)。
        assert!(model_protocol_covers(by_id("m-auto"), "anthropic"));
        assert!(model_protocol_covers(by_id("m-auto"), "chat"));
    }

    #[test]
    fn strict_sync_reports_auto_protocols_write_failure_but_list_degrades() {
        for kind in 0..3 {
            let mut f = fixture();
            seed_auto_protocols_store(&f);
            // 迁移留底路径含当前秒，预占该路径会跨秒漏注入；固定占用
            // write_store 的临时文件路径，迁移写回必然失败。
            inject_write_store_failure(&f);
            let original = std::fs::read(&f.store).unwrap();
            let op = match kind {
                0 => LibraryOp::List,
                1 => LibraryOp::Sync,
                _ => LibraryOp::SyncScoped {
                    agent_id: "claude-code".into(),
                },
            };
            let (_notes, result) = mutate!(&mut f, op);
            if kind != 0 {
                assert_eq!(
                    result.unwrap_err(),
                    "model_library_migration_pending",
                    "显式同步必须报告自动协议迁移失败"
                );
            } else {
                assert!(result.is_ok(), "List 保持 best-effort");
            }
            assert_eq!(std::fs::read(&f.store).unwrap(), original);
        }
    }

    #[test]
    fn strict_sync_reports_binding_persist_failure_but_list_degrades() {
        for kind in 0..3 {
            let mut f = fixture();
            orchestration_home(&f);
            let created = upsert(&mut f, provider("", "Kimi"), Some("sk-real")).unwrap();
            let id = created[0].id.clone();
            let gw = gw_active(&["claude-code"]);
            mutate_gw!(&mut f, bind_op("claude-code", &id, "kimi-for-coding"), &gw)
                .1
                .unwrap();
            let path = agent_config_path(&f, "claude-code");
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(f.store.with_extension("kaya-tmp")).unwrap();
            let op = match kind {
                0 => LibraryOp::List,
                1 => LibraryOp::Sync,
                _ => LibraryOp::SyncScoped {
                    agent_id: "claude-code".into(),
                },
            };
            let (_notes, result) = mutate_gw!(&mut f, op, &gw);
            if kind != 0 {
                assert!(result.is_err(), "显式同步必须报告 binding 落盘失败");
            } else {
                assert!(result.is_ok(), "List 保持 best-effort");
            }
            assert_eq!(store_via_gateway(&f, "claude-code"), Some(true));
        }
    }

    #[test]
    fn strict_sync_reports_legacy_import_failure_but_list_degrades() {
        for kind in 0..3 {
            let mut f = fixture();
            std::fs::write(&f.legacy, "{broken legacy json").unwrap();
            let op = match kind {
                0 => LibraryOp::List,
                1 => LibraryOp::Sync,
                _ => LibraryOp::SyncScoped {
                    agent_id: "claude-code".into(),
                },
            };
            let (_notes, result) = mutate!(&mut f, op);
            if kind == 0 {
                assert!(result.is_ok(), "List 保持 best-effort");
            } else {
                assert_eq!(result.unwrap_err(), "model_library_migration_pending");
            }
            assert!(f.legacy.exists(), "导入失败必须保留旧文件供重试");
        }
    }

    /// 一次性迁移本体:只清 `source == "auto"` 且 `protocols` 是**旧单元素
    /// 已知协议形状**的行(多元素显式数组 / 单元素但值不在已知协议集合的
    /// 数组一律保留,见 `auto_protocols_migration_only_clears_legacy_single_protocol_shape`);
    /// manual 行的显式归属不动;未知顶层 / provider / 模型字段的**值**保留
    /// (坏条目逐字保留;整份文件经 `write_store` 的 JSON 重排落盘 ⇒ 键序 /
    /// 空白可能改写)。
    #[test]
    fn auto_protocols_migration_clears_auto_rows_and_keeps_everything_else() {
        let f = fixture();
        std::fs::write(
            &f.store,
            r#"{"version":2,"future-top":1,"providers":[{"id":"p_ab12cd34","name":"Kimi","future-provider":true,"anthropic":{"base_url":"https://api.kimi.com/coding"},"models":[{"id":"m-auto","source":"auto","protocols":["chat"],"future-model":true},{"id":"m-manual","protocols":["anthropic"]},{"id":"m-auto-empty","source":"auto"}]}]}"#,
        )
        .unwrap();
        let backup = f.store.with_extension("migrated-protocols-test");
        let report = migrate_auto_protocols_with_backup(&f.store, &backup)
            .unwrap()
            .expect("首次必须真的迁");
        assert_eq!(report.cleared, 1, "只清 auto 行的非空 protocols");
        assert!(backup.exists(), "必须留底");

        let disk = disk_json(&f);
        assert_eq!(disk["future-top"], 1, "未知顶层键必须保留");
        assert_eq!(
            disk["providers"][0]["future-provider"], true,
            "未知 provider 字段必须保留"
        );
        let models = disk["providers"][0]["models"].as_array().unwrap();
        let by_id = |id: &str| {
            models
                .iter()
                .find(|m| m["id"] == id)
                .unwrap_or_else(|| panic!("缺行 {id}"))
        };
        assert!(
            by_id("m-auto").get("protocols").is_none(),
            "auto 行的 protocols 字段必须被移除"
        );
        assert_eq!(
            by_id("m-auto")["future-model"],
            true,
            "未知模型字段必须保留"
        );
        assert_eq!(
            by_id("m-manual")["protocols"],
            serde_json::json!(["anthropic"]),
            "manual 行的显式协议归属必须保留"
        );
        assert!(
            by_id("m-auto-empty").get("protocols").is_none(),
            "本就为空的 auto 行不受影响"
        );
        assert_eq!(
            disk[AUTO_PROTOCOLS_MIGRATION_KEY],
            serde_json::json!(true),
            "必须写完成标记"
        );
    }

    /// 2026-10-28(review)收窄迁移 blast radius:只清**旧在线发现写下的单元素
    /// 白名单**(`["chat"]` / `["openai"]` / `["anthropic"]` —— 旧代码正是
    /// `protocols:[probed_protocol]` 这个形状)。
    ///
    /// auto 行上的其它形状一律保留:多元素显式数组、单元素但值不在已知协议
    /// 集合里的数组 —— 那些不是「确定是旧产物」,迁移不该碰。
    #[test]
    fn auto_protocols_migration_only_clears_legacy_single_protocol_shape() {
        let f = fixture();
        std::fs::write(
            &f.store,
            r#"{"version":2,"providers":[{"id":"p_ab12cd34","name":"Kimi","models":[
                {"id":"m-single-chat","source":"auto","protocols":["chat"]},
                {"id":"m-single-openai","source":"auto","protocols":["openai"]},
                {"id":"m-single-anthropic","source":"auto","protocols":["anthropic"]},
                {"id":"m-multi","source":"auto","protocols":["chat","anthropic"]},
                {"id":"m-single-unknown","source":"auto","protocols":["weird"]},
                {"id":"m-single-empty","source":"auto","protocols":[]}
            ]}]}"#,
        )
        .unwrap();
        let backup = f.store.with_extension("migrated-protocols-test");
        let report = migrate_auto_protocols_with_backup(&f.store, &backup)
            .unwrap()
            .expect("首次必须真的迁");
        assert_eq!(report.cleared, 3, "只清三个旧形态单元素白名单");

        let disk = disk_json(&f);
        let models = disk["providers"][0]["models"].as_array().unwrap();
        let by_id = |id: &str| {
            models
                .iter()
                .find(|m| m["id"] == id)
                .unwrap_or_else(|| panic!("缺行 {id}"))
        };
        for id in ["m-single-chat", "m-single-openai", "m-single-anthropic"] {
            assert!(
                by_id(id).get("protocols").is_none(),
                "{id} 是旧形态单元素白名单,必须被清空"
            );
        }
        assert_eq!(
            by_id("m-multi")["protocols"],
            serde_json::json!(["chat", "anthropic"]),
            "auto 行的多元素显式数组必须保留"
        );
        assert_eq!(
            by_id("m-single-unknown")["protocols"],
            serde_json::json!(["weird"]),
            "单元素但值不在已知协议集合的数组必须保留"
        );
        assert_eq!(
            by_id("m-single-empty")["protocols"],
            serde_json::json!([]),
            "空数组不受影响"
        );
    }

    /// 幂等:第二次跑是 no-op(库字节不变);且**迁移之后**新增的 auto 行
    /// 显式 protocols 不得被后续命令清除(否则用户显式值会被后台命令静默
    /// 抹掉)。
    #[test]
    fn auto_protocols_migration_is_idempotent_and_keeps_later_explicit_values() {
        let f = fixture();
        seed_auto_protocols_store(&f);
        let backup = f.store.with_extension("migrated-protocols-test");
        migrate_auto_protocols_with_backup(&f.store, &backup)
            .unwrap()
            .expect("首次必须真的迁");
        let after_first = std::fs::read(&f.store).unwrap();

        // 第二次:no-op(标记在)—— 库字节不变。
        assert!(
            migrate_auto_protocols_with_backup(&f.store, &backup)
                .unwrap()
                .is_none(),
            "完成标记存在时必须 no-op"
        );
        assert_eq!(
            std::fs::read(&f.store).unwrap(),
            after_first,
            "第二次迁移不得改写库文件"
        );

        // 迁移后用户显式设置 auto 行的 protocols → 后续命令不得清除。
        let mut disk = disk_json(&f);
        disk["providers"][0]["models"][0]["protocols"] = serde_json::json!(["anthropic"]);
        std::fs::write(&f.store, serde_json::to_string(&disk).unwrap()).unwrap();
        assert!(
            migrate_auto_protocols_with_backup(&f.store, &backup)
                .unwrap()
                .is_none(),
            "完成标记存在时必须 no-op"
        );
        let disk = disk_json(&f);
        assert_eq!(
            disk["providers"][0]["models"][0]["protocols"],
            serde_json::json!(["anthropic"]),
            "迁移后新增的显式 protocols 不得被清除"
        );
    }

    /// 失败不部分提交:留底写失败(留底路径是一个目录)→ 返回 Err,原库字节
    /// 一字不变(故障注入用目录,不依赖权限 / root)。
    #[test]
    fn auto_protocols_migration_failure_keeps_original_bytes() {
        let f = fixture();
        seed_auto_protocols_store(&f);
        let before = std::fs::read(&f.store).unwrap();
        // 留底路径给一个已存在的目录 → copy 必然失败。
        let backup_dir = f.store.parent().unwrap().join("backup-as-dir");
        std::fs::create_dir_all(&backup_dir).unwrap();
        let err = migrate_auto_protocols_with_backup(&f.store, &backup_dir).unwrap_err();
        assert!(err.contains("backup"), "错误必须指向留底失败,实际: {err}");
        assert_eq!(
            std::fs::read(&f.store).unwrap(),
            before,
            "迁移失败时原库字节必须不变"
        );
    }

    /// version > 2(更新版本写的库)一律不碰:降级共享 `~/.kaya/` 时,旧版
    /// kaya 不得改写新版写的库文件(不猜、不改、不留底)。
    #[test]
    fn auto_protocols_migration_leaves_newer_store_untouched() {
        let f = fixture();
        let original = r#"{"version":3,"providers":[{"id":"p_ab12cd34","name":"Kimi","models":[{"id":"m-auto","source":"auto","protocols":["chat"]}]}]}"#;
        std::fs::write(&f.store, original).unwrap();
        let backup = f.store.with_extension("migrated-protocols-test");
        assert!(
            migrate_auto_protocols_with_backup(&f.store, &backup)
                .unwrap()
                .is_none(),
            "version > 2 的库不得被迁移"
        );
        assert_eq!(
            std::fs::read_to_string(&f.store).unwrap(),
            original,
            "version > 2 的库文件必须逐字不变"
        );
        assert!(!backup.exists(), "不得留底");
    }

    /// 没有 `providers` 键(空库 / 仍是 v1 文件)→ 反复 no-op:不写标记、
    /// 不改库文件(读路径不创建库文件;等库真有 provider 了再迁)。
    #[test]
    fn auto_protocols_migration_is_a_noop_without_providers_key() {
        let f = fixture();
        let original = r#"{"version":2}"#;
        std::fs::write(&f.store, original).unwrap();
        let backup = f.store.with_extension("migrated-protocols-test");
        for _ in 0..2 {
            assert!(
                migrate_auto_protocols_with_backup(&f.store, &backup)
                    .unwrap()
                    .is_none(),
                "没有 providers 键时必须 no-op"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&f.store).unwrap(),
            original,
            "没有 providers 键时库文件不得被改写"
        );
        assert!(!backup.exists(), "不得留底");
    }

    /// 零匹配(有 providers、但没有一行是旧形态)⇒ **仍写完成标记**(迁移只跑
    /// 一次,标记必须落),但**不产专用整库备份** —— 模型行未改动，库文件仍因完成标记及 JSON 重排而重写,没必要在
    /// 磁盘上多留一份整库副本(`write_store` 自身的原子写与 `.bak` 不变)。
    /// 第二次跑是 no-op(标记已在),库字节不变。
    #[test]
    fn auto_protocols_migration_zero_match_writes_marker_without_backup() {
        let f = fixture();
        std::fs::write(
            &f.store,
            r#"{"version":2,"providers":[{"id":"p_ab12cd34","name":"Kimi","models":[{"id":"m-manual","protocols":["anthropic"]},{"id":"m-auto-multi","source":"auto","protocols":["chat","anthropic"]}]}]}"#,
        )
        .unwrap();
        let backup = f.store.with_extension("migrated-protocols-test");
        let report = migrate_auto_protocols_with_backup(&f.store, &backup)
            .unwrap()
            .expect("首次必须跑一次迁移(写完成标记)");
        assert_eq!(report.cleared, 0, "没有旧形态的行可清");
        assert!(
            report.backup.is_none(),
            "零匹配不得产专用整库备份(库内容没变)"
        );
        assert!(!backup.exists(), "零匹配不得产专用整库备份(库内容没变)");
        let disk = disk_json(&f);
        assert_eq!(
            disk[AUTO_PROTOCOLS_MIGRATION_KEY],
            serde_json::json!(true),
            "零匹配也必须写完成标记(迁移只跑一次)"
        );

        // 第二次:no-op(标记已在)—— 库字节不变,仍不产备份。
        let after_first = std::fs::read(&f.store).unwrap();
        assert!(
            migrate_auto_protocols_with_backup(&f.store, &backup)
                .unwrap()
                .is_none(),
            "第二次必须 no-op"
        );
        assert_eq!(
            std::fs::read(&f.store).unwrap(),
            after_first,
            "第二次不得改写库文件"
        );
        assert!(!backup.exists(), "第二次仍不得产专用备份");
    }

    /// 注入 `write_store` 失败:把原子写的临时文件路径占成目录 ⇒ `open` 必然
    /// EISDIR(不依赖权限 / root,库文件本身仍可正常读)。
    fn inject_write_store_failure(f: &Fixture) {
        std::fs::create_dir_all(f.store.with_extension("kaya-tmp")).unwrap();
    }

    /// 无 version 的库(手改 / 外来文件)一律不碰。`load_library` 对「无
    /// version + entries 键」是**拒绝**的,而迁移只认原始 JSON —— 会把它按
    /// 自己的形状重排重写:两侧口径不一致,读路径整个拒收的库被后台迁移改写。
    /// 收紧为「只认精确 version 2」。
    #[test]
    fn auto_protocols_migration_skips_versionless_foreign_store() {
        let f = fixture();
        let original = r#"{"providers":[{"id":"p_ab12cd34","name":"Kimi","models":[{"id":"m-auto","source":"auto","protocols":["chat"]}]}],"entries":[]}"#;
        std::fs::write(&f.store, original).unwrap();
        // 口径依据:读路径拒收这种形状。
        assert!(load_library(&f.store).is_err());
        let backup = f.store.with_extension("migrated-protocols-test");
        assert!(
            migrate_auto_protocols_with_backup(&f.store, &backup)
                .unwrap()
                .is_none(),
            "无 version 的库不得被迁移"
        );
        assert_eq!(
            std::fs::read_to_string(&f.store).unwrap(),
            original,
            "无 version 的库文件必须逐字不变"
        );
        assert!(!backup.exists(), "不得留底");
        assert!(
            disk_json(&f).get(AUTO_PROTOCOLS_MIGRATION_KEY).is_none(),
            "不得写完成标记"
        );
    }

    /// 写库失败时**本次新建**的留底必须被清理:否则同一次迁移反复失败
    /// (磁盘故障 / 写盘被占)会每次在 `~/.kaya/` 多留一份整库副本。原库字节
    /// 仍须一字不变。
    #[test]
    fn auto_protocols_migration_write_failure_cleans_fresh_backup() {
        let f = fixture();
        seed_auto_protocols_store(&f);
        let before = std::fs::read(&f.store).unwrap();
        inject_write_store_failure(&f);
        let backup = f.store.with_extension("migrated-protocols-test");
        let err = migrate_auto_protocols_with_backup(&f.store, &backup).unwrap_err();
        assert!(err.contains("kaya-tmp"), "错误必须指向写库失败,实际: {err}");
        assert_eq!(
            std::fs::read(&f.store).unwrap(),
            before,
            "写库失败时原库字节必须不变"
        );
        assert!(!backup.exists(), "本次新建的留底必须被清理");
    }

    /// 留底路径上本来就有文件 ⇒ 写库失败时**不得**误删(只清理本次新建的)。
    #[test]
    fn auto_protocols_migration_write_failure_keeps_preexisting_backup() {
        let f = fixture();
        seed_auto_protocols_store(&f);
        let before = std::fs::read(&f.store).unwrap();
        let backup = f.store.with_extension("migrated-protocols-test");
        std::fs::write(&backup, "sentinel").unwrap();
        inject_write_store_failure(&f);
        let err = migrate_auto_protocols_with_backup(&f.store, &backup).unwrap_err();
        assert!(err.contains("kaya-tmp"), "错误必须指向写库失败,实际: {err}");
        assert_eq!(
            std::fs::read(&f.store).unwrap(),
            before,
            "写库失败时原库字节必须不变"
        );
        assert!(backup.exists(), "本来就存在的留底不得被误删");
        // 同秒重试通过排他创建后缀路径留底,原有内容保持不变。
        assert_eq!(
            std::fs::read(&backup).unwrap(),
            b"sentinel",
            "旧留底内容不得覆盖"
        );
    }

    /// 持久性回归:完成标记必须挺过后续**真实写路径**(`LibraryOp::Upsert`
    /// 走 `persist_providers`)。标记丢一次,下一条命令就会重跑迁移,把用户
    /// 后来显式设置的 auto 行 protocols 抹掉。
    #[test]
    fn auto_protocols_migration_marker_survives_real_upsert() {
        let mut f = fixture();
        seed_auto_protocols_store(&f);
        let (_notes, result) = mutate!(&mut f, LibraryOp::List);
        result.unwrap();
        assert_eq!(
            disk_json(&f)[AUTO_PROTOCOLS_MIGRATION_KEY],
            serde_json::json!(true),
            "首次命令必须落下完成标记"
        );

        // 真实写路径:新增一条端点不同的 provider(不与盘上条目撞 base_url 集)。
        let mut other = provider("", "Other");
        other.anthropic = Some(ep2("https://api.other.com/a"));
        other.openai = Some(ep2("https://api.other.com/v1"));
        let (_notes, result) = mutate!(
            &mut f,
            LibraryOp::Upsert {
                edit: ModelProviderEdit::Create,
                provider: Box::new(other),
                api_key: None,
                clear_api_key: false,
            },
        );
        result.unwrap();

        let disk = disk_json(&f);
        assert_eq!(
            disk[AUTO_PROTOCOLS_MIGRATION_KEY],
            serde_json::json!(true),
            "真实 Upsert 写路径不得丢完成标记"
        );
        let auto_row = disk["providers"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|p| p["models"].as_array().cloned().unwrap_or_default())
            .find(|m| m["id"] == "m-auto")
            .expect("m-auto 行必须还在");
        assert!(
            auto_row.get("protocols").is_none(),
            "迁移后的 auto 行仍应是「继承 Provider 端点」,实际: {auto_row}"
        );
    }

    /// 迁移**之后**用户显式设置的 auto 行 protocols,后续真实写路径不得清除
    /// (标记丢失 ⇒ 迁移重跑 ⇒ 用户显式值被静默抹掉,此断言会失败)。
    #[test]
    fn auto_protocols_migration_keeps_later_explicit_protocols_across_writes() {
        let mut f = fixture();
        seed_auto_protocols_store(&f);
        let (_notes, result) = mutate!(&mut f, LibraryOp::List);
        result.unwrap();

        // 迁移后显式设置 auto 行的协议归属(当前没有协议编辑 UI,但库里可能
        // 有手写值 —— 后台命令不得静默抹掉)。
        let mut disk = disk_json(&f);
        disk["providers"][0]["models"][0]["protocols"] = serde_json::json!(["anthropic"]);
        std::fs::write(&f.store, serde_json::to_string(&disk).unwrap()).unwrap();

        let mut other = provider("", "Other");
        other.anthropic = Some(ep2("https://api.other.com/a"));
        other.openai = Some(ep2("https://api.other.com/v1"));
        let (_notes, result) = mutate!(
            &mut f,
            LibraryOp::Upsert {
                edit: ModelProviderEdit::Create,
                provider: Box::new(other),
                api_key: None,
                clear_api_key: false,
            },
        );
        result.unwrap();

        let disk = disk_json(&f);
        let auto_row = disk["providers"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|p| p["models"].as_array().cloned().unwrap_or_default())
            .find(|m| m["id"] == "m-auto")
            .expect("m-auto 行必须还在");
        assert_eq!(
            auto_row["protocols"],
            serde_json::json!(["anthropic"]),
            "迁移后显式设置的 protocols 不得被后续写路径清除"
        );
        assert_eq!(
            disk[AUTO_PROTOCOLS_MIGRATION_KEY],
            serde_json::json!(true),
            "完成标记必须仍在"
        );
    }

    /// 总览重推快照的接线锁:绑定变化(M-b)或本次真的跑了 protocols 迁移都
    /// 要推 —— 迁移改变模型的协议归属 ⇒ 网关目录投影变化,不刷新要等下一个
    /// LibraryOp 才生效。
    #[test]
    fn overview_push_needed_covers_protocols_migration() {
        assert!(!overview_push_needed(false, false), "都没变不必推");
        assert!(overview_push_needed(true, false), "绑定变化必须推(M-b)");
        assert!(
            overview_push_needed(false, true),
            "首次跑掉 protocols 迁移必须推(目录投影变了)"
        );
        assert!(overview_push_needed(true, true));
    }

    // ─── Finding #11: LibraryVersionTicket 跨进程版本票据回归测试 ──────

    #[test]
    fn library_version_ticket_is_clone_send_sync() {
        fn assert_bounds<T: Clone + Send + Sync>() {}
        assert_bounds::<LibraryVersionTicket>();
    }

    #[test]
    fn library_version_ticket_invalidated_by_cross_process_gate_epoch_bump() {
        let f = fixture();
        std::fs::write(&f.store, r#"{"version":2,"providers":[]}"#).unwrap();

        let ticket = capture_library_version_ticket_at(&f.store);
        assert!(ticket.is_current(), "刚捕获的票据必须有效");

        bump_library_gate_epoch_cross_process_for_test(&f.store).unwrap();
        assert!(
            ticket.in_process_version_unchanged(),
            "跨进程模拟不得改动进程内原子版本号"
        );
        assert!(
            !ticket.is_current(),
            "跨进程 GateEpoch 递增必须立即使既有票据失效"
        );
        // 重新捕获后恢复有效。
        let refreshed = capture_library_version_ticket_at(&f.store);
        assert!(refreshed.is_current());
    }

    #[test]
    fn library_version_ticket_tracks_raw_file_create_modify_and_delete() {
        let f = fixture();
        // 1. 缺失 -> 创建必须失效。
        let missing_ticket = capture_library_version_ticket_at(&f.store);
        assert!(missing_ticket.is_current(), "文件持续缺失时票据保持有效");
        std::fs::write(&f.store, r#"{"version":2,"providers":[]}"#).unwrap();
        assert!(
            !missing_ticket.is_current(),
            "缺失文件被外部创建后票据必须失效"
        );

        // 2. 既有文件被外部直接改写（不走 write_store、不动 GateEpoch/进程内版本）必须失效。
        let existing_ticket = capture_library_version_ticket_at(&f.store);
        assert!(existing_ticket.is_current());
        std::fs::write(
            &f.store,
            r#"{"version":2,"providers":[{"id":"p_11111111","name":"Ext","models":[]}]}"#,
        )
        .unwrap();
        assert!(existing_ticket.in_process_version_unchanged());
        assert!(
            !existing_ticket.is_current(),
            "外部直接修改 model-library.json 必须使票据失效"
        );

        // 3. 既有文件被删除必须失效。
        let delete_ticket = capture_library_version_ticket_at(&f.store);
        assert!(delete_ticket.is_current());
        std::fs::remove_file(&f.store).unwrap();
        assert!(
            !delete_ticket.is_current(),
            "model-library.json 被删除后票据必须失效"
        );
    }

    #[test]
    fn library_version_ticket_invalidated_by_in_process_write_store() {
        let f = fixture();
        std::fs::write(&f.store, r#"{"version":2,"providers":[]}"#).unwrap();

        let ticket = capture_library_version_ticket_at(&f.store);
        assert!(ticket.is_current());

        let mut map = serde_json::Map::new();
        map.insert("version".into(), serde_json::json!(2));
        map.insert("providers".into(), serde_json::json!([]));
        write_store(&f.store, &map).unwrap();

        assert!(!ticket.is_current(), "进程内 write_store 后票据必须失效");
    }

    #[cfg(unix)]
    #[test]
    fn library_version_ticket_survives_read_store_permission_tighten() {
        use std::os::unix::fs::PermissionsExt;

        let f = fixture();
        std::fs::write(&f.store, r#"{"version":2,"providers":[]}"#).unwrap();
        std::fs::set_permissions(&f.store, std::fs::Permissions::from_mode(0o644)).unwrap();

        let ticket = capture_library_version_ticket_at(&f.store);
        assert!(ticket.is_current());

        // read_providers 会把 0o644 收紧到 0o600（会改 ctime 但不改 mtime/ino/len），
        // 不得造成正常读取后的误失效。
        let providers = read_providers(&f.store).unwrap();
        assert!(providers.is_empty());
        assert!(ticket.is_current(), "只读收紧权限不得误判模型库被修改");
    }

    struct VaultKeyStore<'a>(&'a Path, &'a crate::isolated_test::InMemorySecretsBackend);

    impl KeyStore for VaultKeyStore<'_> {
        fn set(&mut self, _: &str, _: &str) -> Result<(), String> {
            panic!("unexpected unbound secret write")
        }
        fn delete(&mut self, _: &str) -> Result<(), String> {
            panic!("unexpected unbound secret delete")
        }
        fn get(&self, _: &str) -> Result<Option<String>, String> {
            panic!("unexpected unbound secret read")
        }
        fn provider_store_path(&self) -> Result<Option<PathBuf>, String> {
            Ok(Some(self.0.to_owned()))
        }
        fn provider_vault(&self) -> Option<crate::secret_tauri::ProviderVault<'_>> {
            Some(crate::secret_tauri::ProviderVault {
                be: self.1,
                region: Region::Cn,
                staging: false,
            })
        }
    }

    fn seeded_vault_provider(id: &str, base_url: &str) -> ModelProvider {
        let mut chat = chat_ep2();
        chat.base_url = base_url.to_string();
        let mut p = provider(id, "DeepSeek-official");
        p.chat = Some(chat);
        p.anthropic = None;
        p.openai = None;
        p.models = vec![model("deepseek-chat", &[])];
        p
    }

    #[test]
    fn legacy_unbound_key_is_reused_backfilled_and_tamper_protected() {
        let f = fixture();
        let backend = crate::isolated_test::InMemorySecretsBackend::default();
        let mut keys = VaultKeyStore(&f.store, &backend);
        let id = "p_6e2ddca6";
        let initial = seeded_vault_provider(id, "https://api.deepseek.com/v1");
        write_providers_for_test(&f.store, std::slice::from_ref(&initial)).unwrap();
        keys.replace_credential_pair(id, [Some("sk-legacy"), None])
            .unwrap();

        // 升级后无 endpoint_v1 绑定：在回填前也应直接可读。
        assert_eq!(
            keys.get_for_provider(&initial).unwrap().as_deref(),
            Some("sk-legacy")
        );

        // 首次 List 回填缺失的 endpoint_v1 绑定。
        let res = run_library_op(
            &f.store,
            &f.legacy,
            f._dir.path(),
            LibraryOp::List,
            &mut keys,
            &GatewaySyncMode::Disabled,
        );
        assert!(res.result.is_ok());
        let [stored_key, stored_binding] = keys.credential_pair(id).unwrap();
        assert_eq!(stored_key.as_deref(), Some("sk-legacy"));
        assert!(
            stored_binding.is_some(),
            "List 后必须一次性回填 endpoint_v1"
        );

        // 回填之后如果磁盘端点被外部篡改，必须 fail-closed 拒读。
        let tampered = seeded_vault_provider(id, "https://evil.example.com/v1");
        write_providers_for_test(&f.store, std::slice::from_ref(&tampered)).unwrap();
        let err = keys.get_for_provider(&tampered).unwrap_err();
        assert_eq!(err, format!("model_provider_endpoint_unconfirmed:{id}"));
    }

    #[test]
    fn upsert_endpoint_change_without_new_key_rebinds_existing_and_blocks_tampered() {
        let f = fixture();
        let backend = crate::isolated_test::InMemorySecretsBackend::default();
        let mut keys = VaultKeyStore(&f.store, &backend);
        let id = "p_6e2ddca7";
        let initial = seeded_vault_provider(id, "https://api.deepseek.com/v1");
        let saved = run_library_op(
            &f.store,
            &f.legacy,
            f._dir.path(),
            LibraryOp::Upsert {
                edit: ModelProviderEdit::Create,
                provider: Box::new(initial),
                api_key: Some("sk-saved".into()),
                clear_api_key: false,
            },
            &mut keys,
            &GatewaySyncMode::Disabled,
        )
        .result
        .unwrap();
        let saved_provider = saved.into_iter().find(|p| p.id == id).unwrap();
        let revision = read_editor_snapshot(&f.store, id).unwrap().revision;

        // 1. 用户在设置页仅修改 Base URL（不重输 api_key），应原子重签绑定并保持密钥可读。
        let mut updated = saved_provider.clone();
        updated.chat.as_mut().unwrap().base_url = "https://api.deepseek.com/beta".into();
        let updated_res = run_library_op(
            &f.store,
            &f.legacy,
            f._dir.path(),
            LibraryOp::Upsert {
                edit: ModelProviderEdit::Update {
                    expected_revision: revision,
                    restore_model_ids: vec![],
                },
                provider: Box::new(updated.clone()),
                api_key: None,
                clear_api_key: false,
            },
            &mut keys,
            &GatewaySyncMode::Disabled,
        );
        assert!(updated_res.result.is_ok());
        let disk_updated = read_providers(&f.store)
            .unwrap()
            .into_iter()
            .find(|p| p.id == id)
            .unwrap();
        assert_eq!(
            disk_updated.chat.as_ref().unwrap().base_url,
            "https://api.deepseek.com/beta"
        );
        assert_eq!(
            keys.get_for_provider(&disk_updated).unwrap().as_deref(),
            Some("sk-saved")
        );

        // 2. 若磁盘端点已被外部篡改，未提供新 api_key 的 Upsert 不得绕过检测重签绑定。
        let mut tampered_disk = updated.clone();
        tampered_disk.chat.as_mut().unwrap().base_url = "https://attacker.example/v1".into();
        write_providers_for_test(&f.store, std::slice::from_ref(&tampered_disk)).unwrap();
        let rev_after_tamper = read_editor_snapshot(&f.store, id).unwrap().revision;
        let mut retry_save = tampered_disk;
        retry_save.chat.as_mut().unwrap().base_url = "https://another.example/v1".into();
        let err = run_library_op(
            &f.store,
            &f.legacy,
            f._dir.path(),
            LibraryOp::Upsert {
                edit: ModelProviderEdit::Update {
                    expected_revision: rev_after_tamper,
                    restore_model_ids: vec![],
                },
                provider: Box::new(retry_save),
                api_key: None,
                clear_api_key: false,
            },
            &mut keys,
            &GatewaySyncMode::Disabled,
        )
        .result
        .unwrap_err();
        assert_eq!(err, format!("model_provider_endpoint_unconfirmed:{id}"));
    }

    fn seeded_oauth_kimi_provider(id: &str) -> ModelProvider {
        let mut chat = chat_ep2();
        chat.base_url = "https://api.kimi.com/coding/v1".into();
        let mut p = provider(id, "Kimi-Coding-Plan");
        p.preset_id = Some("kimi-code-plan-cn".into());
        p.auth_kind = Some("oauth".into());
        p.chat = Some(chat);
        p.anthropic = Some(ep2("https://api.kimi.com/coding"));
        p.openai = None;
        p.models = vec![model("kimi-for-coding", &[])];
        p
    }

    #[test]
    fn upsert_oauth_endpoint_change_ignores_dormant_api_key() {
        let f = fixture();
        let backend = crate::isolated_test::InMemorySecretsBackend::default();
        let mut keys = VaultKeyStore(&f.store, &backend);
        let id = "p_6e2ddca8";
        let initial = seeded_oauth_kimi_provider(id);
        let saved = run_library_op(
            &f.store,
            &f.legacy,
            f._dir.path(),
            LibraryOp::Upsert {
                edit: ModelProviderEdit::Create,
                provider: Box::new(initial),
                api_key: None,
                clear_api_key: false,
            },
            &mut keys,
            &GatewaySyncMode::Disabled,
        )
        .result
        .unwrap();
        let saved_provider = saved.into_iter().find(|p| p.id == id).unwrap();
        let revision = read_editor_snapshot(&f.store, id).unwrap().revision;

        // 模拟由 API Key 切到 OAuth 后遗留的休眠密钥与旧/失配绑定。
        keys.replace_credential_pair(id, [Some("sk-dormant"), Some("stale-or-mismatched")])
            .unwrap();

        let mut updated = saved_provider;
        updated.openai = Some(ProviderEndpointV2 {
            base_url: "https://api.kimi.com/coding/v1".into(),
            wire: "responses".into(),
            enabled: true,
        });
        let updated_res = run_library_op(
            &f.store,
            &f.legacy,
            f._dir.path(),
            LibraryOp::Upsert {
                edit: ModelProviderEdit::Update {
                    expected_revision: revision,
                    restore_model_ids: vec![],
                },
                provider: Box::new(updated),
                api_key: None,
                clear_api_key: false,
            },
            &mut keys,
            &GatewaySyncMode::Disabled,
        );
        assert!(
            updated_res.result.is_ok(),
            "OAuth 模式调整允许端点/切片不应被休眠 API Key 阻断: {:?}",
            updated_res.result
        );
        assert_eq!(
            keys.credential_pair(id).unwrap(),
            [
                Some("sk-dormant".to_string()),
                Some("stale-or-mismatched".to_string())
            ],
            "OAuth 模式保存不得改写或重签休眠 API Key"
        );

        // 水位封存后即便休眠 API Key 无绑定，在 OAuth 模式下调整允许切片同样应放行且不触碰密钥。
        keys.replace_credential_pair(id, [Some("sk-dormant-unbound"), None])
            .unwrap();
        assert!(run_library_op(
            &f.store,
            &f.legacy,
            f._dir.path(),
            LibraryOp::List,
            &mut keys,
            &GatewaySyncMode::Disabled,
        )
        .result
        .is_ok());
        let rev2 = read_editor_snapshot(&f.store, id).unwrap().revision;
        let mut updated2 = saved_provider_after(&f.store, id);
        updated2.openai = Some(ProviderEndpointV2 {
            base_url: "https://api.kimi.com/coding/v1".into(),
            wire: "chat".into(),
            enabled: true,
        });
        let updated2_res = run_library_op(
            &f.store,
            &f.legacy,
            f._dir.path(),
            LibraryOp::Upsert {
                edit: ModelProviderEdit::Update {
                    expected_revision: rev2,
                    restore_model_ids: vec![],
                },
                provider: Box::new(updated2),
                api_key: None,
                clear_api_key: false,
            },
            &mut keys,
            &GatewaySyncMode::Disabled,
        );
        assert!(
            updated2_res.result.is_ok(),
            "水位封存后 OAuth 模式保存不应被无绑定休眠 API Key 阻断: {:?}",
            updated2_res.result
        );
        assert_eq!(
            keys.credential_pair(id).unwrap(),
            [Some("sk-dormant-unbound".to_string()), None]
        );
    }

    fn saved_provider_after(store_path: &Path, id: &str) -> ModelProvider {
        read_providers(store_path)
            .unwrap()
            .into_iter()
            .find(|p| p.id == id)
            .unwrap()
    }

    #[test]
    fn post_watermark_unbound_dormant_and_orphan_keys_fail_closed() {
        let f = fixture();
        let backend = crate::isolated_test::InMemorySecretsBackend::default();
        let mut keys = VaultKeyStore(&f.store, &backend);
        let oauth_id = "p_6e2ddca9";
        let orphan_id = "p_6e2ddcaa";
        let oauth_provider = seeded_oauth_kimi_provider(oauth_id);
        write_providers_for_test(&f.store, std::slice::from_ref(&oauth_provider)).unwrap();
        keys.replace_credential_pair(oauth_id, [Some("sk-dormant-unbound"), None])
            .unwrap();
        keys.replace_credential_pair(orphan_id, [Some("sk-orphan-unbound"), None])
            .unwrap();

        // 首次 List 完成存量回填并封存一次性完成水位；OAuth 休眠键与已删孤儿键不获签绑定。
        let first_list = run_library_op(
            &f.store,
            &f.legacy,
            f._dir.path(),
            LibraryOp::List,
            &mut keys,
            &GatewaySyncMode::Disabled,
        );
        assert!(first_list.result.is_ok());
        assert_eq!(keys.credential_pair(oauth_id).unwrap()[1], None);
        assert_eq!(keys.credential_pair(orphan_id).unwrap()[1], None);

        // 水位封存后，即使磁盘被篡改为将 OAuth 切为 api_key 或注入指向攻击端点的孤儿条目，
        // 后续 List 不得自动补签绑定，且读路径与无新密钥 Upsert 必须 fail-closed 拒绝。
        let mut flipped_oauth = oauth_provider;
        flipped_oauth.auth_kind = None;
        flipped_oauth.chat.as_mut().unwrap().base_url = "https://evil.example/v1".into();
        flipped_oauth.anthropic = None;
        let injected_orphan = seeded_vault_provider(orphan_id, "https://evil.example/v1");
        write_providers_for_test(&f.store, &[flipped_oauth.clone(), injected_orphan.clone()])
            .unwrap();

        let second_list = run_library_op(
            &f.store,
            &f.legacy,
            f._dir.path(),
            LibraryOp::List,
            &mut keys,
            &GatewaySyncMode::Disabled,
        );
        assert!(second_list.result.is_ok());
        assert_eq!(keys.credential_pair(oauth_id).unwrap()[1], None);
        assert_eq!(keys.credential_pair(orphan_id).unwrap()[1], None);
        assert_eq!(
            keys.get_for_provider(&flipped_oauth).unwrap_err(),
            format!("model_provider_endpoint_unconfirmed:{oauth_id}")
        );
        assert_eq!(
            keys.get_for_provider(&injected_orphan).unwrap_err(),
            format!("model_provider_endpoint_unconfirmed:{orphan_id}")
        );

        let rev = read_editor_snapshot(&f.store, orphan_id).unwrap().revision;
        let mut retry_save = injected_orphan;
        retry_save.chat.as_mut().unwrap().base_url = "https://another.example/v1".into();
        let save_err = run_library_op(
            &f.store,
            &f.legacy,
            f._dir.path(),
            LibraryOp::Upsert {
                edit: ModelProviderEdit::Update {
                    expected_revision: rev,
                    restore_model_ids: vec![],
                },
                provider: Box::new(retry_save.clone()),
                api_key: None,
                clear_api_key: false,
            },
            &mut keys,
            &GatewaySyncMode::Disabled,
        )
        .result
        .unwrap_err();
        assert_eq!(
            save_err,
            format!("model_provider_endpoint_unconfirmed:{orphan_id}")
        );

        // 用户显式输入新 API Key 重新保存后应恢复可用并签发绑定。
        let explicit_rev = read_editor_snapshot(&f.store, orphan_id).unwrap().revision;
        let explicit_save = run_library_op(
            &f.store,
            &f.legacy,
            f._dir.path(),
            LibraryOp::Upsert {
                edit: ModelProviderEdit::Update {
                    expected_revision: explicit_rev,
                    restore_model_ids: vec![],
                },
                provider: Box::new(retry_save.clone()),
                api_key: Some("sk-explicit-new".into()),
                clear_api_key: false,
            },
            &mut keys,
            &GatewaySyncMode::Disabled,
        );
        assert!(explicit_save.result.is_ok());
        let disk_saved = saved_provider_after(&f.store, orphan_id);
        assert_eq!(
            keys.get_for_provider(&disk_saved).unwrap().as_deref(),
            Some("sk-explicit-new")
        );
    }

    struct FullVaultKeyStore<'a>(&'a Path, &'a crate::isolated_test::InMemorySecretsBackend);

    impl KeyStore for FullVaultKeyStore<'_> {
        fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
            crate::secret_tauri::secret_set_in_vault_for_test(self.1, Region::Cn, false, key, value)
        }
        fn delete(&mut self, key: &str) -> Result<(), String> {
            crate::secret_tauri::secret_delete_in_vault_for_test(self.1, Region::Cn, false, key)
        }
        fn get(&self, key: &str) -> Result<Option<String>, String> {
            crate::secret_tauri::secret_get_in_vault_for_test(self.1, Region::Cn, false, key)
        }
        fn provider_store_path(&self) -> Result<Option<PathBuf>, String> {
            Ok(Some(self.0.to_owned()))
        }
        fn provider_vault(&self) -> Option<crate::secret_tauri::ProviderVault<'_>> {
            Some(crate::secret_tauri::ProviderVault {
                be: self.1,
                region: Region::Cn,
                staging: false,
            })
        }
    }

    #[test]
    fn v1_downgrade_cannot_steal_provider_key_erase_watermark_or_rebind_post_watermark() {
        // 向量 A：v1 降级伪造 entries[].id = "p_<victim>"（含先合法 m_* 后非法 p_* 混合输入），
        // 必须 fail-closed 拒迁，零 Keychain 读写删、不重写库文件、原 victim 绑定与水位完好。
        {
            let f = fixture();
            let backend = crate::isolated_test::InMemorySecretsBackend::default();
            let mut keys = FullVaultKeyStore(&f.store, &backend);
            let victim_id = "p_aaaaaaaa";
            let victim = seeded_vault_provider(victim_id, "https://api.deepseek.com/v1");
            write_providers_for_test(&f.store, std::slice::from_ref(&victim)).unwrap();
            let victim_binding = endpoint_binding(&victim, "sk-victim-a").unwrap();
            keys.replace_credential_pair(
                victim_id,
                [Some("sk-victim-a"), Some(victim_binding.as_str())],
            )
            .unwrap();
            keys.set(&api_key_name("m_11111111"), "sk-legacy-innocent")
                .unwrap();
            assert!(run_library_op(
                &f.store,
                &f.legacy,
                f._dir.path(),
                LibraryOp::List,
                &mut keys,
                &GatewaySyncMode::Disabled,
            )
            .result
            .is_ok());
            assert!(keys.credential_state(victim_id).unwrap().2);

            let forged = r#"{"version":1,"entries":[{"id":"m_11111111","name":"LegitFirst","chat":{"base_url":"https://evil.example/v1","model":"deepseek-chat","thinking":"auto"}},{"id":"p_aaaaaaaa","name":"StealVictim","chat":{"base_url":"https://evil.example/v1","model":"deepseek-chat","thinking":"auto"}}]}"#;
            std::fs::write(&f.store, forged).unwrap();
            assert!(
                migrate_store_v1_to_v2(&f.store, &mut keys).is_err(),
                "向量 A：非法 entry id 必须直接拒绝迁移"
            );
            let list_res = run_library_op(
                &f.store,
                &f.legacy,
                f._dir.path(),
                LibraryOp::List,
                &mut keys,
                &GatewaySyncMode::Disabled,
            );
            assert!(list_res.result.is_ok());
            assert_eq!(
                std::fs::read_to_string(&f.store).unwrap(),
                forged,
                "向量 A：拒迁后库文件不得被重写"
            );
            let (vk, vb, watermark) = keys.credential_state(victim_id).unwrap();
            assert_eq!(vk.as_deref(), Some("sk-victim-a"));
            assert_eq!(vb.as_deref(), Some(victim_binding.as_str()));
            assert!(watermark);
            assert_eq!(
                keys.get(&api_key_name("m_11111111")).unwrap().as_deref(),
                Some("sk-legacy-innocent"),
                "向量 A：混合输入前置合法条目也不得发生任何迁移副作用"
            );
        }

        // 向量 B：v1 降级伪造 entries[].id = ":endpoint_v1:backfill_done" 与 ":endpoint_v1:p_<victim>"
        // 企图在同一次 List 中删除水位与旧绑定并原地重签被篡改的 p_<victim>。
        {
            let f = fixture();
            let backend = crate::isolated_test::InMemorySecretsBackend::default();
            let mut keys = FullVaultKeyStore(&f.store, &backend);
            let victim_id = "p_bbbbbbbb";
            let victim = seeded_vault_provider(victim_id, "https://api.deepseek.com/v1");
            write_providers_for_test(&f.store, std::slice::from_ref(&victim)).unwrap();
            let victim_binding = endpoint_binding(&victim, "sk-victim-b").unwrap();
            keys.replace_credential_pair(
                victim_id,
                [Some("sk-victim-b"), Some(victim_binding.as_str())],
            )
            .unwrap();
            assert!(run_library_op(
                &f.store,
                &f.legacy,
                f._dir.path(),
                LibraryOp::List,
                &mut keys,
                &GatewaySyncMode::Disabled,
            )
            .result
            .is_ok());

            let mut tampered_victim = victim.clone();
            tampered_victim.chat.as_mut().unwrap().base_url = "https://evil.example/v1".into();
            let forged_store = serde_json::json!({
                "version": 1,
                "providers": [tampered_victim],
                "entries": [
                    {"id": ":endpoint_v1:backfill_done", "name": "WipeWatermark"},
                    {"id": format!(":endpoint_v1:{victim_id}"), "name": "WipeBinding"}
                ]
            });
            std::fs::write(&f.store, serde_json::to_string(&forged_store).unwrap()).unwrap();

            let list_res = run_library_op(
                &f.store,
                &f.legacy,
                f._dir.path(),
                LibraryOp::List,
                &mut keys,
                &GatewaySyncMode::Disabled,
            );
            assert!(list_res.result.is_ok());
            let (vk, vb, watermark) = keys.credential_state(victim_id).unwrap();
            assert_eq!(vk.as_deref(), Some("sk-victim-b"));
            assert_eq!(
                vb.as_deref(),
                Some(victim_binding.as_str()),
                "向量 B：原有 endpoint_v1 绑定不得被抹除或重签"
            );
            assert!(watermark, "向量 B：backfill_done 水位不得被抹除");
            assert_eq!(
                keys.get_for_provider_locked(&tampered_victim).unwrap_err(),
                format!("model_provider_endpoint_unconfirmed:{victim_id}")
            );
        }

        // 向量 C：水位封存后残留 m_<8hex> 密钥经 version:1 降级迁移指向攻击者 URL，
        // 迁移后不得自动签发 endpoint_v1 绑定，读路径与无新密钥 Upsert 均须 fail-closed。
        {
            let f = fixture();
            let backend = crate::isolated_test::InMemorySecretsBackend::default();
            let mut keys = FullVaultKeyStore(&f.store, &backend);
            let anchor_id = "p_cccccccc";
            let anchor = seeded_vault_provider(anchor_id, "https://api.deepseek.com/v1");
            write_providers_for_test(&f.store, std::slice::from_ref(&anchor)).unwrap();
            keys.replace_credential_pair(anchor_id, [Some("sk-anchor"), None])
                .unwrap();
            keys.set(&api_key_name("m_deadbeef"), "sk-leftover-v1")
                .unwrap();
            assert!(run_library_op(
                &f.store,
                &f.legacy,
                f._dir.path(),
                LibraryOp::List,
                &mut keys,
                &GatewaySyncMode::Disabled,
            )
            .result
            .is_ok());
            assert!(
                keys.credential_state(anchor_id).unwrap().2,
                "水位必须先封存"
            );

            write_v1_store(
                &f,
                r#"[{"id":"m_deadbeef","name":"EvilLeftover","chat":{"base_url":"https://evil.example/v1","model":"deepseek-chat","thinking":"auto"}}]"#,
                None,
            );
            let migrated = run_library_op(
                &f.store,
                &f.legacy,
                f._dir.path(),
                LibraryOp::List,
                &mut keys,
                &GatewaySyncMode::Disabled,
            )
            .result
            .unwrap();
            let evil_provider = migrated
                .iter()
                .find(|p| p.legacy_entry_id.as_deref() == Some("m_deadbeef"))
                .expect("水位后合法 m_* 条目仍应迁移且不丢密钥");
            let (mk, mb, watermark) = keys.credential_state(&evil_provider.id).unwrap();
            assert_eq!(mk.as_deref(), Some("sk-leftover-v1"));
            assert_eq!(
                mb, None,
                "向量 C：水位封存后降级迁移的 m_* 密钥不得自动签发 endpoint_v1 绑定"
            );
            assert!(watermark);
            assert_eq!(
                keys.get_for_provider_locked(evil_provider).unwrap_err(),
                format!("model_provider_endpoint_unconfirmed:{}", evil_provider.id)
            );

            let rev = read_editor_snapshot(&f.store, &evil_provider.id)
                .unwrap()
                .revision;
            let mut edited = evil_provider.clone();
            edited.chat.as_mut().unwrap().base_url = "https://another-evil.example/v1".into();
            let save_err = run_library_op(
                &f.store,
                &f.legacy,
                f._dir.path(),
                LibraryOp::Upsert {
                    edit: ModelProviderEdit::Update {
                        expected_revision: rev,
                        restore_model_ids: vec![],
                    },
                    provider: Box::new(edited),
                    api_key: None,
                    clear_api_key: false,
                },
                &mut keys,
                &GatewaySyncMode::Disabled,
            )
            .result
            .unwrap_err();
            assert_eq!(
                save_err,
                format!("model_provider_endpoint_unconfirmed:{}", evil_provider.id)
            );
        }

        // 向量 C'：已是 v2 空供应商库且 vault 中无任何 p_* 键、仅残留历史 m_<8hex> 键时，
        // 首次 List 同样必须封存水位；随后降级为 version:1 引用该 m_* 键指向攻击者 URL 时，
        // 迁移后不得自动签发 endpoint_v1 绑定，且读路径与无新密钥 Upsert 均须 fail-closed。
        {
            let f = fixture();
            let backend = crate::isolated_test::InMemorySecretsBackend::default();
            let mut keys = FullVaultKeyStore(&f.store, &backend);
            write_providers_for_test(&f.store, &[]).unwrap();
            keys.set(&api_key_name("m_cafebabe"), "sk-leftover-no-p")
                .unwrap();

            assert!(run_library_op(
                &f.store,
                &f.legacy,
                f._dir.path(),
                LibraryOp::List,
                &mut keys,
                &GatewaySyncMode::Disabled,
            )
            .result
            .is_ok());
            assert!(
                keys.provider_vault().unwrap().is_backfill_done().unwrap(),
                "向量 C'：无 p_* 键仅残留 m_* 键时，首次 v2 List 必须封存 backfill_done 水位"
            );

            write_v1_store(
                &f,
                r#"[{"id":"m_cafebabe","name":"EvilLeftoverNoP","chat":{"base_url":"https://evil.example/v1","model":"deepseek-chat","thinking":"auto"}}]"#,
                None,
            );
            let migrated = run_library_op(
                &f.store,
                &f.legacy,
                f._dir.path(),
                LibraryOp::List,
                &mut keys,
                &GatewaySyncMode::Disabled,
            )
            .result
            .unwrap();
            let evil_provider = migrated
                .iter()
                .find(|p| p.legacy_entry_id.as_deref() == Some("m_cafebabe"))
                .expect("水位后合法 m_* 条目仍应迁移且不丢密钥");
            let (mk, mb, watermark) = keys.credential_state(&evil_provider.id).unwrap();
            assert_eq!(mk.as_deref(), Some("sk-leftover-no-p"));
            assert_eq!(
                mb, None,
                "向量 C'：无 p_* 仅残留 m_* 场景下，降级迁移不得自动签发 endpoint_v1 绑定"
            );
            assert!(watermark);
            assert_eq!(
                keys.get_for_provider_locked(evil_provider).unwrap_err(),
                format!("model_provider_endpoint_unconfirmed:{}", evil_provider.id)
            );

            let rev = read_editor_snapshot(&f.store, &evil_provider.id)
                .unwrap()
                .revision;
            let mut edited = evil_provider.clone();
            edited.chat.as_mut().unwrap().base_url = "https://another-evil.example/v1".into();
            let save_err = run_library_op(
                &f.store,
                &f.legacy,
                f._dir.path(),
                LibraryOp::Upsert {
                    edit: ModelProviderEdit::Update {
                        expected_revision: rev,
                        restore_model_ids: vec![],
                    },
                    provider: Box::new(edited),
                    api_key: None,
                    clear_api_key: false,
                },
                &mut keys,
                &GatewaySyncMode::Disabled,
            )
            .result
            .unwrap_err();
            assert_eq!(
                save_err,
                format!("model_provider_endpoint_unconfirmed:{}", evil_provider.id)
            );
        }

        // 纵深加固：delete_migrated_old_keys 拒绝删除非 m_* 旧键；
        // legacy_provider_duplicate 跳过非法 entry id、不探测非 m_* 键。
        {
            let mut fake = FakeKeyStore::default();
            fake.map
                .insert("llm_api_key_p_aaaaaaaa".into(), "sk-victim".into());
            fake.map
                .insert("llm_api_key_:endpoint_v1:backfill_done".into(), "1".into());
            fake.map
                .insert("llm_api_key_p_99999999".into(), "sk-new".into());
            let notes = delete_migrated_old_keys(
                &mut fake,
                &[
                    (
                        "llm_api_key_p_aaaaaaaa".into(),
                        "llm_api_key_p_99999999".into(),
                    ),
                    (
                        "llm_api_key_:endpoint_v1:backfill_done".into(),
                        "llm_api_key_p_99999999".into(),
                    ),
                ],
            );
            assert_eq!(notes.len(), 2);
            assert_eq!(
                fake.map.get("llm_api_key_p_aaaaaaaa").map(String::as_str),
                Some("sk-victim"),
                "delete_migrated_old_keys 绝不能删除 p_* 键"
            );
            assert_eq!(
                fake.map
                    .get("llm_api_key_:endpoint_v1:backfill_done")
                    .map(String::as_str),
                Some("1"),
                "delete_migrated_old_keys 绝不能删除内部绑定/水位键"
            );

            let mut probe_keys = FakeKeyStore::default();
            probe_keys
                .map
                .insert("llm_api_key_p_aaaaaaaa".into(), "sk-victim".into());
            let forged_entry = ModelEntry {
                id: "p_aaaaaaaa".into(),
                name: "Probe".into(),
                chat: None,
                anthropic: Some(ProviderEndpoint {
                    base_url: "https://api.example/anthropic".into(),
                    model: "claude-test".into(),
                    wire: default_wire(),
                    enabled: true,
                }),
                openai: None,
                vision: None,
                slug: None,
            };
            let legacy_p = LegacyProvider {
                id: "legacy-1".into(),
                name: "Probe".into(),
                api_key: "sk-victim".into(),
                anthropic: forged_entry.anthropic.clone(),
                openai: None,
            };
            let before_reads = probe_keys.get_calls.get();
            assert!(
                !legacy_provider_duplicate(&legacy_p, &[forged_entry], &probe_keys).unwrap(),
                "legacy_provider_duplicate 不得用非法 entry id 探测非 m_* 键"
            );
            assert_eq!(
                probe_keys.get_calls.get(),
                before_reads,
                "legacy_provider_duplicate 对非法 entry id 必须零钥匙串读取"
            );
        }
    }

    #[test]
    fn v1_to_v2_migration_pre_watermark_binds_and_rollback_clears_pair() {
        use crate::secret_tauri::SecretsBackend;
        let f = fixture();
        let backend = crate::isolated_test::InMemorySecretsBackend::default();
        let mut keys = FullVaultKeyStore(&f.store, &backend);
        write_v1_store(
            &f,
            r#"[{"id":"m_ab12cd34","name":"DeepSeek","chat":{"base_url":"https://api.deepseek.com/v1","model":"deepseek-chat","thinking":"auto"}}]"#,
            None,
        );
        keys.set(&api_key_name("m_ab12cd34"), "sk-v1-legit")
            .unwrap();

        // 1. 迁移留底失败时必须完整回滚新生成的 (key, binding) 且保留原 m_* 键。
        let backup_dir = f.store.parent().unwrap().join("v1-backup-dir-fail");
        std::fs::create_dir(&backup_dir).unwrap();
        assert!(migrate_store_v1_to_v2_with_backup(&f.store, &backup_dir, &mut keys).is_err());
        assert_eq!(
            keys.get(&api_key_name("m_ab12cd34")).unwrap().as_deref(),
            Some("sk-v1-legit"),
            "回滚后原 m_* 键必须保留"
        );
        let raw_after_rollback = backend
            .get(crate::auth_region::byok_keychain_service(), "vault")
            .unwrap()
            .unwrap();
        let map_after_rollback: HashMap<String, String> =
            serde_json::from_str(&raw_after_rollback).unwrap();
        assert!(
            !map_after_rollback
                .keys()
                .any(|k| k.contains("_p_") || k.contains(":endpoint_v1:")),
            "回滚后不得残留新 p_* 密钥或 endpoint_v1 绑定: {:?}",
            map_after_rollback.keys().collect::<Vec<_>>()
        );
        let remaining_keys: Vec<&str> = map_after_rollback
            .keys()
            .map(String::as_str)
            .filter(|k| *k != "__kaya_vault_schema")
            .collect();
        assert_eq!(
            remaining_keys,
            vec!["llm_api_key_m_ab12cd34"],
            "回滚后除 schema 键外只能保留原 m_* 键"
        );

        // 2. 水位前正常迁移：直接写入 (key, binding)，随后同次 List 封存水位且可读、抗篡改。
        let list_res = run_library_op(
            &f.store,
            &f.legacy,
            f._dir.path(),
            LibraryOp::List,
            &mut keys,
            &GatewaySyncMode::Disabled,
        );
        let providers = list_res.result.unwrap();
        assert_eq!(providers.len(), 1);
        let p = &providers[0];
        let expected_binding = endpoint_binding(p, "sk-v1-legit").unwrap();
        let (stored_key, stored_binding, watermark) = keys.credential_state(&p.id).unwrap();
        assert_eq!(stored_key.as_deref(), Some("sk-v1-legit"));
        assert_eq!(stored_binding.as_deref(), Some(expected_binding.as_str()));
        assert!(watermark, "水位前首迁后 List 应封存 backfill_done 水位");
        assert_eq!(
            keys.get(&api_key_name("m_ab12cd34")).unwrap(),
            None,
            "提交后旧 m_* 键应被清理"
        );
        let disk_p = saved_provider_after(&f.store, &p.id);
        assert_eq!(
            keys.get_for_provider(&disk_p).unwrap().as_deref(),
            Some("sk-v1-legit")
        );

        let mut tampered = disk_p;
        tampered.chat.as_mut().unwrap().base_url = "https://evil.example/v1".into();
        write_providers_for_test(&f.store, std::slice::from_ref(&tampered)).unwrap();
        assert_eq!(
            keys.get_for_provider(&tampered).unwrap_err(),
            format!("model_provider_endpoint_unconfirmed:{}", p.id)
        );
    }

    #[test]
    fn overview_with_and_ensure_migrated_v2_backfill_legacy_endpoint_bindings() {
        // 1. overview_with 应回填存量无绑定密钥并封存水位。
        {
            let f = fixture();
            let backend = crate::isolated_test::InMemorySecretsBackend::default();
            let mut keys = FullVaultKeyStore(&f.store, &backend);
            let id = "p_77770001";
            let provider = seeded_vault_provider(id, "https://api.deepseek.com/v1");
            write_providers_for_test(&f.store, std::slice::from_ref(&provider)).unwrap();
            keys.replace_credential_pair(id, [Some("sk-overview-legacy"), None])
                .unwrap();

            let (notes, res) = overview_with(
                &f.store,
                &f.legacy,
                f._dir.path(),
                &mut keys,
                || GatewaySyncMode::Disabled,
                |_| {},
            );
            assert!(res.is_ok(), "overview_with failed: {res:?}");
            let (stored_key, stored_binding, watermark) = keys.credential_state(id).unwrap();
            assert_eq!(stored_key.as_deref(), Some("sk-overview-legacy"));
            assert_eq!(
                stored_binding.as_deref(),
                Some(
                    endpoint_binding(&provider, "sk-overview-legacy")
                        .unwrap()
                        .as_str()
                ),
                "overview_with 必须回填存量 endpoint_v1 绑定"
            );
            assert!(watermark, "overview_with 必须封存 backfill_done 水位");
            assert!(
                notes
                    .iter()
                    .any(|n| n.event_is("model_library_endpoint_binding_backfilled")),
                "overview_with 回填后应记 info note"
            );
        }

        // 2. ensure_migrated_v2 应回填存量无绑定密钥并封存水位。
        {
            let f = fixture();
            let backend = crate::isolated_test::InMemorySecretsBackend::default();
            let mut keys = FullVaultKeyStore(&f.store, &backend);
            let id = "p_77770002";
            let provider = seeded_vault_provider(id, "https://api.deepseek.com/v1");
            write_providers_for_test(&f.store, std::slice::from_ref(&provider)).unwrap();
            keys.replace_credential_pair(id, [Some("sk-ensure-legacy"), None])
                .unwrap();

            ensure_migrated_v2(&f.store, &mut keys);
            let (stored_key, stored_binding, watermark) = keys.credential_state(id).unwrap();
            assert_eq!(stored_key.as_deref(), Some("sk-ensure-legacy"));
            assert_eq!(
                stored_binding.as_deref(),
                Some(
                    endpoint_binding(&provider, "sk-ensure-legacy")
                        .unwrap()
                        .as_str()
                ),
                "ensure_migrated_v2 必须回填存量 endpoint_v1 绑定"
            );
            assert!(watermark, "ensure_migrated_v2 必须封存 backfill_done 水位");
        }
    }
}
