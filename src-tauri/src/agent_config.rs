//! Agent 模型配置管理（统一模型库式）—— 按各 agent 自己的配置文件格式
//! 读/写"当前生效"的模型供应商配置：
//!
//! - claude-code → `~/.claude/settings.json` 的 `env` 块
//!   （ANTHROPIC_BASE_URL / ANTHROPIC_AUTH_TOKEN / ANTHROPIC_MODEL +
//!   tier 映射 ANTHROPIC_DEFAULT_{OPUS,SONNET,HAIKU}_MODEL{,_NAME} +
//!   对应 _SUPPORTED_CAPABILITIES / ANTHROPIC_SMALL_FAST_MODEL /
//!   CLAUDE_CODE_MAX_CONTEXT_TOKENS）与顶层 `modelPicker.options`
//!   （全量模型目录进 /model 列表）及 `effortLevel`（可被会话选择覆盖的默认档）;
//!   另有 kaya 自有的 `~/.kaya/agents/claude/settings.json`（2026-10-19
//!   全量目录 Task 10:启动命令 `claude --settings` 指向的隔离文件,
//!   只含同款 `env` + `modelPicker` + `effortLevel`,Revoke 复位为 `{}`）
//! - kimi-code   → `~/.kimi-code/config.toml`（providers + models +
//!   default_model；KIMI_CODE_HOME 环境变量优先）
//! - opencode    → `~/.config/opencode/opencode.json`
//!   （provider.<id> 自定义块 + 顶层 model）
//! - codex       → `$CODEX_HOME/kaya.config.toml`（2026-09-09 方案 B:
//!   codex `--profile kaya` 选取的 profile 文件,自包含 model_provider/
//!   model 顶层指针 + model_providers 块 + model_catalog_json 指向生成
//!   的 kaya-model-catalog.json;官方 base config.toml 不再由 kaya 写入
//!   —— 它与 ChatGPT 桌面 app 共享,旧版 kaya 的顶层 model_provider
//!   曾被 app 改写的 model 打回第三方端点致 app 全功能挂掉;apply 时
//!   顺带把 2026-09-09 前写入 config.toml 的 kaya 痕迹迁走）
//!
//! 安全约定：
//! - API key 明文写入 agent 自己的配置文件 —— 这是各 CLI 自身的读取
//!   机制（各 CLI 自身的约定）；kaya 的 keychain 只管 kaya 自己的 key。
//! - `apply_config` / `ModelConfigApplyArgs` 自 2026-09-10 起只被
//!   `agent_model_sync` 使用(唯一写入点是模型库);它们**不再跨越 IPC 边界**
//!   —— 旧的 `agents_model_config_apply` 命令已删除,绑定 / 收敛只经
//!   `agents_model_bind` 与库侧自动收敛。
//! - `agents_model_config_get` **永远不回传 key**，只回 `has_api_key` 与
//!   `entry_key_present`（绑定条目在 keychain 里有没有，只是一个布尔 ——
//!   2026-09-10 评审 m2）。`has_api_key` 的含义是「**kaya 托管的那份凭据**
//!   写没写进配置」而不是「文件里有没有任何 key」：claude-code 只看
//!   `ANTHROPIC_AUTH_TOKEN`(见 `CLAUDE_CREDENTIAL_KEY`)，用户自己的
//!   `ANTHROPIC_API_KEY` 不计入 —— 否则它会在面板上造出假 drift 并诱使
//!   clear 分支删掉一把 kaya 从未写过的用户密钥(2026-09-10 复审 n4)。
//! - 写前生成 `<file>.bak` 备份（覆盖旧备份）；读-改-写保留未知字段。
//! - 启动隔离文件(`~/.kaya/agents/claude/settings.json`)由 kaya 生成、
//!   不参与接管快照:内容 = user settings 的 `env` + `modelPicker` + `effortLevel` 镜像
//!   (0o600 原子写);含保留的用户 env / picker 原文,按敏感配置保护,
//!   IM/远程 shell 不可读取。模型库真实 key / OAuth token 不写入此副本。
//!
//! 核心 IO（路径解析 / JSON·TOML 读-改-写 / 备份写入 / home 解析）已下沉到
//! `kaya_core::agents::config`，供本模块与 chat 的 agent_config 工具共用；
//! 这里只保留模型供应商读-改-写和 `#[tauri::command]` 包装层。
//! 核心函数接收 `home: &Path`（测试注入 tempdir）；`#[tauri::command]`
//! 包装层负责从环境解析真实路径。

/// model_library.rs 复用同一个备份写入实现。
pub(crate) use kaya_core::agents::config::write_with_backup;
use kaya_core::agents::config::{
    agent_home, config_path_for, read_json_object, read_toml_table, CODEX_BASE_CONFIG_FILE,
};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// kimi-code 写入用的固定 provider / 模型别名 —— 不与用户已有条目冲突
/// 的 kaya 专属命名空间。
/// `pub(crate)`:agent_model_sync 的身份登记要靠这些名字判断「这份配置确实
/// 是 kaya 写过的」(B1,见 `has_kaya_marker`)—— 常量只有一处定义,标记
/// 与写入点不可能漂移。
pub(crate) const KIMI_PROVIDER_NAME: &str = "kaya-switch";
const KIMI_MODEL_ALIAS: &str = "kaya-switch/main";
const KIMI_DEFAULT_CONTEXT: i64 = 262144;
/// opencode 自定义 provider id(顶层 `model = "kaya/<model-id>"` 引用
/// `provider.kaya.models` 的键;网关形态别名本体 `kaya/<slug>` 落在条目
/// `id` 字段,见 `opencode_apply`)。
pub(crate) const OPENCODE_PROVIDER_ID: &str = "kaya";
/// opencode `limit.output` 的保守缺省(2026-10-21 review 阻塞修复):
/// opencode schema 要求 limit 存在时 output **必填**;`max_output_tokens`
/// 未知时**绝不写 0**(会被当 max_tokens clamp / auto-compact 预算,轻则
/// 压缩行为异常重则破坏会话),回退 2026 代 chat 模型的公共下限 8K ——
/// 偏小只缩短单次生成,是安全方向;目录蒸馏 `limit.output` 覆盖率
/// ≥98%,未知仅是长尾。covers 与 apply 必须共用本常量与
/// `opencode_limit_json`(两处口径漂移 → 自愈重写死循环)。
const OPENCODE_DEFAULT_MAX_OUTPUT_TOKENS: u64 = 8_192;
/// 网关形态模型别名前缀(`kaya/<slug>`,slug 缺失回退 entry_id 形态,
/// §15.2 / §3.3)—— Revoke 干净度校验用它识别残留在配置里的 kaya 别名
/// (用户自有模型名不带此前缀)。
const KAYA_MODEL_ALIAS_PREFIX: &str = "kaya/";
/// codex 自定义 provider id（`model_provider = "kaya"` 顶层指针指向
/// `[model_providers."kaya"]` 块,对应 opencode 的 provider.kaya 命名空间）。
pub(crate) const CODEX_PROVIDER_ID: &str = "kaya";
/// codex 官方 config.toml 里直接落 token 的字段(2026-09-08 官方
/// config-reference 核实:标注 discouraged 但是当前唯一直接写字段;
/// experimental_ 前缀字段未来可能被上游移除 —— 届时切 env_key + 环境
/// 注入方案,只需改这一个常量与写入点)。
const CODEX_BEARER_FIELD: &str = "experimental_bearer_token";
/// 当前 codex 唯一支持的 wire 协议(2026-09-08 官方 config-reference
/// 核实);显式写出而非依赖默认值,防上游默认值翻转。
const CODEX_WIRE_API: &str = "responses";
/// 生成的 codex 模型目录文件名(放 $CODEX_HOME 下,顶层
/// `model_catalog_json` 指向它)。
const CODEX_CATALOG_FILE: &str = "kaya-model-catalog.json";
/// codex 的思考档位键(官方 config-basic → Reasoning effort)。写进 kaya 的
/// **profile**(`kaya.config.toml`)是 kaya 投影;官方 base config 里的同名键
/// 是用户自己的,Revoke 绝不动它 —— 见 [`codex_strip_profile_projection`]。
const CODEX_EFFORT_KEY: &str = "model_reasoning_effort";
/// 旧版 Claude 投影使用的值，仍用于识别历史所有权和兼容无目录的调用。
pub(crate) const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 128_000;
/// claude-code `modelPicker.options[].behavesAs` 的值:必须是运行中
/// claude 版本 catalog 里已知的模型(2.1.263 实测 catalog 含
/// claude-sonnet-4-6),让自定义模型继承已知模型的 prompt profile /
/// capability / effort 默认值;若未来版本不认识该值,picker 行只是
/// 不显示,不会报错(优雅降级)。
const CLAUDE_BEHAVES_AS_MODEL: &str = "claude-sonnet-4-6";
/// kaya 写入的 picker 行 description 标记 —— 再次 apply 时凭它识别
/// 并替换旧 kaya 行(用户手写行不带此标记,原样保留)。
/// `pub(crate)`:agent_model_sync 的 B1 标记判定共用同一个字面量。
pub(crate) const CLAUDE_PICKER_ROW_NOTE: &str = "configured by kaya";
/// claude-code 的**唯一**托管凭据字段(2026-09-10 复审 n4):kaya 写它
/// (`claude_apply`)、读它(`claude_get` 的 `has_api_key` / `current_api_key`)、
/// 清它(clear 分支与 un-apply)全走这一个常量,三处口径不会分叉。
/// 用户自己的 `ANTHROPIC_API_KEY` **不在**托管范围内 —— 见
/// `CLAUDE_MANAGED_ENV_KEYS` 的说明。
const CLAUDE_CREDENTIAL_KEY: &str = "ANTHROPIC_AUTH_TOKEN";

/// claude-code `env` 里 kaya 写入过 / 会写入的键 —— un-apply 的清理清单
/// (apply 的写入点即此集合的补集来源,见 claude_apply)。**`ANTHROPIC_API_KEY`
/// 刻意不在其中**:kaya 的托管凭据字段只有 `ANTHROPIC_AUTH_TOKEN`,现存的
/// API_KEY 是用户自己的,与其它用户字段同等对待(un-apply 与清 key 分支
/// 都不动它;`has_api_key` / `current_api_key` 也因此只看 AUTH_TOKEN)。
///
/// `CLAUDE_CODE_MAX_CONTEXT_TOKENS` 采用所有权更新:覆写侧接受「上次写入
/// 证据」或「接管前缺席」的旧版推断(推断值被覆写前会记进快照的
/// `displaced_values`,Revoke 写回);删除侧只认上次写入证据,推断值保留
/// —— 覆写可恢复、删除不可恢复,两侧口径故意不对称。
///
/// 其余 14 个键由 apply 按投影覆写或清理;`ANTHROPIC_AUTH_TOKEN` 是 kaya
/// 的托管凭据字段(apply 拿得到 key 时写入,库条目没 key 时由 clear 分支
/// 摘掉)。思考能力与旧版 effort env 可能已有用户值,必须同时纳入 core 的
/// 快照与覆写闸;当前顶层 effortLevel 也走同一证据链。Revoke 先摘除再由
/// 快照写回原值 —— **摘除本身要走逐键所有权证据闸**:旧 v2 快照没有这些
/// 键,恢复写不回来(2026-10-24 review 阻塞修复)。
const CLAUDE_MANAGED_ENV_KEYS: [&str; 15] = [
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_MODEL",
    CLAUDE_CREDENTIAL_KEY,
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
    "CLAUDE_CODE_EFFORT_LEVEL",
];

/// 受支持的 agent(apply / get / unapply / 配置同步共用的唯一清单)。
/// 与 `kaya_core::agents::config::SUPPORTED_CONFIG_AGENTS` 同集合:本模块
/// 的是「模型配置读写」视角,那条是「agent 配置文件 IO」视角。
pub const SUPPORTED_AGENT_IDS: [&str; 4] = ["claude-code", "kimi-code", "opencode", "codex"];

#[derive(Serialize)]
pub struct ModelConfigStatus {
    pub supported: bool,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub has_api_key: bool,
    /// 配置文件绝对路径（UI 展示用；unsupported 时为 None）
    pub config_path: Option<String>,
    /// 绑定的模型库条目 id（命令层从 bindings 填；核心 get_status 一律留
    /// None —— 「谁在用哪条条目」是库侧的显式绑定记录，不是配置文件内容）。
    /// 2026-10-16（供应商分层 Task 8）：wire 键名保留，值现为 provider id
    /// （`p_`…；legacy 载体绑定仍可能是老 entry id `m_`…）。
    pub entry_id: Option<String>,
    /// 绑定的模型 id（2026-10-16 Task 11 新增，与 entry_id 同源 = 库
    /// bindings；命令层填，核心 get_status 留 None）。新形状绑定 →
    /// `Some(model_id)`；legacy 载体（模型待定）/ 无绑定 → None。
    /// 前端两级「默认模型」select 的当前值由 entry_id + model_id 合成。
    #[serde(default)]
    pub model_id: Option<String>,
    /// 绑定条目在 keychain 里的 key **是否存在（非空）**（2026-09-10 评审 m2）：
    /// 有绑定 = `Some(true/false)`，无绑定 / unsupported = `None`。
    ///
    /// 为什么需要它：面板的 drift 判定原本只看 (base_url, model)，于是
    /// 「agent 配置文件里的明文 key 被外部改掉 / 清掉」既无提示、按钮也因
    /// 显示「使用中」而禁用。**只暴露存在与否，绝不回传 key 本身** —— 取值
    /// 由命令层查 keychain 得到，核心 `get_status` 一律留 None（同 entry_id）。
    #[serde(default)]
    pub entry_key_present: Option<bool>,
    /// 配置形态（模型网关 §14.1 期望态）：base_url 指向本机网关回环
    /// （`http://127.0.0.1:<port>`）且 model 是 `kaya/<slug>` 自描述别名
    /// （slug 缺失回退 entry_id 形态）→ `"gateway"`；有端点值 → `"direct"`；
    /// 空配置 → `None`。展示层数据
    /// （toast 分支 / 面板提示用），drift 判定仍走期望态比对，不消费本字段。
    #[serde(default)]
    pub form: Option<String>,
    /// §17.3(2026-10-14):该 agent 的 per-agent 网关开关(库文件 bindings
    /// 里的 `via_gateway`)。有绑定 → `Some(true/false)`;无绑定 /
    /// unsupported → `None`(开关不渲染)。命令层从 bindings 填,核心
    /// `get_status` 一律留 None(同 entry_id)。
    #[serde(default)]
    pub via_gateway: Option<bool>,
    /// §17.5(2026-10-14):冲突徽标 —— 该 agent 已接入网关(via=true)且
    /// 配置带 kaya 标记但被外部改动(§17.4 裁决的冲突态),等用户显式
    /// 「重新接入」。命令层只读复算(`agent_model_sync::is_drift_conflict`,
    /// 与 sync 裁决同一分类器),核心 `get_status` 一律 false。**前端不要
    /// 用值比对代替它**(网关形态下端点值与条目永远不相等,值比对必误报)。
    #[serde(default)]
    pub drift_conflict: bool,
}

/// 删除式接管的删除集合(Task 11,spec §8.5):「接管时已存在」的非 kaya
/// provider/model 条目名,来自接管快照的 `sections`(capture 时已剥离 kaya
/// 命名空间条目)。只存条目名,不存内容 —— 恢复侧才需要原值(经快照),
/// 删除侧只需要「删谁」。
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct TakeoverEntries {
    pub providers: Vec<String>,
    pub models: Vec<String>,
}

#[derive(Deserialize)]
pub struct ModelConfigApplyArgs {
    pub base_url: String,
    /// 空串 = 不改动现有 key（保留 OAuth / 已有 key 场景）；与
    /// `clear_api_key` 同时为真时语义改为「显式清掉配置里的 key」。
    pub api_key: String,
    pub model: String,
    /// true 且 `api_key` 为空(trim 后)= 显式把 key 从 agent 配置文件里
    /// 删掉(模型库里那条条目已经没有 key 了)。false / 缺省 = 旧语义
    /// 「空 api_key 表示保留现有 key」。`api_key` 非空时本字段被忽略。
    ///
    /// **内部契约**(2026-09-10 agent 配置归属收敛 §3.4):只有
    /// `agent_model_sync::sync_agent` 还在用它 —— 本结构不再跨越 IPC 边界
    /// (`agents_model_config_apply` 已删除;绑定由 `agents_model_bind` 完成)。
    #[serde(default)]
    pub clear_api_key: bool,
    /// 2026-10-19(全量目录 Task 9):**全量候选投影**(spec §6,
    /// `agent_model_sync::project_catalog_rows` 的产物)—— 网关形态下库内
    /// 全部满足「模型启用 + 模型 protocols 覆盖本 agent 协议 + provider 在
    /// 本协议有可用切片 + provider 凭据就绪」的 (provider, model) 各一行,
    /// 绑定模型置顶。claude-code(Task 10)/ kimi-code(Task 11)/
    /// opencode(Task 12)/ codex(Task 13)的 `*_apply` 逐行消费。
    #[serde(default)]
    pub catalog_models: Vec<crate::agent_model_sync::CatalogProjectionRow>,
    /// 绑定模型的完整别名(= `model`;`kaya/<slug>` 形态)—— claude_apply
    /// (Task 10 起消费)用它写 tier 路由值 / 查默认模型上下文;
    /// Task 11-13 的其余 apply 相继消费。
    #[serde(default)]
    pub default_alias: String,
    /// 2026-10-20(最终评审 I-1 同款契约):**受管键面「删了能恢复」闸** ——
    /// 接管会**覆写**的受管标量键(claude 的 `env.*` / `modelPicker.*` /
    /// `model`、kimi 的 `default_model`、opencode 的 `model`)必须可恢复:
    /// 快照里存着这些键的**盘上原值**才算。为假(快照不可用 / 只记了
    /// 「不知道」/ 用户改过值)→ apply **不覆写**这些键,只写 kaya 自有
    /// 命名空间 + 留痕 `takeover_not_restorable:<agent>`。
    /// 与 `claude_api_key_snapshot`(删键闸)同源,区别是那一条管「删键」、
    /// 这一条管「覆写键」;两者都源自 §8.6「删了恢复不了就不删/不覆写」。
    #[serde(default)]
    pub managed_keys_restorable: bool,
    /// 2026-10-20(最终评审 Important-1):**用户自有 `env.ANTHROPIC_API_KEY`
    /// 的删除闸** —— 只有当接管快照里**存着将被删掉的那个值**时才允许删。
    /// `Some(v)` = 快照里记的该键原值(与盘上当前值**逐字相同**才可删);
    /// `None` = 快照里没有该键(占位快照 keys 为空 / 拍摄后用户自己加回
    /// / v1 快照无 keys)。
    ///
    /// 口径要点:**「有快照」不等于「快照里有将被删的那个值」** ——
    /// 占位快照(接管前状态未知)根本没记下用户原值;`Reused` 分支记的是
    /// **拍摄时刻**的值,用户此后换了 key 时删掉的是新值而快照里只有旧
    /// 值。两种情况删了都**恢复不了** = 不可恢复的数据损失(§8.6 同款
    /// 降级契约):闸不放行时保留用户字段 + 留痕 `claude_user_api_key_kept`。
    /// sync 层在 capture 之后按快照内容填。
    #[serde(default)]
    pub claude_api_key_snapshot: Option<String>,
    /// 严格接管:清除「接管时已存在」的外来条目(接管后新增的条目按
    /// spec §8.5 保留,实际合并语义在 Task 10-13 的 apply 侧 + 快照)。
    #[serde(default)]
    pub replace_models: bool,
    /// 2026-10-19(全量目录 Task 11,kimi 删除式接管):「接管时已存在」的
    /// 非 kaya provider/model 条目名(来自接管快照 `sections`,由 sync 层在
    /// capture 后填入)。`kimi_apply` 在 `replace_models` 为真时删除这些
    /// 条目 —— 接管后用户新增的条目不在清单里,保留(spec §8.5)。
    /// `None` = 快照不可用(capture 失败 / v1 无 sections)→ **不得删除**
    /// 任何非 kaya 条目(§8.6 防「删了恢复不了」),只写 kaya 命名空间。
    #[serde(default)]
    pub takeover_entries: Option<TakeoverEntries>,
    /// §19(2026-10-14):绑定条目的面板显示名 —— 仅 claude-code 网关形态由
    /// sync 层填充(tier `ANTHROPIC_DEFAULT_*_MODEL_NAME` 与 picker 行 label
    /// 显示它,不再显示不透明 alias)。None(直连形态 / 其它 agent)→ 回落
    /// `args.model`,行为与既往逐字一致。同属纯内部契约,不跨 IPC。
    #[serde(default)]
    pub model_display: Option<String>,
    /// 2026-10-19(全量目录 Task 12,opencode `enabled_providers` 门):本机
    /// opencode 版本是否**可假定支持**顶层 `enabled_providers` 白名单
    /// (spec §7.3)。sync 层经版本探测填写 —— 探不到 / 版本低于阈值一律
    /// false(「不可假定支持」),严格接管下 apply 走「快照后移除其它
    /// provider 块」的回退;true → 写 `enabled_providers = ["kaya"]` 门。
    /// 版本支持未经真机核验,阈值见
    /// `agent_model_sync::OPENCODE_ENABLED_PROVIDERS_MIN_VERSION`。
    /// 其它 agent / 直连形态恒 false(不消费)。
    #[serde(default)]
    pub enabled_providers_supported: bool,
    /// 2026-10-19(全量目录 Task 13,codex 全局接管):base `~/.codex/
    /// config.toml` 接管的「允许写」闸。sync 层在 apply 前经 core
    /// `capture_if_needed` 拍 `codex-base` 快照,成功才置真;`codex_apply`
    /// 据它把网关形态写进 base(顶层三键 + `[model_providers.kaya]`,同样
    /// 只写 loopback + 占位 token)。恒 false(缺省)= 不动 base —— 快照
    /// 不可用时 sync 只写 profile + 带 warn(覆盖用户配置而没有可恢复快照
    /// = 不可恢复,同 Task 11/12 的降级契约)。纯内部契约,不跨 IPC。
    #[serde(default)]
    pub codex_base_takeover: bool,
}

/// 已解析协议端点的最小视图(`agent_model_sync` 的 sync / drift 判定
/// 入参):`model_library::ProviderEndpoint` 经它传入,本模块不反向依赖
/// 模型库类型。
pub struct ResolvedEndpointLike {
    pub base_url: String,
    pub model: String,
}

fn status_from_parts(
    agent_id: &str,
    home: &Path,
    base_url: Option<String>,
    model: Option<String>,
    has_api_key: bool,
) -> ModelConfigStatus {
    let form = config_form(base_url.as_deref(), model.as_deref());
    ModelConfigStatus {
        supported: true,
        base_url,
        model,
        has_api_key,
        config_path: config_path_for(agent_id, home).map(|p| p.display().to_string()),
        entry_id: None,
        model_id: None,
        entry_key_present: None,
        form,
        via_gateway: None,
        drift_conflict: false,
    }
}

fn unsupported() -> ModelConfigStatus {
    ModelConfigStatus {
        supported: false,
        base_url: None,
        model: None,
        has_api_key: false,
        config_path: None,
        entry_id: None,
        model_id: None,
        entry_key_present: None,
        form: None,
        via_gateway: None,
        drift_conflict: false,
    }
}

/// 配置值是否指向本机网关（§14.1 期望形态的自描述标记）：base_url 是
/// `http://127.0.0.1:<port>`（允许拖路径后缀）且 model 是 `kaya/<别名>`。
/// 命中时返回别名后缀段 —— 可能是 legacy `m_` id / `p_` provider id /
/// 模型级 slug(spec §3.3),归一成 (provider, model) 由调用方经
/// `agent_model_sync::resolve_alias_segment_v2` 完成(v1
/// `resolve_alias_segment` 已随 Task 9 退役删除)。
/// 两个条件缺一不可 —— 用户自己起的 loopback 端点（本地代理 / Ollama）
/// model 不带 kaya/ 前缀，不会被误判。
pub(crate) fn gateway_alias_entry_id<'m>(base_url: &str, model: &'m str) -> Option<&'m str> {
    let rest = base_url.trim().strip_prefix("http://127.0.0.1:")?;
    let port_len = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if port_len == 0 {
        return None;
    }
    // 端口段之后只允许结束或路径后缀（`http://127.0.0.1:8080x` 不算）。
    let tail = &rest[port_len..];
    if !tail.is_empty() && !tail.starts_with('/') {
        return None;
    }
    let entry_id = model.trim().strip_prefix("kaya/")?;
    (!entry_id.is_empty()).then_some(entry_id)
}

/// `ModelConfigStatus.form` 的取值（§14.1）：网关形态 → "gateway"；
/// 有端点值 → "direct"；否则 None。
fn config_form(base_url: Option<&str>, model: Option<&str>) -> Option<String> {
    match (base_url, model) {
        (Some(b), Some(m)) if gateway_alias_entry_id(b, m).is_some() => Some("gateway".to_string()),
        (Some(_), _) | (_, Some(_)) => Some("direct".to_string()),
        _ => None,
    }
}

// —— 通用 JSON / TOML 读-改-写(已下沉到 kaya_core::agents::config,见文件头) ——

// —— claude-code ——

fn claude_get(home: &Path) -> Result<ModelConfigStatus, String> {
    let path = config_path_for("claude-code", home).unwrap();
    let obj = read_json_object(&path)?;
    let env = obj
        .get("env")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let base_url = env
        .get("ANTHROPIC_BASE_URL")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let model = env
        .get("ANTHROPIC_MODEL")
        .and_then(|v| v.as_str())
        .map(claude_logical_model);
    // 只看 kaya 的托管凭据字段 `ANTHROPIC_AUTH_TOKEN`(2026-09-10 复审 n4)。
    // 语义是「**kaya 托管的那份凭据**写没写进配置」,**不是**「这个文件里
    // 有没有任何 key」—— 只设了 `ANTHROPIC_API_KEY`(用户自己的字段)的配置
    // 在这里一律读成 false,面板显示「未配置密钥」。这样三处口径才一致:
    // `has_api_key`(配置文件里 kaya 托管凭据在不在)、前端 drift 的 key 维度、
    // 以及 `entry_key_present`(绑定条目在 keychain 里有没有 key)说的都是
    // 同一件事。反之(认 API_KEY)会让 `entry_key_present=false` +
    // `has_api_key=true` 被判成 drift 并放开「使用」按钮 —— 用户一点,
    // `clear_api_key` 就把一把 kaya 从未写过、纯属用户自己的密钥删掉。
    let has_api_key = env
        .get(CLAUDE_CREDENTIAL_KEY)
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty());
    Ok(status_from_parts(
        "claude-code",
        home,
        base_url,
        model,
        has_api_key,
    ))
}

/// Claude Code 的 `_SUPPORTED_CAPABILITIES` 取值(2026-10-24)。
///
/// `claude_apply` 与 [`claude_picker_covers`] **共用同一实现** —— 两处
/// 口径漂移会让 covers 永远判不覆盖、每轮 sync 白重写一次(与
/// `opencode_limit_json` 同款纪律)。
///
/// 只声明**我们有正向信息**的能力;无任何信息 → `None`(不写键,保持
/// claude 自己的模型名探测):
/// - `effort` ← 档位集合至少含 Claude 支持的 low/medium/high/xhigh/max;
/// - `xhigh_effort` / `max_effort` ← 集合含对应档位(claude 默认不给非
///   内置模型这两档);
/// - `thinking` ← 投影 capabilities 含 thinking(思考能力有效)。
pub(crate) fn claude_supported_capabilities(
    row: Option<&crate::agent_model_sync::CatalogProjectionRow>,
) -> Option<String> {
    let has_level =
        |level: &str| row.is_some_and(|r| r.thinking_efforts.iter().any(|e| e == level));
    let mut supported: Vec<&str> = Vec::new();
    if ["low", "medium", "high", "xhigh", "max"]
        .iter()
        .any(|level| has_level(level))
    {
        supported.push("effort");
        if has_level("xhigh") {
            supported.push("xhigh_effort");
        }
        if has_level("max") {
            supported.push("max_effort");
        }
    }
    if row.is_some_and(|r| r.capabilities.iter().any(|c| c == "thinking")) {
        supported.push("thinking");
    }
    (!supported.is_empty()).then(|| supported.join(","))
}

/// `effortLevel` 的官方词表比共享模型库窄:`minimal` / `max` / `auto` 不能持久写入;
/// `max` 仍可由运行时配置做 session-only 选择。apply 与 covers 共用这一
/// 过滤口径;不支持 / 未声明都按「键应缺席」处理,交给 Claude 自己解析默认档。
pub(crate) fn claude_default_effort(
    row: Option<&crate::agent_model_sync::CatalogProjectionRow>,
) -> Option<&str> {
    let effort = row.and_then(|r| r.thinking_default.as_deref())?;
    (agent_effort_allowed("claude-code", effort)
        && matches!(effort, "low" | "medium" | "high" | "xhigh"))
    .then_some(effort)
}

pub(crate) const CLAUDE_SUPPORTED_CAPABILITY_ENV_KEYS: [&str; 3] = [
    "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
];
/// 旧版投影键。它的优先级高于 `/effort`,现在只在 apply 迁移与 Revoke 时清理。
pub(crate) const CLAUDE_EFFORT_ENV_KEY: &str = "CLAUDE_CODE_EFFORT_LEVEL";
pub(crate) const CLAUDE_EFFORT_SETTING_KEY: &str = "effortLevel";
const CLAUDE_CONTEXT_ENV_KEY: &str = "CLAUDE_CODE_MAX_CONTEXT_TOKENS";

pub(crate) fn claude_context_window_tokens(
    row: Option<&crate::agent_model_sync::CatalogProjectionRow>,
) -> Option<u64> {
    match row {
        Some(row) => row.context_window,
        None => Some(DEFAULT_CONTEXT_WINDOW_TOKENS),
    }
}

fn claude_logical_model(model: &str) -> String {
    if model.starts_with(KAYA_MODEL_ALIAS_PREFIX) {
        return model.strip_suffix("[1m]").unwrap_or(model).to_string();
    }
    model.to_string()
}

/// `behavesAs` 会让自定义模型继承 200K 窗口；官方 `[1m]` 后缀显式恢复 1M。
/// 元数据里 1,048,576 / 1,050,000 等 ≥1M 的窗口都压到官方 `[1m]` 声明
/// (Claude 侧按 1,000,000 解释),UI 仍展示元数据原值。
fn claude_wire_model_with_context(alias: &str, context_tokens: u64) -> String {
    let base = alias.strip_suffix("[1m]").unwrap_or(alias);
    if context_tokens >= 1_000_000 {
        format!("{base}[1m]")
    } else {
        base.to_string()
    }
}

fn claude_wire_model(
    alias: &str,
    row: Option<&crate::agent_model_sync::CatalogProjectionRow>,
) -> String {
    claude_wire_model_with_context(alias, claude_context_window_tokens(row).unwrap_or_default())
}

fn claude_effective_context_window_tokens(
    home: &Path,
    obj: &serde_json::Map<String, serde_json::Value>,
    row: Option<&crate::agent_model_sync::CatalogProjectionRow>,
) -> u64 {
    let desired = claude_context_window_tokens(row);
    let Some(env) = obj.get("env").and_then(|value| value.as_object()) else {
        return desired.unwrap_or_default();
    };
    if claude_context_window_needs_update(home, env, desired) {
        return desired.unwrap_or_default();
    }
    env.get(CLAUDE_CONTEXT_ENV_KEY)
        .and_then(|value| match value {
            serde_json::Value::String(current) => current.parse::<u64>().ok(),
            serde_json::Value::Number(current) => current.as_u64(),
            _ => None,
        })
        .or(desired)
        .unwrap_or_default()
}

/// **删除侧**所有权(un-apply):只认硬证据 —— `last_applied_values` 记着
/// 「上次写下的就是这个值」。快照缺失(没有任何接管记录)时,历史默认
/// 128000 作为一次性迁移例外;快照存在但损坏无法证明写入者,必须
/// fail-closed(删除不可逆,.bak 只有上一版)。
fn claude_context_window_is_kaya_owned(home: &Path, current: &str) -> bool {
    let root = home.join(".kaya");
    let path = format!("env.{CLAUDE_CONTEXT_ENV_KEY}");
    let snapshot = kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code");
    if snapshot
        .as_ref()
        .and_then(|snap| snap.last_applied_values.get(&path))
        == Some(&current.to_string())
    {
        return true;
    }
    current == DEFAULT_CONTEXT_WINDOW_TOKENS.to_string()
        && snapshot.is_none()
        && std::fs::symlink_metadata(kaya_core::agents::config_snapshot::snapshot_path(
            &root,
            "claude-code",
        ))
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// 快照证明接管前该键不存在、且从未记过写入证据 —— 旧版 kaya「填缺写入」
/// 是唯一可能的写入者。用户接管后手调值无法与旧版写入区分,所以本推断
/// **只给覆写用,不给删除用**:
/// - 覆写可恢复:写前持锁把被覆写值与待写目标存进快照,写后读回才记
///   ownership,Revoke 时写回原值;
/// - 删除不可恢复:unapply 走 [`claude_context_window_is_kaya_owned`] 的
///   硬证据口径,推断值一律保留。
fn claude_context_window_legacy_absent(home: &Path, current: &str) -> bool {
    let path = format!("env.{CLAUDE_CONTEXT_ENV_KEY}");
    kaya_core::agents::config_snapshot::load_snapshot(&home.join(".kaya"), "claude-code")
        .is_some_and(|snap| {
            matches!(snap.keys.get(&path), Some(None))
                && !snap.last_applied_values.contains_key(&path)
                && (snap.pending_values.get(&path).is_none()
                    || snap.displaced_values.get(&path).and_then(|v| v.as_str()) == Some(current))
        })
}

/// **覆写侧**所有权:硬证据之外接受「接管前缺席」的旧版推断(见
/// [`claude_context_window_legacy_absent`] 的不对称理由)。
fn claude_context_window_may_update(home: &Path, current: &str) -> bool {
    claude_context_window_is_kaya_owned(home, current)
        || claude_context_window_legacy_absent(home, current)
}

fn claude_context_window_needs_update(
    home: &Path,
    env: &serde_json::Map<String, serde_json::Value>,
    desired: Option<u64>,
) -> bool {
    let Some(desired) = desired else {
        // 未知窗口不替换用户值。仅移除有硬证据且接管前不存在的投影。
        let Some(current) = env
            .get(CLAUDE_CONTEXT_ENV_KEY)
            .and_then(|value| value.as_str())
        else {
            return false;
        };
        let path = format!("env.{CLAUDE_CONTEXT_ENV_KEY}");
        return kaya_core::agents::config_snapshot::load_snapshot(
            &home.join(".kaya"),
            "claude-code",
        )
        .is_some_and(|snapshot| {
            matches!(snapshot.keys.get(&path), Some(None))
                && !snapshot.displaced_values.contains_key(&path)
                && !snapshot.pending_values.contains_key(&path)
                && snapshot.last_applied_values.get(&path).map(String::as_str) == Some(current)
        });
    };
    let desired = desired.to_string();
    match env.get(CLAUDE_CONTEXT_ENV_KEY) {
        None => true,
        Some(serde_json::Value::String(current)) if current == &desired => false,
        Some(serde_json::Value::String(current)) => claude_context_window_may_update(home, current),
        Some(_) => false,
    }
}

/// 本轮将被「认领覆写」的盘上旧值(用于写入快照的 `displaced_values`)。
/// 只覆盖推断型认领:硬证据命中的值是 kaya 自己上一轮写的,没有用户值
/// 需要保留。即使当前值恰好等于目标值(本轮不写盘),也要留档 —— 推断
/// 认领无法区分「旧版 kaya 填缺写入」与「用户手设同值」,后续元数据变化
/// 覆写或 Revoke 都可能删除它。
fn claude_context_window_displaced_value(
    home: &Path,
    env: &serde_json::Map<String, serde_json::Value>,
) -> Option<serde_json::Value> {
    match env.get(CLAUDE_CONTEXT_ENV_KEY) {
        Some(value @ serde_json::Value::String(current))
            if !claude_context_window_is_kaya_owned(home, current)
                && claude_context_window_legacy_absent(home, current) =>
        {
            Some(value.clone())
        }
        _ => None,
    }
}

/// 旧版只写了非默认窗口、尚无应用证据，且快照证明接管前不存在该键时，
/// 允许把当前值接续为 kaya 所有；已有其它历史证据或用户原值均不认领。
pub(crate) fn claude_legacy_context_window_needs_evidence(
    home: &Path,
    args: &ModelConfigApplyArgs,
) -> bool {
    let default_alias = if args.default_alias.trim().is_empty() {
        args.model.as_str()
    } else {
        args.default_alias.as_str()
    };
    let bound_row = args
        .catalog_models
        .iter()
        .find(|row| row.alias == default_alias);
    let Some(desired) = claude_context_window_tokens(bound_row) else {
        return false;
    };
    if desired == DEFAULT_CONTEXT_WINDOW_TOKENS {
        return false;
    }
    let desired = desired.to_string();
    let Ok(obj) = read_json_object(&config_path_for("claude-code", home).unwrap()) else {
        return false;
    };
    let current = obj
        .get("env")
        .and_then(|value| value.as_object())
        .and_then(|env| env.get(CLAUDE_CONTEXT_ENV_KEY))
        .and_then(|value| value.as_str());
    if current != Some(desired.as_str()) {
        return false;
    }
    let path = format!("env.{CLAUDE_CONTEXT_ENV_KEY}");
    kaya_core::agents::config_snapshot::load_snapshot(&home.join(".kaya"), "claude-code")
        .is_some_and(|snap| {
            !snap.last_applied_values.contains_key(&path)
                && matches!(snap.keys.get(&path), Some(None))
                && snap
                    .pending_values
                    .get(&path)
                    .is_none_or(|pending| pending == &desired)
        })
}

fn record_claude_context_window_evidence(
    home: &Path,
    context_tokens: u64,
    displaced: Option<serde_json::Value>,
) -> Result<(), String> {
    kaya_core::agents::config_snapshot::record_adopted_value(
        &home.join(".kaya"),
        "claude-code",
        &format!("env.{CLAUDE_CONTEXT_ENV_KEY}"),
        &context_tokens.to_string(),
        displaced,
    )
}

/// 在 apply 前判定本轮是否有权记录上下文 ownership:实际将写入,或盘上
/// 目标值已有 kaya 写后证据。保留的用户值即使其它字段触发 apply 也不认领。
pub(crate) fn claude_context_window_apply_will_own(
    home: &Path,
    args: &ModelConfigApplyArgs,
) -> bool {
    let default_alias = if args.default_alias.trim().is_empty() {
        args.model.as_str()
    } else {
        args.default_alias.as_str()
    };
    let bound_row = args
        .catalog_models
        .iter()
        .find(|row| row.alias == default_alias);
    let Some(desired_tokens) = claude_context_window_tokens(bound_row) else {
        return false;
    };
    let desired = desired_tokens.to_string();
    let Ok(obj) = read_json_object(&config_path_for("claude-code", home).unwrap()) else {
        return false;
    };
    let empty = serde_json::Map::new();
    let env = obj
        .get("env")
        .and_then(|value| value.as_object())
        .unwrap_or(&empty);
    match env.get(CLAUDE_CONTEXT_ENV_KEY) {
        None => true,
        Some(serde_json::Value::String(current)) if current == &desired => {
            kaya_core::agents::config_snapshot::load_snapshot(&home.join(".kaya"), "claude-code")
                .and_then(|snap| {
                    snap.last_applied_values
                        .get(&format!("env.{CLAUDE_CONTEXT_ENV_KEY}"))
                        .cloned()
                })
                .as_deref()
                == Some(desired.as_str())
                || claude_legacy_context_window_needs_evidence(home, args)
        }
        Some(serde_json::Value::String(_)) => {
            claude_context_window_needs_update(home, env, Some(desired_tokens))
        }
        Some(_) => false,
    }
}

/// 从接管前的设置选择可服务的 Claude 后台模型。
pub(crate) fn claude_fast_model<'a>(
    home: &Path,
    rows: &'a [crate::agent_model_sync::CatalogProjectionRow],
) -> Option<&'a crate::agent_model_sync::CatalogProjectionRow> {
    let snapshot =
        kaya_core::agents::config_snapshot::load_snapshot(&home.join(".kaya"), "claude-code")?;
    // 仅匹配用户接管前明确指定的值。候选已经过端点、凭据、启用与模型范围闸。
    [
        "env.ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "env.ANTHROPIC_SMALL_FAST_MODEL",
    ]
    .into_iter()
    .filter_map(|key| snapshot.keys.get(key)?.as_ref()?.as_str())
    .filter(|model| !model.is_empty())
    .find_map(|configured| {
        let configured = configured.strip_suffix("[1m]").unwrap_or(configured);
        if configured.starts_with(KAYA_MODEL_ALIAS_PREFIX) {
            return rows.iter().find(|row| row.alias == configured);
        }
        // 裸 ID 不指定供应商，不能把后台任务转给另一家供应商的同名模型。
        let mut matches = rows
            .iter()
            .filter(|row| row.priority == 0 && row.upstream_model == configured);
        let matched = matches.next()?;
        matches.next().is_none().then_some(matched)
    })
}

/// 实际路由模型决定各 tier 的思考能力声明。
fn claude_thinking_env_values(
    row: Option<&crate::agent_model_sync::CatalogProjectionRow>,
    fast_row: Option<&crate::agent_model_sync::CatalogProjectionRow>,
) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for key in CLAUDE_SUPPORTED_CAPABILITY_ENV_KEYS {
        let tier = if key == "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES" {
            fast_row.or(row)
        } else {
            row
        };
        if let Some(value) = claude_supported_capabilities(tier) {
            out.insert(key.to_string(), value);
        }
    }
    out
}

/// 实际 apply 的思考配置(点分路径 → 值),供写后所有权记账复用。
pub(crate) fn claude_thinking_projection_values(
    row: Option<&crate::agent_model_sync::CatalogProjectionRow>,
    fast_row: Option<&crate::agent_model_sync::CatalogProjectionRow>,
) -> std::collections::BTreeMap<String, String> {
    let mut out: std::collections::BTreeMap<String, String> =
        claude_thinking_env_values(row, fast_row)
            .into_iter()
            .map(|(key, value)| (format!("env.{key}"), value))
            .collect();
    if let Some(effort) = claude_default_effort(row) {
        out.insert(CLAUDE_EFFORT_SETTING_KEY.to_string(), effort.to_string());
    }
    out
}

fn claude_apply(home: &Path, args: &ModelConfigApplyArgs) -> Result<Vec<String>, String> {
    let record_context_window = claude_context_window_apply_will_own(home, args);
    let path = config_path_for("claude-code", home).unwrap();
    let mut obj = read_json_object(&path)?;
    let mut warnings: Vec<String> = Vec::new();
    // 受管键面「删了能恢复」闸(2026-10-20 最终评审 I-1 同款契约):claude 的
    // 整张 form 都是**受管键**(env.* / modelPicker.* / model / effortLevel)—— 快照不可用
    // (capture 失败)、只记了「不知道」(占位快照)或用户改过值时,覆写它们
    // 就是不可恢复的数据损失(用户的 base_url / model / picker 回不来)。
    // 此时**本轮不写配置**(启动隔离文件也不写:它镜像的是网关 form),只留痕。
    if !args.managed_keys_restorable {
        warnings.push("takeover_not_restorable:claude-code".to_string());
        return Ok(warnings);
    }
    // 2026-10-19(全量目录 Task 10):默认模型别名 —— `default_alias` 是
    // sync 期望态填的绑定别名(与 `args.model` 恒相等);legacy 直连调用
    // (存量 / 测试)为空 → 回落 `args.model`,旧行为逐字不变。tier 路由值
    // 与上下文回退都由它派生,口径只有这一处。
    let default_alias = if args.default_alias.trim().is_empty() {
        args.model.clone()
    } else {
        args.default_alias.clone()
    };
    // §19(2026-10-14):显示名在函数级解析(env tier `_NAME` 与 picker 行
    // label 两处共用)—— 网关形态 = 绑定条目显示名;None(直连形态)回落
    // 默认别名,与既往 `args.model` 回落同口径(网关形态两者相等)。
    let display = args
        .model_display
        .clone()
        .unwrap_or_else(|| default_alias.clone());
    // 默认模型的上下文窗口来自全量投影。
    let bound_row = args
        .catalog_models
        .iter()
        .find(|row| row.alias == default_alias);
    let context_tokens = claude_context_window_tokens(bound_row);
    let fast_row =
        claude_fast_model(home, &args.catalog_models).filter(|row| row.alias != default_alias);
    // 推断型认领会覆写盘上旧值;先记下它,覆写前持锁落快照。
    let displaced_context = obj
        .get("env")
        .and_then(|value| value.as_object())
        .and_then(|env| claude_context_window_displaced_value(home, env));
    let default_model = claude_wire_model_with_context(
        &default_alias,
        claude_effective_context_window_tokens(home, &obj, bound_row),
    );
    let fast_model = fast_row
        .map(|row| claude_wire_model(&row.alias, Some(row)))
        .unwrap_or_else(|| default_model.clone());
    {
        let env = obj
            .entry("env".to_string())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        let env = env
            .as_object_mut()
            .ok_or("settings.json env block is not an object")?;
        env.insert(
            "ANTHROPIC_BASE_URL".into(),
            serde_json::Value::String(args.base_url.clone()),
        );
        env.insert(
            "ANTHROPIC_MODEL".into(),
            serde_json::Value::String(default_model.clone()),
        );
        // —— 第三方模型识别补齐(2026-09-09,与 codex catalog 修复同源)——
        // Claude Code 2.1.x 的模型元数据来自内置 catalog,自定义模型不在
        // 其中:picker 的 Opus/Sonnet/Haiku 档位会把 claude-* 模型名发往
        // 第三方端点(provider 404),后台小模型(标题生成等 haiku 档)
        // 同理。Haiku 与后台任务优先使用用户已配置且可用的快模型。
        for key in [
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
        ] {
            env.insert(key.into(), serde_json::Value::String(default_model.clone()));
        }
        for key in [
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_SMALL_FAST_MODEL",
        ] {
            env.insert(key.into(), serde_json::Value::String(fast_model.clone()));
        }
        for key in [
            "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
            "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
        ] {
            env.insert(key.into(), serde_json::Value::String(display.clone()));
        }
        env.insert(
            "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME".into(),
            fast_row
                .map(|row| &row.display)
                .unwrap_or(&display)
                .clone()
                .into(),
        );
        // —— 思考能力 / 档位(2026-10-24)——
        // Claude Code 靠**模型 ID 匹配已知模式**决定开不开 effort /
        // extended thinking,kaya/<slug> 别名恒 miss —— 于是模型明明支持
        // 思考,用户也只看到 on/off、没有档位。官方给了显式声明口
        // (`_SUPPORTED_CAPABILITIES`,逗号分隔的能力词表),按**我们有正向
        // 信息**的部分写(词表由 [`claude_supported_capabilities`] 与
        // `claude_picker_covers` 共用同一实现)。三档(Opus/Sonnet/Haiku)
        // 分别按实际路由模型投影。完全没有正向信息时
        // **不写**(让 claude 自己探测),并把上一次可能写过的摘掉 ——
        // 这块 form 属受管键面(上面已过可恢复性闸),删得掉也恢复得回。
        let thinking_values = claude_thinking_env_values(bound_row, fast_row);
        for key in CLAUDE_SUPPORTED_CAPABILITY_ENV_KEYS {
            match thinking_values.get(key) {
                Some(value) => {
                    env.insert(key.into(), serde_json::Value::String(value.clone()));
                }
                None => {
                    env.remove(key);
                }
            }
        }
        // 旧版把默认档写进最高优先级环境变量,导致 `/effort` 的会话选择
        // 永远被压回。受管面已完成快照,迁移时摘掉旧键;默认档改写下方
        // 顶层 effortLevel。用户 shell 自设的环境变量不由 kaya 接管。
        env.remove(CLAUDE_EFFORT_ENV_KEY);
        // 模型元数据变化时更新 kaya 自己写入的窗口值;用户手调值保留。
        if claude_context_window_needs_update(home, env, context_tokens) {
            if let Some(context_tokens) = context_tokens {
                env.insert(
                    CLAUDE_CONTEXT_ENV_KEY.into(),
                    serde_json::Value::String(context_tokens.to_string()),
                );
            } else {
                env.remove(CLAUDE_CONTEXT_ENV_KEY);
            }
        }
        if !args.api_key.trim().is_empty() {
            // AUTH_TOKEN 是第三方中转的事实标准;
            // 写入后移除可能冲突的旧 ANTHROPIC_API_KEY。
            env.insert(
                CLAUDE_CREDENTIAL_KEY.into(),
                serde_json::Value::String(args.api_key.clone()),
            );
            // 删用户自有 `ANTHROPIC_API_KEY` 的前提是「**删了能恢复**」:
            // 快照里必须存着**盘上这个值**(占位快照 keys 为空、拍摄后
            // 用户自己换了 key、v1 快照无 keys —— 三种情况删了都恢复不了)
            // —— 与 §8.6「删了恢复不了就不删」同款降级契约。不放行时
            // 保留用户字段并留痕(`claude_user_api_key_kept`),冲突面在
            // 面板上可见(用户可自行删除)。
            let current_api_key = env
                .get("ANTHROPIC_API_KEY")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            match (current_api_key, args.claude_api_key_snapshot.as_deref()) {
                // 盘上根本没这个键 → 无需删(也不该报「保留了」)。
                (None, _) => {}
                // 快照里存着同一个值 → 删了能写回 → 删。
                (Some(cur), Some(snap)) if cur == snap => {
                    env.remove("ANTHROPIC_API_KEY");
                }
                // 快照里没有 / 是别的值 → 不可恢复 → 保留 + 留痕。
                (Some(_), _) => {
                    warnings.push("claude_user_api_key_kept:claude-code".to_string());
                }
            }
        } else if args.clear_api_key {
            // 显式清 key(模型库那条条目已经没有 key 了):与上面的
            // 「保留」分支语义相反 —— 目标状态是「这份配置里不带 kaya 的
            // 第三方凭据」。**只摘 kaya 的托管凭据字段 `ANTHROPIC_AUTH_TOKEN`**
            // (2026-09-10 复审 n4):`ANTHROPIC_API_KEY` 是用户自己的字段,
            // 与 un-apply 同款处理、一律不动 —— 认它做「kaya 的 key」会在
            // 面板判 drift 后把一把 kaya 从未写过的用户密钥删掉。
            env.remove(CLAUDE_CREDENTIAL_KEY);
        }
    }
    // effortLevel 低于会话内选择;max/minimal/auto 没有合法的持久设置形态,不投影。
    match claude_default_effort(bound_row) {
        Some(effort) => {
            obj.insert(CLAUDE_EFFORT_SETTING_KEY.into(), effort.into());
        }
        None => {
            obj.remove(CLAUDE_EFFORT_SETTING_KEY);
        }
    }
    // /model picker 注册自定义模型行(user settings 档 honored;若
    // managed settings 另有 modelPicker 定义则整体优先,本行静默落空,
    // 无害)。spec §3.1(2026-10-15):picker 干净化 ——
    // `replaceBuiltInOptions` 纳入 kaya 托管键,apply 一律写 true,内置
    // lineup 隐藏后 picker 只剩 kaya 行 + Default 行;用户接管前的原值
    // 由快照(spec §4)在撤除时恢复,不在这里保留。
    let picker = obj
        .entry("modelPicker".to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let picker = picker
        .as_object_mut()
        .ok_or("settings.json modelPicker block is not an object")?;
    picker.insert(
        "replaceBuiltInOptions".to_string(),
        serde_json::Value::Bool(true),
    );
    let options = picker
        .entry("options".to_string())
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    let options = options
        .as_array_mut()
        .ok_or("settings.json modelPicker.options is not an array")?;
    // 2026-10-19(全量目录 Task 10,spec §7.1):options = **全量投影**
    // (`args.catalog_models`,按「绑定 provider → 同协议 → 适配」排好序)
    // —— 绑定模型永远第一,其余逐行写入,alias 去重(投影本身已去重,
    // 这里再兜一层:同一个 alias 只留首行 = 绑定行优先)。claude-code 的
    // picker 把自定义行**按值去重**后渲染(v2.1.299 bundle 实测),alias
    // 互不相同的行能全部活下来,picker 里可直接选全库模型、不必手输
    // alias。用户手写行(无 kaya 标记)原样保留。
    options.retain(|row| !is_kaya_picker_row(row));
    let picker_row = |model: &str, label: &str| {
        serde_json::json!({
            "model": model,
            "label": label,
            "description": format!("Custom model · {CLAUDE_PICKER_ROW_NOTE}"),
            "behavesAs": CLAUDE_BEHAVES_AS_MODEL,
        })
    };
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut kaya_rows = Vec::new();
    let default_picker_model = if args.model == default_alias {
        default_model.clone()
    } else {
        claude_wire_model(
            &args.model,
            args.catalog_models
                .iter()
                .find(|row| row.alias == args.model),
        )
    };
    // 绑定行永远第一:网关形态下它同时是投影首行;直连 / 防御形态下
    // 投影为空,它是唯一行(旧行为)。
    if seen.insert(args.model.clone()) {
        kaya_rows.push(picker_row(&default_picker_model, &display));
    }
    for row in &args.catalog_models {
        if seen.insert(row.alias.clone()) {
            kaya_rows.push(picker_row(
                &claude_wire_model(&row.alias, Some(row)),
                &row.display,
            ));
        }
    }
    for (i, row) in kaya_rows.into_iter().enumerate() {
        options.insert(i, row);
    }
    let text = serde_json::to_string_pretty(&obj).map_err(|e| format!("serialize: {e}"))?;
    // 推断型原值必须先落盘；持同一把锁直到配置写后读回与 ownership
    // 记账完成，防并发 Revoke 在两步之间消耗快照。任何留底失败都阻止覆写。
    if let (Some(displaced), Some(context_tokens), true) =
        (displaced_context, context_tokens, record_context_window)
    {
        kaya_core::agents::config_snapshot::write_with_displaced_value(
            &home.join(".kaya"),
            "claude-code",
            &format!("env.{CLAUDE_CONTEXT_ENV_KEY}"),
            displaced,
            &context_tokens.to_string(),
            || {
                write_with_backup(&path, &text)?;
                Ok(read_json_object(&path).ok().and_then(|written| {
                    (written.get("env")?.get(CLAUDE_CONTEXT_ENV_KEY)?.as_str()
                        == Some(context_tokens.to_string().as_str()))
                    .then(|| context_tokens.to_string())
                }))
            },
        )?;
    } else {
        write_with_backup(&path, &text)?;
        // launch settings 可能随后写失败；先为已经落盘并读回确认的
        // context 留下 ownership，避免默认 128K 在重试后被误认为用户显式值。
        if let Some(context_tokens) = context_tokens.filter(|_| record_context_window) {
            let context_text = context_tokens.to_string();
            let written = read_json_object(&path).ok().and_then(|written| {
                written
                    .get("env")?
                    .get(CLAUDE_CONTEXT_ENV_KEY)?
                    .as_str()
                    .map(str::to_string)
            });
            if written.as_deref() == Some(context_text.as_str())
                && record_claude_context_window_evidence(home, context_tokens, None).is_err()
            {
                warnings.push("snapshot_endpoint_record_failed:claude-code".to_string());
            }
        }
    }
    // 2026-10-19(全量目录 Task 10):`--settings` 启动隔离文件(user
    // settings 写盘成功后写,内容 = 同款 `env` + `modelPicker` + `effortLevel` —— 见
    // claude_write_launch_settings)。写失败上抛:半套配置(隔离文件还是
    // 旧端口)会让 kaya 启动的 claude 指着一个死网关,宁可判 Failed 由
    // sync 下一轮重试。
    claude_write_launch_settings(home, &obj)?;
    Ok(warnings)
}

/// claude-code 启动隔离文件路径(2026-10-19 全量目录 Task 10):claude 由
/// kaya 启动时恒带 `--settings "$HOME/.kaya/agents/claude/settings.json"`
/// (见 `catalog_builtin.toml`),`--settings` 的优先级高于 user / project /
/// local settings —— 项目级 `ANTHROPIC_BASE_URL` 顶不掉 kaya 的网关端点。
/// 路径不参与 user settings 那套 `CLAUDE_CONFIG_DIR` 解析:启动命令里写的
/// 是固定的 `$HOME/.kaya/...`(用户 shell 展开,见 catalog 注释)。
fn claude_launch_settings_path(home: &Path) -> std::path::PathBuf {
    home.join(".kaya")
        .join("agents")
        .join("claude")
        .join("settings.json")
}

/// 启动隔离文件的唯一写点:`~/.kaya/agents/claude/` 目录 0o700、
/// 文件 0o600 原子写(kaya-core 既有实现;不带 `.bak` —— kaya 自有生成物,
/// 没有「用户接管前原值」可备份)。
fn write_claude_launch_settings_value(
    home: &Path,
    value: &serde_json::Value,
) -> Result<(), String> {
    let path = claude_launch_settings_path(home);
    if let Some(parent) = path.parent() {
        kaya_core::data_root::create_dir_all_0700(parent)?;
    }
    let text = serde_json::to_string_pretty(value).map_err(|e| format!("serialize: {e}"))?;
    kaya_core::agents::config::write_atomic(&path, &text)
}

/// 写 `--settings` 启动隔离文件(2026-10-19 全量目录 Task 10,spec §7.1):
/// 内容 = 合并后的 user settings 里的 `env` + `modelPicker` + 可覆盖的
/// `effortLevel`(用户其它设置 `permissions` 等一律不复制)。网关形态下
/// env 含 kaya 网关值与保留的用户 env,modelPicker 也可能含用户原文;
/// 因而生成物按敏感配置保护,IM/远程 shell 不得读取其内容。
///
/// 该文件是 kaya 自有生成物:不参与接管快照(§4),Revoke 时复位为 `{}`
/// 而不是删除 —— `--settings` 的路径必须始终存在且合法,否则 kaya 启动的
/// claude 会话起不来(缺失 / 损坏时的 boot 兜底见
/// `ensure_claude_launch_settings`)。
///
/// 版本兼容(`--settings` 不被支持的老版本):计划口径是退回只写 user
/// settings 并记 warn `agent_launch_settings_unsupported:claude-code`,不阻塞
/// 接入 —— Task 10 不做版本探测(计划未要求),该 sentinel 目前只有文档
/// 口径(前端 `localizeAgentError` 由 Task 14 接线);当前实现恒写隔离
/// 文件,尚未真机验证老版本 CLI 遇到未知启动参数时的行为。
fn claude_write_launch_settings(
    home: &Path,
    merged_settings: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let mut body = serde_json::Map::new();
    for key in ["env", "modelPicker", CLAUDE_EFFORT_SETTING_KEY] {
        if let Some(value) = merged_settings.get(key) {
            body.insert(key.to_string(), value.clone());
        }
    }
    write_claude_launch_settings_value(home, &serde_json::Value::Object(body))
}

/// boot 兜底(2026-10-19 全量目录 Task 10):启动隔离文件必须**始终存在且
/// 是合法 JSON 对象** —— kaya 启动的 claude 恒带 `--settings <path>`,路径
/// 缺失 / 内容坏会让会话起不来。已是合法对象(含上一轮 apply 的真实内容)
/// → 原样不动,**绝不 clobber**;缺失 / 空文件 / 非对象 JSON → 写 `{}`。
/// 由 `lib.rs::setup` 在 boot 时调用;失败只记日志不阻断启动(下一轮 boot
/// 自然重试)。
pub fn ensure_claude_launch_settings(home: &Path) -> Result<(), String> {
    let path = claude_launch_settings_path(home);
    let valid_object = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|v| v.is_object());
    if valid_object {
        return Ok(());
    }
    write_claude_launch_settings_value(home, &serde_json::json!({}))
}

/// Revoke 复位启动隔离文件:内容已是 `{}` → 零写盘(幂等);**文件不存在
/// → 不创建**(沿用 un-apply「不制造新文件」的总约定 —— 存在性由 boot
/// 兜底与 apply 保证);其余 → 写 `{}`,返回是否真的写过盘(与 user
/// settings 的 `changed` 分开,调用方按「kaya 痕迹是否有任何一处被改动」
/// 合并)。
pub(crate) fn reset_claude_launch_settings(home: &Path) -> Result<bool, String> {
    let path = claude_launch_settings_path(home);
    let Some(text) = std::fs::read_to_string(&path).ok() else {
        return Ok(false);
    };
    let already_empty = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .is_some_and(|v| v.as_object().is_some_and(|o| o.is_empty()));
    if already_empty {
        return Ok(false);
    }
    write_claude_launch_settings_value(home, &serde_json::json!({}))?;
    Ok(true)
}

/// picker 行是否 kaya 写入的(凭 description 标记识别;用户手写行不带
/// 该标记,一律保留)。apply 的替换与 un-apply 的摘除共用同一判定。
fn is_kaya_picker_row(row: &serde_json::Value) -> bool {
    row.get("description")
        .and_then(|d| d.as_str())
        .is_some_and(|d| d.contains(CLAUDE_PICKER_ROW_NOTE))
}

/// §19(2026-10-14):claude-code 的第二维健康判定(与 codex
/// `codex_catalog_covers` 并列进 sync 的 `catalog_in_sync`)—— 端点值
/// 全同还不够,显示面必须与期望一致:
/// - tier `_NAME` × 3 == 期望显示名(网关形态 = 绑定条目显示名;直连形态
///   `display=None` 回落 model,与 claude_apply 的回落同口径);
/// - 2026-10-19(全量目录 Task 10,spec §7.1):`modelPicker.options` 里
///   kaya 标记行的 alias 集合必须与期望集合**完全相等** ——
///   期望 = 绑定别名 ∪ `catalog_models` 全量 alias(网关形态下绑定行本就在
///   投影内,两口径重合;直连 / 防御形态投影为空 = 只有绑定行,与 apply
///   的写入集合一一对应)。此前是「至少覆盖」(superset):库里删掉模型 /
///   摘掉端点后残留的旧 kaya 行发现不了,会永远留在 picker 里 —— 选中
///   它就是一个已死的 alias(网关 400)。精确集合让「少了」和「多了」
///   都触发重写自愈。
/// - spec §3.1 / §5.1(2026-10-15):`modelPicker.replaceBuiltInOptions`
///   必须为 `true`(托管键;老配置无该键 → 判不覆盖,下一跳 sync 重写
///   补全 —— values_in_sync 时不进 §17.4 drift 裁决,直接 apply 自愈,
///   不告警)。
///
/// 不满足 → false → sync 走 apply 重写自愈(显示面是 kaya 自有元数据,
/// 与 codex catalog 陈旧自愈同一立场;用户手写行不参与判定,不受影响)。
/// 读盘失败 / 文件缺失 → false(交给 apply 路径重写;写失败照常上报)。
///
/// 启动隔离文件由 kaya 独占：`env` / `modelPicker` 投影必须与 user
/// settings 一致；空 `{}` 或文件缺失都会在下一次 sync 重写补全一次。
pub(crate) fn claude_picker_covers(
    home: &Path,
    model: &str,
    display: Option<&str>,
    catalog_models: &[crate::agent_model_sync::CatalogProjectionRow],
) -> bool {
    let Some(path) = config_path_for("claude-code", home) else {
        return false;
    };
    let Ok(obj) = read_json_object(&path) else {
        return false;
    };
    let expected_name = display.unwrap_or(model);
    let fast_row = claude_fast_model(home, catalog_models).filter(|row| row.alias != model);
    let fast_name = fast_row
        .map(|row| row.display.as_str())
        .unwrap_or(expected_name);
    let names_ok = obj
        .get("env")
        .and_then(|v| v.as_object())
        .is_some_and(|env| {
            [
                ("ANTHROPIC_DEFAULT_OPUS_MODEL_NAME", expected_name),
                ("ANTHROPIC_DEFAULT_SONNET_MODEL_NAME", expected_name),
                ("ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME", fast_name),
            ]
            .iter()
            .all(|(key, name)| env.get(*key).and_then(|v| v.as_str()) == Some(*name))
        });
    if !names_ok {
        return false;
    }
    let replace_ok = obj
        .get("modelPicker")
        .and_then(|v| v.get("replaceBuiltInOptions"))
        .and_then(|v| v.as_bool())
        == Some(true);
    if !replace_ok {
        return false;
    }
    // 三个 capability tier 与顶层 effortLevel 必须与期望一致;旧版最高
    // 优先级环境变量必须已经迁走,否则它仍会覆盖会话内选择。
    let bound_row = catalog_models.iter().find(|r| r.alias == model);
    let expected_model = claude_wire_model_with_context(
        model,
        claude_effective_context_window_tokens(home, &obj, bound_row),
    );
    let fast_model = fast_row
        .map(|row| claude_wire_model(&row.alias, Some(row)))
        .unwrap_or_else(|| expected_model.clone());
    let routes_ok = obj
        .get("env")
        .and_then(|v| v.as_object())
        .is_some_and(|env| {
            [
                ("ANTHROPIC_MODEL", &expected_model),
                ("ANTHROPIC_DEFAULT_OPUS_MODEL", &expected_model),
                ("ANTHROPIC_DEFAULT_SONNET_MODEL", &expected_model),
                ("ANTHROPIC_DEFAULT_HAIKU_MODEL", &fast_model),
                ("ANTHROPIC_SMALL_FAST_MODEL", &fast_model),
            ]
            .iter()
            .all(|(key, model)| env.get(*key).and_then(|v| v.as_str()) == Some(model.as_str()))
        });
    if !routes_ok {
        return false;
    }
    let want_supported = claude_thinking_env_values(bound_row, fast_row);
    let thinking_ok = obj
        .get("env")
        .and_then(|v| v.as_object())
        .is_some_and(|env| {
            CLAUDE_SUPPORTED_CAPABILITY_ENV_KEYS.iter().all(|k| {
                env.get(*k).and_then(|v| v.as_str()) == want_supported.get(*k).map(String::as_str)
            }) && !env.contains_key(CLAUDE_EFFORT_ENV_KEY)
        })
        && obj.get(CLAUDE_EFFORT_SETTING_KEY).and_then(|v| v.as_str())
            == claude_default_effort(bound_row);
    if !thinking_ok {
        return false;
    }
    let context_tokens = claude_context_window_tokens(bound_row);
    let context_ok = obj
        .get("env")
        .and_then(|v| v.as_object())
        .is_some_and(|env| !claude_context_window_needs_update(home, env, context_tokens));
    if !context_ok {
        return false;
    }
    let rows: Vec<&serde_json::Value> = obj
        .get("modelPicker")
        .and_then(|v| v.get("options"))
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter(|r| is_kaya_picker_row(r)).collect())
        .unwrap_or_default();
    // 集合比较(去重:同一 alias 在盘上重复出现只是冗余,kaya 自己只写
    // 一行;重复不制造假不覆盖)。
    let mut got: Vec<&str> = rows
        .iter()
        .filter_map(|r| r.get("model").and_then(|v| v.as_str()))
        .collect();
    let mut want: Vec<String> = std::iter::once(expected_model)
        .chain(
            catalog_models
                .iter()
                .filter(|row| row.alias != model)
                .map(|row| claude_wire_model(&row.alias, Some(row))),
        )
        .collect();
    got.sort_unstable();
    got.dedup();
    want.sort_unstable();
    want.dedup();
    if got != want {
        return false;
    }

    let launch_path = claude_launch_settings_path(home);
    match std::fs::read_to_string(launch_path) {
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(serde_json::Value::Object(isolated)) => {
                isolated.get("env") == obj.get("env")
                    && isolated.get("modelPicker") == obj.get("modelPicker")
                    && isolated.get(CLAUDE_EFFORT_SETTING_KEY) == obj.get(CLAUDE_EFFORT_SETTING_KEY)
            }
            _ => false,
        },
        Err(_) => false,
    }
}

/// covers 比对的条目期望面(2026-10-20 批次一扩:display_name /
/// capabilities / max_output_size;老配置缺新字段首次判不覆盖 → 一次性
/// 重写补齐,之后稳定)。
#[derive(PartialEq, Eq)]
struct KimiWant {
    ctx: i64,
    display_name: String,
    max_output_size: i64, // 缺席 = -1
    capabilities: Vec<String>,
    /// 思考档位(2026-10-24);空 = 不写 `support_efforts`。排序后比较
    /// (写入顺序是词表定序,用户手改顺序不算漂移)。
    support_efforts: Vec<String>,
    /// 默认档;空串 = 不写 `default_effort`。
    default_effort: String,
}

/// 档位集合的归一化比较形态(排序 + 去重)—— 顺序不参与漂移判定。
fn sorted_efforts(efforts: &[String]) -> Vec<String> {
    let mut v: Vec<String> = efforts.iter().map(|e| e.trim().to_lowercase()).collect();
    v.sort();
    v.dedup();
    v
}

/// 共享模型词表只负责存储；写入原生配置前还必须过该 Agent 自己的闭集。
pub(crate) fn agent_effort_allowed(agent_id: &str, effort: &str) -> bool {
    kaya_core::agents::runtime_config::runtime_field_options(agent_id)
        .is_some_and(|options| options.thinking.contains(&effort))
}

/// kimi-code 思考档位使用运行时配置的 per-agent 闭集，不直接复用共享模型词表。
///
/// `minimal` 已由 Kimi Code 2.3.0 隔离配置与真实请求体验证，不能误删。
/// `kimi_apply` 与 [`kimi_models_covers`] 共用本过滤，避免漂移后反复重写。
// 调用方先统一 trim + lowercase，避免每个候选重复归一。
fn kimi_effort_allowed(effort: &str) -> bool {
    agent_effort_allowed("kimi-code", effort)
}

/// 投影档位 → kimi `support_efforts` 的写入形态(过滤 + 小写 + 去重,
/// **保持投影顺序** —— 库内档位按强度定序,比字母序可读)。漂移比较在
/// covers 侧统一过 `sorted_efforts`,顺序不参与判定。
fn kimi_support_efforts(efforts: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for effort in efforts {
        let e = effort.trim().to_lowercase();
        if kimi_effort_allowed(&e) && !out.contains(&e) {
            out.push(e);
        }
    }
    out
}

/// 投影默认档 → kimi `default_effort` 的写入形态(闭词表外的值 = 不写)。
fn kimi_default_effort(default: Option<&String>) -> String {
    default
        .map(|d| d.trim().to_lowercase())
        .filter(|d| kimi_effort_allowed(d))
        .unwrap_or_default()
}

/// opencode 的默认档同样只取自己的运行时闭集；未知或闭集外 = 不写。
fn opencode_default_effort(default: Option<&String>) -> Option<String> {
    let effort = default?.trim().to_lowercase();
    agent_effort_allowed("opencode", &effort).then_some(effort)
}

/// OpenCode V1 把所选 `variants` 条目直接合并到请求选项。
fn opencode_variants_json(
    row: &crate::agent_model_sync::CatalogProjectionRow,
) -> Option<serde_json::Value> {
    let mut efforts: Vec<String> = row
        .thinking_efforts
        .iter()
        .map(|effort| effort.trim().to_lowercase())
        .filter(|effort| agent_effort_allowed("opencode", effort))
        .collect();
    efforts.sort();
    efforts.dedup();
    let variants: serde_json::Map<String, serde_json::Value> = efforts
        .into_iter()
        .map(|effort| {
            (
                effort.clone(),
                serde_json::json!({"reasoningEffort": effort}),
            )
        })
        .collect();
    (!variants.is_empty()).then_some(serde_json::Value::Object(variants))
}

/// codex 的 `model_reasoning_effort` 取值(2026-10-24 review 真机复验):
/// `minimal / low / medium / high / xhigh / max / ultra`。模型库与 Codex
/// 运行时闭集均已覆盖这七档;具体模型是否可用仍由该行的有效集合决定。
///
/// 早期一轮 review 曾把 `minimal` 判为「写入会让 codex 解析配置失败、CLI
/// 起不来」并过滤;复验 Codex CLI 0.160.1 证伪:`codex --profile kaya debug
/// prompt-input` 正常,启动输出显示 `reasoning effort: minimal`,Responses
/// 请求体带 `{"reasoning":{"effort":"minimal","summary":"auto"}}`。过滤会让
/// 该档整键消失、covers 再把手写配置判漂移清除 —— 故保留。
///
/// `codex_apply` 与 [`codex_catalog_metadata_covers`] **共用本过滤**。
fn codex_effort_allowed(effort: &str) -> bool {
    agent_effort_allowed("codex", effort)
}

fn codex_default_effort(
    row: Option<&crate::agent_model_sync::CatalogProjectionRow>,
) -> Option<String> {
    let effort = row?.thinking_default.as_deref()?.trim().to_lowercase();
    codex_effort_allowed(&effort).then_some(effort)
}

/// kimi-code 的第二维健康判定(2026-10-20 最终评审 triage 2)—— 与 claude
/// 的 `claude_picker_covers` / codex 的 `codex_catalog_covers` 同构:端点值
/// 全同还不够,「模型条目面」必须与期望一致:
/// - kaya 托管条目(`provider == kaya-switch`)的**别名集合**必须与期望完全
///   相等 —— 少了 = 投影里的模型没写进去(用户看不到新模型);多了 = 库里
///   已删的模型残留,选中它就是死别名(网关 400);
/// - 每条的 `model` 必须仍是完整别名(用户手改成裸模型名 = 绕过网关);
/// - `default_model` 指向的条目必须是**绑定别名**那条(否则 kimi 启动就
///   用错模型)。
///
/// 比的是**别名**而不是条目名:条目名是 kaya 的内部形态(现形态
/// `kaya-switch/<slug>`、历史形态 `kaya-switch/main`),两者都合法,不该
/// 因为名字不同就触发重写(存量用户的配置会被无谓改写)。
/// 期望集合按 `kimi_apply` 的同一规则复算(投影为空 = 旧行为的单条
/// `args.model`),两处口径不得漂移。**投影为空那一支的期望面按 apply 的
/// 实际写入取三字段**(见函数体注释的方案 A 说明),不是「比出来的形状更
/// 完整」;两边的形状由 `kimi_empty_projection_covers_matches_apply` 钉住。
pub(crate) fn kimi_models_covers(
    home: &Path,
    model: &str,
    default_alias: &str,
    catalog_models: &[crate::agent_model_sync::CatalogProjectionRow],
) -> bool {
    let Some(path) = config_path_for("kimi-code", home) else {
        return false;
    };
    let Ok(table) = read_toml_table(&path) else {
        return false;
    };
    let prefix = format!("{KIMI_PROVIDER_NAME}/");
    // 期望:**别名 → 条目期望面**。比别名而不是条目名 —— 条目名是 kaya 的
    // 内部形态(现形态 `kaya-switch/<slug>`、历史形态 `kaya-switch/main`),
    // 两者都合法,不该因为名字不同就触发重写。期望面除上下文窗口(Minor-4)
    // 外,2026-10-20(批次一 spec §3.1/§3.2)扩到 display_name /
    // capabilities / max_output_size 三维:库里改了显示名 / 能力词表 /
    // 输出上限后 agent 配置必须跟着更新,否则 kimi 侧显示名与能力开关
    // 陈旧。老配置缺这三个字段 → 首判不覆盖 → sync 一次性重写补齐,
    // 之后稳定(不会每轮重写)。
    let mut want: std::collections::BTreeMap<String, KimiWant> = std::collections::BTreeMap::new();
    if catalog_models.is_empty() {
        // 直连 / 旧调用(投影为空)分支:期望面**照抄 `kimi_apply` 空投影
        // 分支的实际写入**(三字段,不含 display_name / capabilities)——
        // 不反过来给 apply 加字段(方案 A,2026-10-20 review Important #1):
        // 1) apply 空分支的契约是「旧行为逐字不变」,存量用户盘上
        //    `kaya-switch/main` 就是三字段形态;改 apply 会让每一个
        //    直连/旧调用用户白挨一次重写;
        // 2) 覆盖判定必须**以盘上形态为准**,反过来改 apply 会把
        //    「写出的东西」去迁就「比的东西」,掩盖真正的写-读漂移;
        // 3) 该分支拿不到投影行,没有 display_name / capabilities 的
        //    信息来源,`display_name = model` 纯属臆造。
        // 三维扩展只作用于有投影行的分支(网关形态)——那才是 kaya
        // 真正接管的路径。回归见 `kimi_empty_projection_covers_matches_apply`。
        want.insert(
            model.to_string(),
            KimiWant {
                ctx: KIMI_DEFAULT_CONTEXT,
                display_name: String::new(),
                max_output_size: -1,
                capabilities: Vec::new(),
                support_efforts: Vec::new(),
                default_effort: String::new(),
            },
        );
    } else {
        for row in catalog_models {
            want.insert(
                row.alias.clone(),
                KimiWant {
                    ctx: row.context_window.unwrap_or(KIMI_DEFAULT_CONTEXT as u64) as i64,
                    display_name: row
                        .display_name
                        .clone()
                        .unwrap_or_else(|| row.display.clone()),
                    max_output_size: row.max_output_tokens.map(|v| v as i64).unwrap_or(-1),
                    capabilities: row.capabilities.clone(),
                    support_efforts: sorted_efforts(&kimi_support_efforts(&row.thinking_efforts)),
                    default_effort: kimi_default_effort(row.thinking_default.as_ref()),
                },
            );
        }
    }
    // 实际:kaya 托管条目 = **键在 kaya 命名空间**(`kaya-switch/*`,与
    // `kimi_apply` 的接管面逐字一致:apply 清空并重写该命名空间下的
    // 全部键)且 provider 仍是 `kaya-switch`。用户自建的其它键(哪怕
    // provider 恰好写着 kaya-switch)不归 kaya 管,既不计入期望集合,
    // 也不该让判定永远不覆盖(否则 apply 修不了它 → 每轮重写)。
    let Some(models) = table.get("models").and_then(|m| m.as_table()) else {
        return false;
    };
    let mut got: std::collections::BTreeMap<String, KimiWant> = std::collections::BTreeMap::new();
    for (name, entry) in models.iter() {
        if !name.starts_with(&prefix) {
            continue; // 用户自有条目不参与判定
        }
        if entry.get("provider").and_then(|v| v.as_str()) != Some(KIMI_PROVIDER_NAME) {
            return false; // provider 被改 = 绕过网关(apply 会重写)
        }
        got.insert(
            entry
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            KimiWant {
                ctx: entry
                    .get("max_context_size")
                    .and_then(|v| v.as_integer())
                    .unwrap_or(-1),
                display_name: entry
                    .get("display_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                max_output_size: entry
                    .get("max_output_size")
                    .and_then(|v| v.as_integer())
                    .unwrap_or(-1),
                capabilities: entry
                    .get("capabilities")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
                support_efforts: sorted_efforts(
                    &entry
                        .get("support_efforts")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect::<Vec<String>>()
                        })
                        .unwrap_or_default(),
                ),
                default_effort: entry
                    .get("default_effort")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
            },
        );
    }
    if got != want {
        return false; // 少了(投影里的模型没写进去)/ 多了(库里已删的残留死别名)
    }
    // `default_model` 指向的条目必须是**绑定别名**那条(否则 kimi 启动
    // 就用错模型 —— 指向的是别的模型 / 指向不存在的条目)。
    let Some(default_key) = table.get("default_model").and_then(|v| v.as_str()) else {
        return false;
    };
    let Some(default_entry) = models.get(default_key) else {
        return false; // default_model 指向不存在的条目
    };
    let default_alias_on_disk = default_entry
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let bound = if default_alias.trim().is_empty() {
        model
    } else {
        default_alias
    };
    if want.contains_key(bound) {
        // 绑定别名在期望集合内 → default_model 必须精确指向它。
        default_alias_on_disk == bound
    } else {
        // 防御形态(绑定别名不在投影内,apply 回落首行)→ 只需落在期望
        // 集合内(指向用户自有模型 = 错)。
        want.contains_key(default_alias_on_disk)
    }
}

/// opencode `enabled_providers` 门的判定口径(写前 / 写后问的不是同一个
/// 问题,必须分开):
/// - [`OpencodeGateCheck::MustBeKaya`]:写后读回 —— 本轮确实接管了
///   (快照可用),门必须恰好是 `["kaya"]`;
/// - [`OpencodeGateCheck::MissingIsDrift`]:写前判定 —— 门**缺失**算漂移
///   (该写);门是用户自有值 = 降级未接管,不算漂移(不与用户对抗);
/// - [`OpencodeGateCheck::NotApplicable`]:门不参与判定(版本不支持 /
///   本轮未接管)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpencodeGateCheck {
    MustBeKaya,
    MissingIsDrift,
    NotApplicable,
}

/// opencode 配置里 `enabled_providers` 键是否**缺失**(读不出来时按
/// 「不缺失」处理 —— 读失败另有判定面,不在这重复报错)。
pub(crate) fn opencode_gate_absent(home: &Path) -> bool {
    let Some(path) = config_path_for("opencode", home) else {
        return false;
    };
    let Ok(obj) = read_json_object(&path) else {
        return false;
    };
    obj.get("enabled_providers").is_none()
}

/// opencode 条目的 `limit` 块(2026-10-21 review 阻塞修复,apply 与
/// covers **共用同一构造函数**,两处口径不得漂移 —— 否则 covers 误判
/// 不覆盖 → 自愈重写死循环)。窗口和输出均未知时省略整个块。OpenCode 用
/// `context: 0` 表示窗口未知，仍可读取已有的输出上限；仅输出未知时暂用 8192。
fn opencode_limit_json(
    row: &crate::agent_model_sync::CatalogProjectionRow,
) -> Option<serde_json::Value> {
    if row.context_window.is_none() && row.max_output_tokens.is_none() {
        return None;
    }
    Some(serde_json::json!({
        "context": row.context_window.unwrap_or_default(),
        "output": row.max_output_tokens.unwrap_or(OPENCODE_DEFAULT_MAX_OUTPUT_TOKENS),
    }))
}

/// opencode 的第二维健康判定(2026-10-20 最终评审 triage 2)—— 同构:
/// - `provider.kaya.models` 的**键集合**必须与期望完全相等(少 / 多都
///   判不覆盖:多出来的就是库里已删模型的残留死别名);
/// - 每条的 `id` 必须是完整别名(出站请求体取它)、`name` 必须是当前显示名
///   (显示面漂移 = picker 里挂着旧名字);
/// - 顶层 `model` 必须指向绑定别名;
/// - `enabled_providers` 门按 [`OpencodeGateCheck`] 口径判。
pub(crate) fn opencode_models_covers(
    home: &Path,
    model: &str,
    catalog_models: &[crate::agent_model_sync::CatalogProjectionRow],
    gate: OpencodeGateCheck,
) -> bool {
    let Some(path) = config_path_for("opencode", home) else {
        return false;
    };
    let Ok(obj) = read_json_object(&path) else {
        return false;
    };
    // 期望:models 键 → 条目期望面(id / name / limit / reasoningEffort / variants)。
    // 默认档与每个 variant 的 settings 都纳入比对；库里能力或默认档变化后
    // 配置必须自愈，否则 OpenCode 会沿用旧档位或失去可切换集合。
    struct OpencodeWant {
        id: Option<String>,
        name: String,
        limit: Option<serde_json::Value>,
        vision: Option<bool>,
        effort: Option<String>,
        variants: Option<serde_json::Value>,
    }
    let mut want: std::collections::BTreeMap<String, OpencodeWant> =
        std::collections::BTreeMap::new();
    let (model_key, upstream_id) = match model.strip_prefix(KAYA_MODEL_ALIAS_PREFIX) {
        Some(slug) if !slug.is_empty() => (slug.to_string(), Some(model.to_string())),
        _ => (model.to_string(), None),
    };
    let want_top_level = match &upstream_id {
        Some(_) => model.to_string(),
        None => format!("{OPENCODE_PROVIDER_ID}/{model}"),
    };
    if catalog_models.is_empty() {
        // 直连 / 旧调用:单条 = args.model(无 id 字段,沿用旧拼装)。
        want.insert(
            model_key,
            OpencodeWant {
                id: upstream_id.clone(),
                name: model.to_string(),
                limit: None,
                vision: None,
                effort: None,
                variants: None,
            },
        );
    } else {
        for row in catalog_models {
            let slug = row
                .alias
                .strip_prefix(KAYA_MODEL_ALIAS_PREFIX)
                .unwrap_or(&row.alias);
            let limit = opencode_limit_json(row);
            want.entry(slug.to_string())
                .or_insert_with(|| OpencodeWant {
                    id: Some(row.alias.clone()),
                    name: row.display.clone(),
                    limit,
                    vision: Some(row.vision_effective),
                    effort: opencode_default_effort(row.thinking_default.as_ref()),
                    variants: opencode_variants_json(row),
                });
        }
    }
    let Some(models) = obj
        .get("provider")
        .and_then(|p| p.get(OPENCODE_PROVIDER_ID))
        .and_then(|p| p.get("models"))
        .and_then(|m| m.as_object())
    else {
        return false;
    };
    if models.len() != want.len() {
        return false;
    }
    for (key, entry) in models.iter() {
        let Some(want) = want.get(key) else {
            return false; // 多出来的条目(库里已删的残留)
        };
        let got_id = entry.get("id").and_then(|v| v.as_str());
        if got_id != want.id.as_deref() {
            return false; // id 必须是完整别名(出站取它)
        }
        if entry.get("name").and_then(|v| v.as_str()) != Some(want.name.as_str()) {
            return false; // 显示名漂移
        }
        // 上下文元数据漂移(库里改了 context window / 输出上限)。
        match (&want.limit, entry.get("limit")) {
            (None, None) => {}
            (Some(expected), Some(actual)) if expected == actual => {}
            _ => return false,
        }
        if let Some(vision) = want.vision {
            let input = entry
                .pointer("/modalities/input")
                .and_then(|v| v.as_array());
            let has_modality = |name: &str| {
                input.is_some_and(|items| items.iter().any(|item| item.as_str() == Some(name)))
            };
            let attachment = entry["attachment"].as_bool().unwrap_or_default();
            if attachment != vision
                || has_modality("image") != vision
                || (vision && !has_modality("text"))
            {
                return false;
            }
        }
        // 思考默认档漂移(2026-10-24):`options.reasoningEffort` 必须与
        // 期望一致(没声明 = 键必须缺席)。
        let got_effort = entry
            .get("options")
            .and_then(|o| o.get("reasoningEffort"))
            .and_then(|v| v.as_str());
        if got_effort != want.effort.as_deref() {
            return false;
        }
        if entry.get("variants") != want.variants.as_ref() {
            return false;
        }
    }
    if obj.get("model").and_then(|v| v.as_str()) != Some(want_top_level.as_str()) {
        return false;
    }
    let gate_value = serde_json::json!([OPENCODE_PROVIDER_ID]);
    match gate {
        OpencodeGateCheck::NotApplicable => {}
        OpencodeGateCheck::MustBeKaya => {
            if obj.get("enabled_providers") != Some(&gate_value) {
                return false;
            }
        }
        OpencodeGateCheck::MissingIsDrift => {
            if obj.get("enabled_providers").is_none() {
                return false; // 门缺失 = 该写
            }
            // 门是用户自有值(降级未接管)→ 不算漂移。
        }
    }
    true
}

/// 某个受管键的**当前值**是否属于 kaya 自有形态(网关写下的值)——
/// 覆写它不丢用户值(用户自己改的值不在此列):
/// - 端点类由同步层按快照的上次写入值精确判定,本函数不认领回环地址;
/// - 模型 / 指针类(`env.ANTHROPIC_MODEL` / `model` / `default_model`):
///   `kaya/<别名>` 或 `kaya-switch/<条目>` 形态。
///
/// 为什么需要这一层:快照里存的是**接管前**的用户原值,而盘上 steady state
/// 存的是**网关自己写的值**(端点是回环、模型是别名)—— 两者天然不等。
/// 若一律要求「当前值在快照里」,端口顺延 / 端口不变的例行重写都会被
/// 误判成「不可恢复」而拒写(端点永远停在旧端口 = agent 彻底不可用)。
pub(crate) fn managed_value_is_kaya_owned(path: &str, v: &serde_json::Value) -> bool {
    let Some(s) = v.as_str() else {
        return false;
    };
    if path.ends_with("BASE_URL") {
        // 端点所有权必须由同步层与上次明确写出的值逐字比较。
        return false;
    }
    s.starts_with(KAYA_MODEL_ALIAS_PREFIX) || s.starts_with(&format!("{KIMI_PROVIDER_NAME}/"))
}

/// 某个受管键的当前值是否等于**库里的期望值**(绑定条目的端点 / 模型 id)
/// —— legacy 直连形态(2026-10-14 §20.1:盘上是「绑定条目投影成直连形态」)
/// 的值正是它:那是 kaya 按库写下的投影,覆写它不丢用户值(用户接入前的
/// 原值在更早的快照里)。
pub(crate) fn managed_value_is_library_expected(
    path: &str,
    v: &serde_json::Value,
    expected_base_url: &str,
    expected_model: &str,
) -> bool {
    let Some(s) = v.as_str() else {
        return false;
    };
    if path.ends_with("BASE_URL") {
        return s == expected_base_url;
    }
    // 模型 / 指针类:legacy 直连形态写的是**模型 id**(不是别名)。
    s == expected_model
}

/// 思考能力 / effort 与上下文窗口键的 Revoke 删除闸。
///
/// 旧 v2 快照(本特性之前的 capture)不含这些键的 `keys` 记录,core 的
/// 恢复只写回 `snap.keys` / `sections` 里有的键 —— 无条件摘除 = 用户自配
/// 的值被删且**恢复不回来**,违反「删得掉也恢复得回」契约。两条无快照
/// 捕获的路径都能触发:`Unchanged` 早退(值全同 → 不拍快照)与接管降级
/// (可恢复性闸拦下 apply,但仍会走同一 unapply)。
///
/// 只有两类所有权证据允许摘:
/// ① 快照 `keys` 里记着**同一个值** —— 摘掉后 restore 写回的就是它;或记着
///    `None`(接管前不存在)—— restore 本来就会删,现在删也是同一终局;
/// ② 当前值 == 上一轮**真实 apply + 读回通过**记下的
///    `last_applied_values`(kaya 自己写的,见 `record_applied_evidence`)。
///
/// 其余(旧快照没这个键 / 无快照 / 快照损坏)一律保留 —— 与 §8.6「删了
/// 恢复不了就不删」同款 fail-closed。
///
/// **本闸只决定「快照里没有这个键」的删除**:快照记着该键时 restore 会按
/// 快照写回(`Some(v)`)或删除(`None`),最终结果由 restore 决定 —— 与其它
/// 托管键同一契约(接管期间用户自己改过的值会被接管前原值覆盖)。
fn claude_owned_key_removable(
    path: &str,
    current: &serde_json::Value,
    snap: Option<&kaya_core::agents::config_snapshot::ConfigSnapshot>,
) -> bool {
    let Some(snap) = snap else {
        return false;
    };
    let in_snapshot = match snap.keys.get(path) {
        // 接管前明确不存在；此处沿用逐键快照契约，缺路径不等于 None。
        Some(None) => true,
        Some(Some(v)) => v == current,
        None => false,
    };
    in_snapshot
        || snap
            .last_applied_values
            .get(path)
            .is_some_and(|v| current.as_str() == Some(v.as_str()))
        || (path == "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"
            && snap.displaced_values.contains_key(path)
            && snap.pending_values.get(path).map(String::as_str) == current.as_str())
}

fn claude_owned_env_key_removable(
    key: &str,
    current: &serde_json::Value,
    snap: Option<&kaya_core::agents::config_snapshot::ConfigSnapshot>,
) -> bool {
    claude_owned_key_removable(&format!("env.{key}"), current, snap)
}

fn warn_unproven_claude_cleanup(home: &Path, reason: &'static str, count: usize) {
    // 按配置根 + 固定原因 + 键数量去重；日志只含固定 agent/reason/count。
    type WarningShapes = std::collections::BTreeSet<(std::path::PathBuf, &'static str, usize)>;
    static SEEN: std::sync::OnceLock<std::sync::Mutex<WarningShapes>> = std::sync::OnceLock::new();
    let mut seen = SEEN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let shape = (home.to_path_buf(), reason, count);
    if seen.contains(&shape) {
        return;
    }
    if kaya_core::app_log::io::append_line_in_blocking(
        &home.join(".kaya/logs"),
        "models",
        "warn",
        serde_json::json!({"agent":"claude-code", "reason":reason, "key_count":count}),
    )
    .is_ok()
    {
        if seen.len() >= 128 {
            seen.clear();
        }
        seen.insert(shape);
    }
}

/// claude-code un-apply:摘掉 kaya 写过的 env 键(见
/// `CLAUDE_MANAGED_ENV_KEYS`)、顶层 effortLevel、带 kaya 标记的 picker 行与
/// 托管键 `modelPicker.replaceBuiltInOptions`（须有自身快照或实际 marker；
/// 纯同形值保留）。用户接管前的原值由
/// Phase A 快照恢复写回（见 spec §4.3），以及顶层 `model` 里的 `kaya/`
/// 死别名(spec §4.4:picker Enter 写入,撤除后会让 claude 打已关停的
/// 网关;用户自选值保留)。空掉的 `env` /
/// `modelPicker.options` / `modelPicker` 层级一并收掉。用户自己的键(含
/// `ANTHROPIC_API_KEY`)、picker 行与其它顶层字段原样保留。配置已是干净
/// 的 → `Ok(false)` 且不写盘(不制造 .bak 噪音)。
///
/// 2026-10-19(全量目录 Task 10):`--settings` 启动隔离文件先行复位为
/// `{}`(kaya 自有生成物,**不删除** —— `--settings` 的路径必须始终存在)。
/// 这一步与 user settings 的 `changed` 无关:user settings 已干净、隔离
/// 文件却残留 kaya env 的现场(写盘顺序窗口 / 手工清配置)同样要清 ——
/// 否则 kaya 启动的 claude 仍指着一个已关停的网关。内容已是 `{}` → 零
/// 写盘;复位动作合并进返回值(返回「kaya 痕迹是否有任何一处被改动过」)。
///
/// **例外:思考能力 / effort 与上下文窗口键走所有权证据闸**(见
/// `claude_owned_key_removable`)—— 旧快照没有这些键的 `keys` 记录时,
/// core 的恢复写不回来,无条件摘除就是用户值被删且不可恢复。
fn claude_unapply(home: &Path) -> Result<bool, String> {
    let launch_reset = reset_claude_launch_settings(home)?;
    let path = config_path_for("claude-code", home).unwrap();
    if !path.exists() {
        return Ok(launch_reset);
    }
    let mut obj = read_json_object(&path)?;
    let mut changed = false;

    // Claude 的 agent_home 必须为 base HOME；CLAUDE_CONFIG_DIR 仅改变配置
    // 文件路径，不改变快照根。config_home("claude-code", base) 保证此契约。
    let mut snapshot =
        kaya_core::agents::config_snapshot::load_snapshot(&home.join(".kaya"), "claude-code");
    let has_route_marker = obj
        .get("env")
        .and_then(|v| v.as_object())
        .is_some_and(|env| {
            env.get("ANTHROPIC_AUTH_TOKEN")
                .and_then(|v| v.as_str())
                .is_some_and(|v| v.starts_with("kayagw_"))
                || env
                    .get("ANTHROPIC_MODEL")
                    .and_then(|v| v.as_str())
                    .is_some_and(|v| v.starts_with("kaya/"))
        });
    let has_route_marker = has_route_marker
        || obj
            .get("modelPicker")
            .and_then(|v| v.get("options"))
            .and_then(|v| v.as_array())
            .is_some_and(|rows| rows.iter().any(is_kaya_picker_row));
    let mut unproven_count = 0usize;
    let mut env_empty = false;
    if let Some(env) = obj.get_mut("env").and_then(|v| v.as_object_mut()) {
        let mut touched = false;
        if let (Some(current), Some(snap)) = (env.get(CLAUDE_CONTEXT_ENV_KEY), snapshot.as_mut()) {
            let path = format!("env.{CLAUDE_CONTEXT_ENV_KEY}");
            let kaya_owned = current.as_str().is_some_and(|value| {
                claude_context_window_is_kaya_owned(home, value)
                    || (snap.displaced_values.contains_key(&path)
                        && snap.pending_values.get(&path).map(String::as_str) == Some(value))
            });
            if !kaya_owned && !snap.displaced_values.contains_key(&path) {
                // displaced 交给 core 同锁比较并保存未恢复备份。
                // 用户接管后，restore 也不能用接管前快照覆盖或删除现值。
                // 推断型认领留下的 `displaced_values` 同理要撤掉 —— 否则
                // 用户后来又手调的值会被「被覆写原值」盖掉。内存快照同步
                // 摘除（后续 `claude_owned_env_key_removable` 读同一份），
                // 持久化走持锁的 `forget_snapshot_paths`，避免与并发 apply
                // 交错把 displaced 记录覆盖回去；写快照失败时 fail-closed。
                let had_protection = snap.keys.remove(&path).is_some()
                    | snap.displaced_values.remove(&path).is_some();
                if had_protection {
                    kaya_core::agents::config_snapshot::forget_snapshot_paths(
                        &home.join(".kaya"),
                        "claude-code",
                        &[path.as_str()],
                    )?;
                }
            }
        }
        for key in CLAUDE_MANAGED_ENV_KEYS {
            // 不先删 displaced：core restore 在同一 agent 锁内比较并直接恢复。
            if snapshot
                .as_ref()
                .is_some_and(|snap| snap.displaced_values.contains_key(&format!("env.{key}")))
            {
                continue;
            }
            let requires_ownership = !has_route_marker
                || CLAUDE_SUPPORTED_CAPABILITY_ENV_KEYS.contains(&key)
                || key == CLAUDE_EFFORT_ENV_KEY
                || key == CLAUDE_CONTEXT_ENV_KEY;
            if requires_ownership {
                let Some(current) = env.get(key) else {
                    continue;
                };
                if !claude_owned_env_key_removable(key, current, snapshot.as_ref()) {
                    unproven_count += 1;
                    continue;
                }
            }
            touched |= env.remove(key).is_some();
        }
        env_empty = touched && env.is_empty();
        changed |= touched;
    }
    if let Some(current) = obj.get(CLAUDE_EFFORT_SETTING_KEY) {
        if claude_owned_key_removable(CLAUDE_EFFORT_SETTING_KEY, current, snapshot.as_ref()) {
            obj.remove(CLAUDE_EFFORT_SETTING_KEY);
            changed = true;
        } else {
            unproven_count += 1;
        }
    }
    if unproven_count > 0 {
        let reason = if snapshot.is_some() {
            "no_evidence"
        } else if kaya_core::agents::config_snapshot::snapshot_path(
            &home.join(".kaya"),
            "claude-code",
        )
        .exists()
        {
            "corrupt_snapshot"
        } else {
            "missing_snapshot"
        };
        warn_unproven_claude_cleanup(home, reason, unproven_count);
    }
    if env_empty {
        obj.remove("env");
    }

    let mut picker_empty = false;
    if let Some(picker) = obj.get_mut("modelPicker").and_then(|v| v.as_object_mut()) {
        let mut picker_touched = false;
        let mut options_empty = false;
        if let Some(options) = picker.get_mut("options").and_then(|v| v.as_array_mut()) {
            let before = options.len();
            options.retain(|row| !is_kaya_picker_row(row));
            let touched = options.len() != before;
            options_empty = touched && options.is_empty();
            picker_touched |= touched;
        }
        if options_empty {
            picker.remove("options");
        }
        // 有写前快照的 flag 留给 core 同锁直接 compare-and-restore。
        // 这里先删会让失败重试与用户删键不可区分，不能消费唯一原值证据。
        // 仅无逐键快照的旧 marker 布局仍按既有纯摘除契约处理。
        if picker.get("replaceBuiltInOptions") == Some(&serde_json::Value::Bool(true))
            && !snapshot
                .as_ref()
                .is_some_and(|snap| snap.keys.contains_key("modelPicker.replaceBuiltInOptions"))
            && has_route_marker
        {
            picker_touched |= picker.remove("replaceBuiltInOptions").is_some();
        }
        changed |= picker_touched;
        picker_empty = picker_touched && picker.is_empty();
    }
    if picker_empty {
        obj.remove("modelPicker");
    }

    // spec §4.4:claude-code 在 /model picker 按 Enter 会把别名写进顶层
    // model;撤除后 env.ANTHROPIC_MODEL 已删,死别名会让 claude 打已关停
    // 的网关(残留也让 kaya_marks_cleared 恒 false,每轮 sync 冒
    // verify_failed warn)。用户自选的顶层 model 原样保留。
    if obj
        .get("model")
        .and_then(|m| m.as_str())
        .is_some_and(|m| m.starts_with(KAYA_MODEL_ALIAS_PREFIX))
    {
        obj.remove("model");
        changed = true;
    }

    if !changed {
        return Ok(launch_reset);
    }
    let text = serde_json::to_string_pretty(&obj).map_err(|e| format!("serialize: {e}"))?;
    write_with_backup(&path, &text)?;
    Ok(true)
}

// —— kimi-code ——

fn kimi_get(home: &Path) -> Result<ModelConfigStatus, String> {
    let path = config_path_for("kimi-code", home).unwrap();
    let table = read_toml_table(&path)?;
    let default_model = table.get("default_model").and_then(|v| v.as_str());
    let Some(alias) = default_model else {
        return Ok(status_from_parts("kimi-code", home, None, None, false));
    };
    let model_entry = table
        .get("models")
        .and_then(|m| m.get(alias))
        .and_then(|v| v.as_table());
    let model = model_entry
        .and_then(|m| m.get("model"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let provider_name = model_entry
        .and_then(|m| m.get("provider"))
        .and_then(|v| v.as_str());
    let provider = provider_name.and_then(|p| table.get("providers").and_then(|ps| ps.get(p)));
    let base_url = provider
        .and_then(|p| p.get("base_url"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let has_api_key = provider
        .and_then(|p| p.get("api_key"))
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty());
    Ok(status_from_parts(
        "kimi-code",
        home,
        base_url,
        model,
        has_api_key,
    ))
}

/// kimi-code apply:写 `[providers."kaya-switch"]`(loopback + 占位 token,
/// 真实 base_url / key 永不落配置)+ `[models."kaya-switch/<slug>"]` ×
/// 全量候选投影(`args.catalog_models`,spec §7.2 —— 不再只有 main 一条;
/// 直连 / 旧调用投影为空 → 回落旧行为:单条 `kaya-switch/main` = args.model)。
/// `default_model` 指向绑定模型(`default_alias` 剥 `kaya/` 前缀)。
///
/// 2026-10-19(全量目录 Task 11)删除式接管:`replace_models` 为真时删除
/// 「接管时已存在」的非 kaya 条目(`args.takeover_entries`,来自接管快照
/// sections;sync 层在 capture 后填入)—— 接管后用户新增的条目不在清单里,
/// 保留(spec §8.5);每轮 apply 都收敛快照内条目重现(spec §8.9),删除
/// 计数经 `gateway_foreign_entries_removed:<agent>:<count>` 留痕。快照
/// 不可用(`takeover_entries = None`)→ **不删任何非 kaya 条目**(§8.6
/// 防「删了恢复不了」),只写 kaya 命名空间 + warn。返回非致命警告。
fn kimi_apply(home: &Path, args: &ModelConfigApplyArgs) -> Result<Vec<String>, String> {
    let path = config_path_for("kimi-code", home).unwrap();
    let mut table = read_toml_table(&path)?;
    let mut warnings = Vec::new();

    // [providers."kaya-switch"]
    let providers = table
        .entry("providers".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let providers = providers
        .as_table_mut()
        .ok_or("config.toml providers is not a table")?;
    let mut provider = toml::Table::new();
    // openai 类型 = OpenAI 兼容 /chat/completions,覆盖 DeepSeek /
    // Moonshot / 智谱 / OpenRouter / Ollama 等主流端点。
    provider.insert("type".into(), "openai".into());
    provider.insert("base_url".into(), args.base_url.clone().into());
    if !args.api_key.trim().is_empty() {
        provider.insert("api_key".into(), args.api_key.clone().into());
    } else if !args.clear_api_key {
        // 空 key = 不改动(与 claude_apply 同约定):kaya-switch 块是整体
        // 重建的,不把已有 key 搬过来就会被静默清掉。clear_api_key 为真时
        // 恰恰相反:不搬,重建后的块没有 api_key(显式清 key)。
        if let Some(existing) = providers
            .get(KIMI_PROVIDER_NAME)
            .and_then(|p| p.get("api_key"))
            .and_then(|v| v.as_str())
        {
            provider.insert("api_key".into(), existing.into());
        }
    }
    providers.insert(KIMI_PROVIDER_NAME.into(), toml::Value::Table(provider));

    // [models."kaya-switch/<slug>"] —— 全量候选投影逐行写(先清空旧的
    // kaya-switch/* 再写,库里删掉模型 / slug 变化后残留的旧条目不留下)。
    let default_alias = if args.default_alias.trim().is_empty() {
        args.model.clone()
    } else {
        args.default_alias.clone()
    };
    let models = table
        .entry("models".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let models = models
        .as_table_mut()
        .ok_or("config.toml models is not a table")?;
    models.retain(|name, _| !name.starts_with("kaya-switch/"));
    let mut default_entry: Option<String> = None;
    if args.catalog_models.is_empty() {
        // 直连 / 旧调用(投影为空)= 旧行为逐字不变:单条 main。
        let mut model = toml::Table::new();
        model.insert("provider".into(), KIMI_PROVIDER_NAME.into());
        model.insert("model".into(), args.model.clone().into());
        model.insert("max_context_size".into(), KIMI_DEFAULT_CONTEXT.into());
        models.insert(KIMI_MODEL_ALIAS.into(), toml::Value::Table(model));
        default_entry = Some(KIMI_MODEL_ALIAS.to_string());
    } else {
        // 绑定模型永远第一(投影排序已保证);条目名去重 —— 同 slug 只留
        // 首行(绑定行优先)。缺省上下文回落共享常量(spec §6)。
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut first_entry: Option<String> = None;
        for row in &args.catalog_models {
            let slug = row
                .alias
                .strip_prefix(KAYA_MODEL_ALIAS_PREFIX)
                .unwrap_or(&row.alias);
            let name = format!("kaya-switch/{slug}");
            if !seen.insert(name.clone()) {
                continue;
            }
            if first_entry.is_none() {
                first_entry = Some(name.clone());
            }
            if row.alias == default_alias {
                default_entry = Some(name.clone());
            }
            let mut model = toml::Table::new();
            model.insert("provider".into(), KIMI_PROVIDER_NAME.into());
            model.insert("model".into(), row.alias.clone().into());
            model.insert(
                "max_context_size".into(),
                (row.context_window.unwrap_or(KIMI_DEFAULT_CONTEXT as u64) as i64).into(),
            );
            // 2026-10-20(批次一 spec §3.1):显示名 / 输出上限 / 能力词表。
            // display_name 是 kimi-code 官方 UI 展示字段;缺省回落「Provider (model)」。
            model.insert(
                "display_name".into(),
                row.display_name
                    .clone()
                    .unwrap_or_else(|| row.display.clone())
                    .into(),
            );
            if let Some(max_out) = row.max_output_tokens {
                model.insert("max_output_size".into(), (max_out as i64).into());
            }
            model.insert(
                "capabilities".into(),
                toml::Value::Array(
                    row.capabilities
                        .iter()
                        .map(|c| toml::Value::String(c.clone()))
                        .collect(),
                ),
            );
            // 思考档位(2026-10-24):kimi 的 `support_efforts` /
            // `default_effort`。只有正向信息才写 —— 空表 = 未知,不写键
            // 即由 kimi 自己按模型名探测 / 全局 `[thinking]` 配置解析
            // (未知 ≠ 不支持)。档位取 Kimi 自己的运行时闭集(`minimal` 在内,
            // `ultra` 不在;真机复验见 `kimi_effort_allowed`),covers 同一过滤。
            let support_efforts = kimi_support_efforts(&row.thinking_efforts);
            if !support_efforts.is_empty() {
                model.insert(
                    "support_efforts".into(),
                    toml::Value::Array(
                        support_efforts
                            .into_iter()
                            .map(toml::Value::String)
                            .collect(),
                    ),
                );
            }
            let default_effort = kimi_default_effort(row.thinking_default.as_ref());
            if !default_effort.is_empty() {
                model.insert("default_effort".into(), default_effort.into());
            }
            models.insert(name, toml::Value::Table(model));
        }
        // 防御:绑定行缺席投影(不应发生 —— 网关形态以绑定行可服务为前提)
        // → 回落投影首行,default_model 不得指向不存在的条目。
        if default_entry.is_none() {
            default_entry = first_entry;
        }
    }

    // default_model = "kaya-switch/<bound-slug>"(legacy 回落 main)。
    // `default_model` 是**受管键**(用户的模型指针):受管键面不可恢复时
    // **不覆写**(用户的原指针留着),否则指针会指向被删除的条目。
    if args.managed_keys_restorable {
        table.insert(
            "default_model".into(),
            toml::Value::String(default_entry.unwrap_or_else(|| KIMI_MODEL_ALIAS.into())),
        );
    } else {
        warnings.push("takeover_not_restorable:kimi-code".to_string());
    }

    // 删除式接管(spec §8.5 / §8.9 / §8.6 降级)—— 见函数头。
    if args.replace_models && args.managed_keys_restorable {
        match &args.takeover_entries {
            Some(entries) => {
                let removed = kimi_takeover_foreign_entries(&mut table, entries);
                if removed > 0 {
                    warnings.push(format!(
                        "gateway_foreign_entries_removed:kimi-code:{removed}"
                    ));
                }
            }
            None => warnings.push("kimi_takeover_no_snapshot:kimi-code".to_string()),
        }
    }

    let text = toml::to_string_pretty(&table).map_err(|e| format!("serialize: {e}"))?;
    write_with_backup(&path, &text)?;
    Ok(warnings)
}

/// 删除式接管(spec §8.5):从 `providers` / `models` 两表删除「接管时已
/// 存在」的非 kaya 条目(条目名来自接管快照 sections —— capture 时已剥离
/// kaya 命名空间条目,清单里不会出现 kaya-switch,误删无门)。接管后用户
/// 新增的条目不在清单里,调用方(sync)按 §8.9 每轮收敛。返回删除总数。
fn kimi_takeover_foreign_entries(table: &mut toml::Table, entries: &TakeoverEntries) -> usize {
    let mut removed = 0;
    if let Some(providers) = table.get_mut("providers").and_then(|v| v.as_table_mut()) {
        for name in &entries.providers {
            removed += providers.remove(name).is_some() as usize;
        }
    }
    if let Some(models) = table.get_mut("models").and_then(|v| v.as_table_mut()) {
        for name in &entries.models {
            removed += models.remove(name).is_some() as usize;
        }
    }
    removed
}

/// kimi-code un-apply:删 `[providers."kaya-switch"]` 与 `models` 下**全部**
/// `kaya-switch/*` 条目(2026-10-19 全量目录 Task 11:apply 侧写全量候选,
/// 每条目一个 `kaya-switch/<slug>` 键,旧实现只摘固定 main 一条会残留);
/// `default_model` **仅当**指向 `kaya-switch/` 前缀别名(= kaya 选的值)时
/// 删除 —— 用户自己的默认模型是用户的选择,不动;空掉的 `providers` /
/// `models` 表一并收掉。其它 provider / model / 用户键原样保留。已是干净
/// 配置 → `Ok(false)` 且不写盘。
///
/// 合并恢复不在本函数里:快照在 kaya root(`~/.kaya/`),而本函数只拿得到
/// agent home(KIMI_CODE_HOME 覆盖时两者不同);恢复由壳层 generic
/// `restore_after_unapply`(core `restore_snapshot_merged`,§8.5 只补缺失、
/// 当前优先 + kept_current 留痕)在 unapply 之后调用 —— 顺序即「先摘 kaya
/// 命名空间,再合并恢复」,恢复的条目无被误摘风险。
fn kimi_unapply(home: &Path) -> Result<bool, String> {
    let path = config_path_for("kimi-code", home).unwrap();
    if !path.exists() {
        return Ok(false);
    }
    let mut table = read_toml_table(&path)?;
    let mut changed = false;

    let mut providers_empty = false;
    if let Some(providers) = table.get_mut("providers").and_then(|v| v.as_table_mut()) {
        let removed = providers.remove(KIMI_PROVIDER_NAME).is_some();
        providers_empty = removed && providers.is_empty();
        changed |= removed;
    }
    if providers_empty {
        table.remove("providers");
    }

    let mut models_empty = false;
    if let Some(models) = table.get_mut("models").and_then(|v| v.as_table_mut()) {
        let before = models.len();
        models.retain(|name, _| !name.starts_with("kaya-switch/"));
        models_empty = models.is_empty() && before > 0;
        changed |= models.len() != before;
    }
    if models_empty {
        table.remove("models");
    }

    if table
        .get("default_model")
        .and_then(|v| v.as_str())
        .is_some_and(|m| m.starts_with("kaya-switch/"))
    {
        table.remove("default_model");
        changed = true;
    }

    if !changed {
        return Ok(false);
    }
    let text = toml::to_string_pretty(&table).map_err(|e| format!("serialize: {e}"))?;
    write_with_backup(&path, &text)?;
    Ok(true)
}

// —— opencode ——

fn opencode_get(home: &Path) -> Result<ModelConfigStatus, String> {
    let path = config_path_for("opencode", home).unwrap();
    let obj = read_json_object(&path)?;
    // model 形如 "provider_id/model_id"
    let model_field = obj
        .get("model")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let Some(model_field) = model_field else {
        return Ok(status_from_parts("opencode", home, None, None, false));
    };
    let (provider_id, model_id) = match model_field.split_once('/') {
        Some((p, m)) => (p.to_string(), m.to_string()),
        None => (model_field.clone(), String::new()),
    };
    let provider = obj
        .get("provider")
        .and_then(|p| p.get(&provider_id))
        .cloned();
    let base_url = provider
        .as_ref()
        .and_then(|p| p.get("options"))
        .and_then(|o| o.get("baseURL"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let has_api_key = provider
        .as_ref()
        .and_then(|p| p.get("options"))
        .and_then(|o| o.get("apiKey"))
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty());
    // 2026-10-15(Task 9):models 条目的 `id` 字段是 opencode 的上游模型
    // 覆写(请求体 model 取 `id` 而非键)——kaya 网关形态下键是剥前缀的
    // slug、`id` 才是 `kaya/<slug>` 别名本体,读回要解析 `id` 才能与
    // args.model 对齐;无 `id`(直连形态 / 用户自有条目)回退键本身。
    let model = if model_id.is_empty() {
        None
    } else {
        Some(
            provider
                .as_ref()
                .and_then(|p| p.get("models"))
                .and_then(|m| m.get(&model_id))
                .and_then(|entry| entry.get("id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or(model_id),
        )
    };
    Ok(status_from_parts(
        "opencode",
        home,
        base_url,
        model,
        has_api_key,
    ))
}

fn opencode_apply(home: &Path, args: &ModelConfigApplyArgs) -> Result<Vec<String>, String> {
    let path = config_path_for("opencode", home).unwrap();
    let mut obj = read_json_object(&path)?;
    let mut warnings = Vec::new();

    // provider.kaya = { npm, name, options{baseURL, apiKey}, models{...} }
    let provider_root = obj
        .entry("provider".to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let provider_root = provider_root
        .as_object_mut()
        .ok_or("opencode.json provider is not an object")?;
    let mut provider = serde_json::Map::new();
    provider.insert(
        "npm".into(),
        serde_json::Value::String("@ai-sdk/openai-compatible".into()),
    );
    provider.insert(
        "name".into(),
        serde_json::Value::String(OPENCODE_PROVIDER_ID.into()),
    );
    let mut options = serde_json::Map::new();
    options.insert(
        "baseURL".into(),
        serde_json::Value::String(args.base_url.clone()),
    );
    if !args.api_key.trim().is_empty() {
        options.insert(
            "apiKey".into(),
            serde_json::Value::String(args.api_key.clone()),
        );
    } else if !args.clear_api_key {
        // 空 key = 不改动(与 claude_apply 同约定):provider.kaya 块是整体
        // 重建的,不把已有 options.apiKey 搬过来就会被静默清掉。
        // clear_api_key 为真时不搬 —— 重建后的块不带任何 key。
        if let Some(existing) = provider_root
            .get(OPENCODE_PROVIDER_ID)
            .and_then(|p| p.get("options"))
            .and_then(|o| o.get("apiKey"))
            .and_then(|v| v.as_str())
        {
            options.insert(
                "apiKey".into(),
                serde_json::Value::String(existing.to_string()),
            );
        }
    }
    provider.insert("options".into(), serde_json::Value::Object(options));
    // 2026-10-15(Task 9):args.model 是 `kaya/<slug>` 自描述别名。
    // opencode 的模型引用格式是 `<provider_id>/<model_id>`(按**首个**
    // `/` 切分,model_id 本身可含 `/`,官方文档 model_id = provider.models
    // 的键)——旧拼装 `"kaya/" + alias` 产出 `kaya/kaya/<slug>` 双前缀
    // (功能上自洽但冗余,别名切 slug 后这串内部形态会直接露出给用户)。
    // 改为:顶层 model 写 alias 本体(= provider `kaya` + model_id
    // `<slug>`),models 键用剥掉 `kaya/` 前缀的 slug,条目另带
    // `id = alias` —— opencode 出站请求体的 model 取条目 `id`(缺省回退
    // 键),网关收到的仍是完整别名,路由契约不变。alias 不带 `kaya/` 前缀
    // 时(直连形态的旧调用路径)保持旧拼装:键 = alias、顶层
    // `"kaya/" + alias`、不写 `id`。
    let (model_key, upstream_id) =
        match args.model.strip_prefix(&format!("{OPENCODE_PROVIDER_ID}/")) {
            Some(slug) if !slug.is_empty() => (slug.to_string(), Some(args.model.clone())),
            _ => (args.model.clone(), None),
        };
    // 2026-10-19(全量目录 Task 12):provider.kaya.models 写**全量候选投影**
    // (`args.catalog_models`,绑定模型置顶;spec §7.3)—— 每个候选一个
    // picker 条目:键 = 剥 `kaya/` 前缀的 slug,`id` = 完整别名(opencode
    // 出站请求体 model 取 `id`),`name` = 显示名。窗口、输出限制和图片能力按
    // 可服务切片的有效元数据写入。投影为空保持旧行为(单条 = args.model)。
    let mut models = serde_json::Map::new();
    if args.catalog_models.is_empty() {
        let mut model_entry = serde_json::Map::new();
        model_entry.insert("name".into(), serde_json::Value::String(args.model.clone()));
        if let Some(id) = &upstream_id {
            model_entry.insert("id".into(), serde_json::Value::String(id.clone()));
        }
        models.insert(model_key, serde_json::Value::Object(model_entry));
    } else {
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for row in &args.catalog_models {
            let slug = row
                .alias
                .strip_prefix(KAYA_MODEL_ALIAS_PREFIX)
                .unwrap_or(&row.alias);
            if !seen.insert(slug.to_string()) {
                continue;
            }
            let mut entry = serde_json::Map::new();
            entry.insert("id".into(), row.alias.clone().into());
            entry.insert("name".into(), row.display.clone().into());
            if let Some(limit) = opencode_limit_json(row) {
                entry.insert("limit".into(), limit);
            }
            if row.vision_effective {
                entry.insert("attachment".into(), true.into());
                entry.insert(
                    "modalities".into(),
                    serde_json::json!({"input": ["text", "image"]}),
                );
            }
            // 默认档保留 options.reasoningEffort；所选档位以同名选项覆盖它。
            // 未声明 / 闭集外都不猜档，也不让共享词表扩大原生面。
            if let Some(effort) = opencode_default_effort(row.thinking_default.as_ref()) {
                let mut options = serde_json::Map::new();
                options.insert("reasoningEffort".into(), effort.into());
                entry.insert("options".into(), serde_json::Value::Object(options));
            }
            if let Some(variants) = opencode_variants_json(row) {
                entry.insert("variants".into(), variants);
            }
            models.insert(slug.to_string(), serde_json::Value::Object(entry));
        }
    }
    provider.insert("models".into(), serde_json::Value::Object(models));
    provider_root.insert(
        OPENCODE_PROVIDER_ID.into(),
        serde_json::Value::Object(provider),
    );

    // 顶层 model:网关形态 = alias 本体(单前缀);直连形态 = 旧拼装。
    // `model` 是**受管键**(用户的模型指针):受管键面不可恢复时**不覆写**
    // (指针会指向被移除的 provider 块)。
    let top_level = match &upstream_id {
        Some(_) => args.model.clone(),
        None => format!("{OPENCODE_PROVIDER_ID}/{}", args.model),
    };
    if args.managed_keys_restorable {
        obj.insert("model".into(), serde_json::Value::String(top_level));
    } else {
        warnings.push("takeover_not_restorable:opencode".to_string());
    }

    // ── 严格接管(spec §8.5 / §8.9 + §7.3 版本门,2026-10-19 Task 12)──
    if args.replace_models && args.managed_keys_restorable {
        if args.enabled_providers_supported {
            // 版本门主路径:顶层 `enabled_providers = ["kaya"]` 是官方白名单
            // —— 其它 provider(含 models.dev 内置)不进 /model,**不删**用户
            // 配置,比 Kimi 的删除式更温和且可逆;Revoke 经快照恢复原值 /
            // 删键(接管前不存在时)。覆写用户原值必须先有可用快照(决策 3:
            // 无快照覆写 = 删了恢复不了)。
            let gate = serde_json::json!([OPENCODE_PROVIDER_ID]);
            match obj.get("enabled_providers") {
                // 原本不存在:写上即可,Revoke 删键即恢复原状。
                None => {
                    obj.insert("enabled_providers".into(), gate);
                }
                // 已是 kaya 门形态(重复收敛):无需动作。
                Some(cur) if cur == &gate => {}
                // 覆写用户原值:快照可用(Taken / Reused / Upgraded 后 sync
                // 层必已填 takeover_entries)才敢写。
                // 门是**接管期由 kaya 托管的键**(spec §7.3):接管期间用户
                // 把它改回去,下一次 apply 仍会写回 `["kaya"]` —— 这是
                // 严格接管的既定语义,但必须**留痕**(2026-10-20 Minor-5:
                // 用户观感是「改回去又自己变回去」,不说清楚就成了无声明
                // 的行为);快照保证原值可恢复。
                Some(_) if args.takeover_entries.is_some() => {
                    obj.insert("enabled_providers".into(), gate);
                    warnings.push("opencode_gate_overwritten:opencode".to_string());
                }
                Some(_) => warnings.push("opencode_takeover_no_snapshot:opencode".into()),
            }
        } else {
            // 版本不支持 `enabled_providers` 的回退(spec §7.3,2026-10-19 预检
            // 裁决保留分支):与 Kimi 同款删除式接管 —— 只移除「接管时已存在」
            // (= 在接管快照 sections 里)的其它 provider 块,接管后用户新增的
            // 不在清单里,保留(spec §8.5);每轮 apply 收敛快照内条目重现
            // (§8.9),移除计数 warn。快照不可用 → 一块都不移除,只写 kaya
            // 命名空间 + warn(决策 3)。本路径不写门(旧版本反正不认)。
            match &args.takeover_entries {
                Some(entries) => {
                    let mut removed = 0;
                    if let Some(root) = obj.get_mut("provider").and_then(|v| v.as_object_mut()) {
                        for name in &entries.providers {
                            // 防御:capture 时已剥 kaya 命名空间,清单里不
                            // 该有 kaya;万一有,绝不对它下手。
                            if name == OPENCODE_PROVIDER_ID {
                                continue;
                            }
                            removed += root.remove(name).is_some() as usize;
                        }
                    }
                    if removed > 0 {
                        warnings.push(format!(
                            "gateway_foreign_entries_removed:opencode:{removed}"
                        ));
                    }
                }
                None => warnings.push("opencode_takeover_no_snapshot:opencode".into()),
            }
        }
    }

    let text = serde_json::to_string_pretty(&serde_json::Value::Object(obj))
        .map_err(|e| format!("serialize: {e}"))?;
    write_with_backup(&path, &text)?;
    Ok(warnings)
}

/// opencode un-apply:删 `provider.kaya`;顶层 `model` **仅当**以 `"kaya/"`
/// 开头(即指向 kaya provider)时删除 —— 指向用户自己 provider 的顶层
/// model 不动;空掉的 `provider` 表收掉。其它 provider / 用户键原样保留。
/// 已是干净配置 → `Ok(false)` 且不写盘。
///
/// 2026-10-19(全量目录 Task 12)`enabled_providers` 门显式恢复(决策 1):
/// core `merge_section_entries` 对**数组节**是整体当前优先、不逐元素补回
/// (Task 14 留痕语义)—— generic 节合并永不恢复本键,必须由本函数读快照
/// 原值显式写回 / 删键(接管前不存在,快照记 None)。快照不存在 / v1 无
/// sections(无从得知原值)→ 只摘除 kaya 门形态:provider `kaya` 只由
/// kaya 创建,用户接管前不可能恰好持有 `enabled_providers = ["kaya"]`。
/// opencode 无 KIMI_CODE_HOME 式覆盖(config.rs `agent_home` 恒 = 用户
/// home),kaya root = `home/.kaya` 安全可达;快照写入是 tmp+rename 原子
/// 写,这里的 plain read 只会拿到旧或新的一份完整快照。
fn opencode_unapply(home: &Path) -> Result<bool, String> {
    let path = config_path_for("opencode", home).unwrap();
    if !path.exists() {
        return Ok(false);
    }
    let mut obj = read_json_object(&path)?;
    let mut changed = false;

    let mut provider_empty = false;
    if let Some(root) = obj.get_mut("provider").and_then(|v| v.as_object_mut()) {
        let removed = root.remove(OPENCODE_PROVIDER_ID).is_some();
        provider_empty = removed && root.is_empty();
        changed |= removed;
    }
    if provider_empty {
        obj.remove("provider");
    }

    if obj
        .get("model")
        .and_then(|v| v.as_str())
        .is_some_and(|m| m.starts_with(&format!("{OPENCODE_PROVIDER_ID}/")))
    {
        obj.remove("model");
        changed = true;
    }

    // enabled_providers 门恢复:快照原值写回 / 原不存在删键(见函数头)。
    let gate = serde_json::json!([OPENCODE_PROVIDER_ID]);
    let snap = kaya_core::agents::config_snapshot::load_snapshot(&home.join(".kaya"), "opencode");
    match snap
        .as_ref()
        .and_then(|s| s.sections.get("enabled_providers"))
    {
        Some(Some(orig)) => {
            if obj.get("enabled_providers") != Some(orig) {
                obj.insert("enabled_providers".into(), orig.clone());
                changed = true;
            }
        }
        Some(None) => {
            if obj.remove("enabled_providers").is_some() {
                changed = true;
            }
        }
        // 无快照 / v1 无 sections:只摘 kaya 写的门形态,用户自有值不碰。
        None => {
            if obj.get("enabled_providers") == Some(&gate) {
                obj.remove("enabled_providers");
                changed = true;
            }
        }
    }

    if !changed {
        return Ok(false);
    }
    let text = serde_json::to_string_pretty(&serde_json::Value::Object(obj))
        .map_err(|e| format!("serialize: {e}"))?;
    write_with_backup(&path, &text)?;
    Ok(true)
}

// —— codex ——

/// provider 块的 base_url 与「是否已配 key」。bearer 与 env_key(官方
/// 推荐机制,用户可能手改 kaya 块用它)任一存在即视为已配 key ——
/// 否则手改 env_key 的用户会看到「未配置」。
fn codex_provider_status(table: &toml::Table, provider_id: &str) -> (Option<String>, bool) {
    let provider = table
        .get("model_providers")
        .and_then(|ps| ps.get(provider_id));
    let base_url = provider
        .and_then(|p| p.get("base_url"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let has_api_key = provider.is_some_and(|p| {
        [CODEX_BEARER_FIELD, "env_key"].iter().any(|k| {
            p.get(*k)
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty())
        })
    });
    (base_url, has_api_key)
}

fn codex_get(home: &Path) -> Result<ModelConfigStatus, String> {
    // 2026-09-09 方案 B:优先读 profile 文件(`codex --profile kaya`
    // 选取,kaya 的 codex 配置自包含于此);无 profile 指针时回退旧版
    // 布局(此前 kaya 直接写顶层 config.toml,重新 apply 即迁移)。
    let profile_path = config_path_for("codex", home).unwrap();
    let profile = read_toml_table(&profile_path)?;
    if let Some(provider_id) = profile.get("model_provider").and_then(|v| v.as_str()) {
        let (base_url, has_api_key) = codex_provider_status(&profile, provider_id);
        let model = profile
            .get("model")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let form = config_form(base_url.as_deref(), model.as_deref());
        return Ok(ModelConfigStatus {
            supported: true,
            base_url,
            model,
            has_api_key,
            config_path: Some(profile_path.display().to_string()),
            entry_id: None,
            model_id: None,
            entry_key_present: None,
            form,
            via_gateway: None,
            drift_conflict: false,
        });
    }
    let legacy_path = home.join(CODEX_BASE_CONFIG_FILE);
    let table = read_toml_table(&legacy_path)?;
    // 顶层 model_provider 缺省 = 官方登录/默认 openai,回空状态。
    let Some(provider_id) = table.get("model_provider").and_then(|v| v.as_str()) else {
        return Ok(status_from_parts("codex", home, None, None, false));
    };
    let (base_url, has_api_key) = codex_provider_status(&table, provider_id);
    let model = table
        .get("model")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let form = config_form(base_url.as_deref(), model.as_deref());
    Ok(ModelConfigStatus {
        supported: true,
        base_url,
        model,
        has_api_key,
        config_path: Some(legacy_path.display().to_string()),
        entry_id: None,
        model_id: None,
        entry_key_present: None,
        form,
        via_gateway: None,
        drift_conflict: false,
    })
}

/// codex 专用的 catalog 健康判定(2026-09-12):profile 里的
/// `model_catalog_json` 指针存在时,catalog 文件必须可读且含目标模型 slug;
/// 否则视为「配置值已同步、元数据没同步」的 drift,让 sync 重写一次
/// (2026-09-12 之前生成的陈旧 catalog 靠它自愈 —— 否则值全同走 Unchanged,
/// codex 永远报 `Model metadata not found`)。
///
/// **无指针分支(2026-10-06 修订)**:此前无条件 true(从未生成成功不强制
/// 重试),但「先绑模型、后装 codex」的场景因此永不自愈 —— 装好 codex 后
/// 每次 sync 仍判 Unchanged,catalog 永远缺,且面板「使用」按钮在无 drift
/// 时禁用,用户没有可发现的恢复路径。现在:无指针 **且 codex 二进制当前能
/// detect 到** → 判 drift,让 sync 重写一次把 catalog 生成出来;codex 仍
/// 缺席时维持 true,避免每次同步反复重写 + 反复告警。detect 结果经参数
/// 注入(`codex_detected`),测试与真实 PATH 解耦。
///
/// 已知边界(2026-10-07 review R3,刻意接受):codex 在场但 catalog **持久**
/// 生成失败(老版本无 `debug models --bundled` / donor 缺失 / 目录不可写)
/// 时,指针永远写不进,此后每次 sync(开面板 / upsert / bind 触发)都会
/// 重写一次 profile + 落一条 warn。sync 只由用户动作驱动、非热循环,代价
/// 有界;而这正是「用户修好环境后下一次操作即自愈」所需的 retry 语义,
/// 不设节流。若未来要降噪,可在 profile 里记「已为 codex 版本 X 尝试过」
/// 标记,二进制版本变化前跳过再 drift。
/// §18.7(2026-10-14):`extra_slugs` = 期望的扩列 alias slug 清单(网关
/// 形态下模型库其余同族条目的别名,2026-10-15 Task 3 起 `kaya/<slug>`
/// 形态)。网关投影要求生成物的 slug 集合精确相等，模型停用或切到仅绑定
/// 模式也会触发更新。旧调用和用户自有目录只要求覆盖目标模型与扩列别名。
pub(crate) fn codex_catalog_covers(home: &Path, model: &str, extra_slugs: &[String]) -> bool {
    codex_catalog_covers_with(home, model, extra_slugs, &|| codex_binary().is_some())
}

/// 探测 codex 二进制(2026-10-07 review minor 抽出共享):识别名走 catalog
/// 的 effective_commands(builtin ∪ aliases ∪ overrides)—— 改名/包
/// wrapper 的 codex 也在场,否则改名用户吃不到无指针分支的「后装 codex」
/// 自愈,且 apply 会误报 no_binary 警告。`codex_apply` 与
/// `codex_catalog_covers` 共用同一判定,两侧结论不再分叉。
fn codex_binary() -> Option<std::path::PathBuf> {
    let path = kaya_core::agents::detect::augmented_path();
    let catalog = kaya_core::agents::catalog::load_catalog();
    match catalog.agents.iter().find(|a| a.id == "codex") {
        Some(entry) => entry
            .effective_commands()
            .iter()
            .find_map(|c| kaya_core::agents::detect::find_on_path_in(c, &path)),
        // 内置 catalog 编译期数据必含 codex;防御性回退字面名。
        None => kaya_core::agents::detect::find_on_path_in("codex", &path),
    }
}

fn codex_catalog_covers_with(
    home: &Path,
    model: &str,
    extra_slugs: &[String],
    codex_detected: &dyn Fn() -> bool,
) -> bool {
    let Ok(profile) = read_toml_table(&config_path_for("codex", home).unwrap()) else {
        return true;
    };
    let Some(pointer) = profile.get("model_catalog_json").and_then(|v| v.as_str()) else {
        return !codex_detected();
    };
    std::fs::read_to_string(pointer)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .is_some_and(|catalog| {
            let entries = catalog_json_models(&catalog);
            let slugs: std::collections::HashSet<&str> = entries
                .iter()
                .filter_map(|m| m.get("slug").and_then(|s| s.as_str()))
                .collect();
            let expected: std::collections::HashSet<&str> = std::iter::once(model)
                .chain(extra_slugs.iter().map(String::as_str))
                .collect();
            if !extra_slugs.is_empty() && Path::new(pointer) == home.join(CODEX_CATALOG_FILE) {
                entries.len() == expected.len() && slugs == expected
            } else {
                expected.is_subset(&slugs)
            }
        })
}

/// slug 集合不变时,模型元数据的编辑也必须触发 catalog 自愈。
/// 缺二进制时暂不检查元数据;slug/pointer 完整性仍由 codex_catalog_covers 裁决。
pub(crate) fn codex_catalog_metadata_covers(
    home: &Path,
    rows: &[crate::agent_model_sync::CatalogProjectionRow],
) -> bool {
    codex_catalog_metadata_covers_with(home, rows, &|| codex_binary().is_some())
}

/// 判定给定 codex TOML 配置中是否不存在 kaya 托管的 `model_catalog_json` 指针。
/// 文件不存在时无指针返回 `true`；解析或读取失败则 fail-closed 返回 `false`。
pub(crate) fn codex_kaya_catalog_pointer_absent(path: &Path) -> bool {
    let Ok(table) = read_toml_table(path) else {
        return false;
    };
    !table
        .get("model_catalog_json")
        .and_then(|v| v.as_str())
        .is_some_and(|p| p.ends_with(CODEX_CATALOG_FILE))
}

fn codex_profile_effort_matches(
    profile: &toml::Table,
    rows: &[crate::agent_model_sync::CatalogProjectionRow],
) -> bool {
    let bound_effort = profile
        .get("model")
        .and_then(|v| v.as_str())
        .and_then(|m| rows.iter().find(|r| r.alias == m))
        .and_then(|r| codex_default_effort(Some(r)));
    profile.get(CODEX_EFFORT_KEY).and_then(|v| v.as_str()) == bound_effort.as_deref()
}

/// 仅校验 profile 顶层 `model_reasoning_effort` 是否与绑定行一致，不依赖外部
/// `codex` 二进制生成 catalog 文件（供 catalog donor 不可用降级读回复用）。
pub(crate) fn codex_profile_effort_covers(
    home: &Path,
    rows: &[crate::agent_model_sync::CatalogProjectionRow],
) -> bool {
    let Ok(profile) = read_toml_table(&config_path_for("codex", home).unwrap()) else {
        return true;
    };
    codex_profile_effort_matches(&profile, rows)
}

fn codex_catalog_metadata_covers_with(
    home: &Path,
    rows: &[crate::agent_model_sync::CatalogProjectionRow],
    codex_detected: &dyn Fn() -> bool,
) -> bool {
    let Ok(profile) = read_toml_table(&config_path_for("codex", home).unwrap()) else {
        return true;
    };
    // 思考默认档(2026-10-24):profile 的 `model_reasoning_effort` 必须与
    // **绑定行**(profile 的 `model` 指向的别名)的显式默认档一致 ——
    // 没声明 = 键必须缺席(apply 会摘)。与 catalog 元数据无关,故放在
    // 「缺二进制 / 无指针」早退之前,避免这两条路径漏判。
    if !codex_profile_effort_matches(&profile, rows) {
        return false;
    }
    if rows.is_empty() {
        return true;
    }
    let Some(pointer) = profile.get("model_catalog_json").and_then(|v| v.as_str()) else {
        return true;
    };
    // 缺二进制时无法重建 catalog;仅当无 kaya 自有指针（如用户自有指针）时跳过
    // 元数据校验。若仍留着 kaya 自有 `model_catalog_json` 指针，则继续校验，以便
    // 陈旧指针触发一次 codex_apply_with 摘除（摘除后指针为 None，后续 sync 即 Unchanged）。
    if !codex_detected() && !pointer.ends_with(CODEX_CATALOG_FILE) {
        return true;
    }
    let Some(catalog) = std::fs::read_to_string(pointer)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
    else {
        return false;
    };
    let entries = catalog_json_models(&catalog);
    rows.iter().all(|row| {
        let Some(entry) = entries
            .iter()
            .find(|m| m["slug"].as_str() == Some(&row.alias))
        else {
            return false;
        };
        let Some(modalities) = entry["input_modalities"].as_array() else {
            return false;
        };
        let max_context = row.codex_max_context_window.or(row.context_window);
        let (levels, default) = codex_reasoning_projection(entry, row);
        let expected_levels = levels
            .iter()
            .filter_map(|level| level["effort"].as_str())
            .collect::<Vec<_>>();
        let actual_levels = entry["supported_reasoning_levels"].as_array().map(|items| {
            items
                .iter()
                .filter_map(|level| level["effort"].as_str())
                .collect::<Vec<_>>()
        });
        modalities.iter().any(|m| m.as_str() == Some("text"))
            && modalities.iter().any(|m| m.as_str() == Some("image")) == row.vision_effective
            && entry["context_window"].as_u64() == row.context_window
            && entry["max_context_window"].as_u64() == max_context
            && (row.codex_native || entry["comp_hash"].is_null())
            && (row.codex_native || entry["auto_compact_token_limit"].is_null())
            && entry["display_name"].as_str() == Some(&row.display)
            && entry["priority"].as_u64() == Some(u64::from(row.priority))
            && entry["description"].as_str() == Some(codex_catalog_description(row).as_str())
            && actual_levels.as_deref() == Some(expected_levels.as_slice())
            && entry["default_reasoning_level"].as_str() == default.as_deref()
    })
}

fn codex_apply(home: &Path, args: &ModelConfigApplyArgs) -> Result<Vec<String>, String> {
    // 二进制解析只做一次(catalog 增强步骤要用);注入 `None` 是测试覆盖
    // 「找不到 codex」警告分支的入口。2026-10-07 起与 codex_catalog_covers
    // 共用 codex_binary()(effective_commands,改名 codex 也在场)。
    let codex_bin = codex_binary();
    codex_apply_with(home, args, codex_bin.as_deref())
}

fn codex_apply_with(
    home: &Path,
    args: &ModelConfigApplyArgs,
    codex_bin: Option<&Path>,
) -> Result<Vec<String>, String> {
    // 2026-09-09 方案 B:写 profile 文件(自包含:指针 + provider 块),
    // 并把此前写进官方 base config.toml 的 kaya 痕迹迁走(顶层
    // model_provider/model、指向 kaya 生成 catalog 的指针、
    // [model_providers."kaya"] 块)。app 段 / 用户键 / 其它 provider /
    // 用户自己的 catalog 指针一律保留;base config 与 ChatGPT 桌面 app
    // 共享,kaya 写入会互相打架(背景见模块头注释)。
    let profile_path = config_path_for("codex", home).unwrap();
    let legacy_path = home.join(CODEX_BASE_CONFIG_FILE);
    let mut profile = read_toml_table(&profile_path)?;
    let mut legacy = read_toml_table(&legacy_path)?;
    let legacy_existed = legacy_path.exists();

    // [model_providers."kaya"] —— 固定命名空间块(对齐 opencode 的
    // provider.kaya):整块重建,空 key 时把已有 bearer 搬回(同
    // kimi/opencode 空 key 约定);来源优先 profile 自身,其次旧版
    // config.toml(迁移路径)。env_key(官方推荐机制)同理:用户手改
    // 过 kaya 块用 env_key 时,整块重建不得把它丢掉(2026-09-08
    // review 修复)。
    let legacy_block = legacy
        .get("model_providers")
        .and_then(|ps| ps.get(CODEX_PROVIDER_ID));
    let profile_block = profile
        .get("model_providers")
        .and_then(|ps| ps.get(CODEX_PROVIDER_ID));
    let carry = |key: &str| {
        profile_block
            .and_then(|p| p.get(key))
            .and_then(|v| v.as_str())
            .or_else(|| {
                legacy_block
                    .and_then(|p| p.get(key))
                    .and_then(|v| v.as_str())
            })
    };
    let mut provider = toml::Table::new();
    provider.insert("name".into(), CODEX_PROVIDER_ID.into());
    provider.insert("base_url".into(), args.base_url.clone().into());
    provider.insert("wire_api".into(), CODEX_WIRE_API.into());
    // Codex 深合并 base/profile；显式 0 防止普通 profile 继承 base 的启用标记。
    if gateway_alias_entry_id(&args.base_url, &args.model).is_some() {
        let mut headers = toml::Table::new();
        headers.insert(
            kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER.into(),
            kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER_DISABLED_VALUE.into(),
        );
        provider.insert("http_headers".into(), toml::Value::Table(headers));
    }
    if !args.api_key.trim().is_empty() {
        provider.insert(CODEX_BEARER_FIELD.into(), args.api_key.clone().into());
    } else if !args.clear_api_key {
        // 空 key = 不改动(同 claude/kimi 约定):bearer / env_key 优先从
        // profile 自身搬回,其次旧版 config.toml。clear_api_key 为真时两种
        // 机制都不搬 —— 重建后的块里不留任何凭据。
        if let Some(bearer) = carry(CODEX_BEARER_FIELD) {
            provider.insert(CODEX_BEARER_FIELD.into(), bearer.into());
        } else if let Some(env_key) = carry("env_key") {
            provider.insert("env_key".into(), env_key.into());
        }
    }
    profile
        .entry("model_providers".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or("kaya.config.toml model_providers is not a table")?
        .insert(CODEX_PROVIDER_ID.into(), toml::Value::Table(provider));

    // 顶层指针(对应 opencode 的顶层 model)
    profile.insert(
        "model_provider".into(),
        toml::Value::String(CODEX_PROVIDER_ID.into()),
    );
    profile.insert("model".into(), toml::Value::String(args.model.clone()));
    // 思考档位(2026-10-24):codex 的 `model_reasoning_effort`(config-basic
    // → Reasoning effort)。profile 是 kaya 自有文件,整块受管 —— 用户显式
    // 声明了默认档就写,没声明就摘掉(上一次 apply 可能写过),不留一个
    // 指向旧模型的档位。
    match args
        .catalog_models
        .iter()
        .find(|row| row.alias == args.model)
        .and_then(|row| codex_default_effort(Some(row)))
    {
        Some(effort) => {
            profile.insert(CODEX_EFFORT_KEY.into(), toml::Value::String(effort));
        }
        None => {
            profile.remove(CODEX_EFFORT_KEY);
        }
    }

    // catalog 增强:失败不再静默(2026-09-12)—— 跳过原因随 apply 结果
    // 返回,由 sync 层写 app_log(tag models)并带进结果,不拖垮主配置写入。
    // 2026-10-19(全量目录 Task 13):catalog 是全量投影的严格接管面
    // (只含 kaya 别名行,bundled / 用户自定义条目不并回,见
    // `codex_sync_model_catalog`)。
    let catalog_warning = codex_sync_model_catalog(
        home,
        &args.model,
        &args.catalog_models,
        &mut profile,
        codex_bin,
    );

    let text = toml::to_string_pretty(&profile).map_err(|e| format!("serialize: {e}"))?;
    write_with_backup(&profile_path, &text)?;

    // —— 旧版 config.toml 迁移清理(与 un-apply 共用同一份实现,B2)——
    // 只清 kaya 自己写过的痕迹;文件不存在或无变化时绝不新建/重写(用户格式
    // 与注释不动)。cleanup 已算进 `changed`,这里只需决定要不要落盘。
    //
    // **删除面同款闸(2026-10-20 第三方复核 B 缺口)**:`codex_strip_legacy`
    // 在 `model_provider == "kaya"` 时**连带**摘掉顶层 `model` —— 那是
    // 用户的键(codex 自己 / 用户在 UI 里写的)。摘了写不回来 = 不可恢复
    // 的数据损失,和「覆写」是同一条契约 ⇒ base 面不可恢复时**连摘除都
    // 不做**(否则:用户改过的 `model` 被摘掉,而快照里只有旧值)。
    // codex 的「受管键面」= base 面(profile 是 kaya 自有文件)⇒ 判据
    // 就是 `args.managed_keys_restorable`。
    let cleanup = if args.managed_keys_restorable {
        codex_strip_legacy(&mut legacy)
    } else {
        false
    };
    if legacy_existed && cleanup {
        let text = toml::to_string_pretty(&legacy).map_err(|e| format!("serialize: {e}"))?;
        write_with_backup(&legacy_path, &text)?;
    }

    // —— 全局接管(Task 13,spec §7.4):把网关形态写进官方 base
    // `config.toml`,裸跑 codex 也走网关(含 ChatGPT 桌面版拉起会话)。
    // 写的只有 loopback + 占位 token(与 profile 同一不变量,真实 key /
    // base_url 永不落配置);`codex_base_takeover` 恒 false 时一字节不动。
    // 写 base 的许可由 sync 层在 apply 前拍 `codex-base` 快照后给出 ——
    // 无快照而覆写用户配置 = 不可恢复(降级契约同 Task 11/12)。
    // **逐键可恢复性闸**(2026-10-20 第三方复核 B 缺口):base 三键是用户
    // 可能自己写过的 ⇒ 覆写前必须证明「盘上这个值在快照里有原值」;
    // 证明不了 ⇒ 一字节不写 base + 留痕(面级聚合:写一半 = 半迁移态)。
    let mut base_warnings: Vec<String> = Vec::new();
    if args.codex_base_takeover {
        base_warnings =
            codex_apply_base_takeover(&legacy_path, &profile, args.managed_keys_restorable)?;
    }
    Ok(catalog_warning.into_iter().chain(base_warnings).collect())
}

/// codex **base 面**的「kaya 自有形态」判定(与 agent 面的
/// [`managed_value_is_kaya_owned`] 同义不同形)—— base 被接管后自己
/// 写的三面(与 [`codex_base_has_kaya_marks`] 同源):
/// - `model_provider` = `kaya`(固定 provider 名);
/// - `model` = `kaya/<别名>`(网关形态的顶层模型指针);
/// - `model_catalog_json` = 指向 kaya 生成的 catalog 文件。
///
/// 为什么不能复用 agent 面的判定:那边「端点类」看回环地址、「模型/指针
/// 类」看 `kaya/` **前缀**;base 的 `model_provider` 恰是 `kaya` 本身
/// (无斜杠),`model_catalog_json` 又是文件路径 —— 套 agent 面的规则会
/// 把「base 已经是网关形态」误判成「用户值」⇒ 每次重同步都判不可恢复
/// ⇒ 全局接管永远不落地。
pub(crate) fn codex_base_value_is_kaya_owned(path: &str, v: &serde_json::Value) -> bool {
    let Some(s) = v.as_str() else {
        return false;
    };
    match path {
        "model_provider" => s == CODEX_PROVIDER_ID,
        "model" => s.starts_with(KAYA_MODEL_ALIAS_PREFIX),
        "model_catalog_json" => s.ends_with(CODEX_CATALOG_FILE),
        _ => false,
    }
}

/// base `config.toml` 的 kaya 痕迹判定(Task 13):与 `codex_strip_legacy`
/// 的摘除清单同三面(顶层 `model_provider == "kaya"` /
/// `[model_providers."kaya"]` 块 / 指向 kaya 生成 catalog 的指针),任一
/// 命中即带痕迹。文件缺失 / 读不出按无痕迹(调用方场景:干净态 no-op;
/// capture 侧则会因 extract 失败而 Err,不会静默吞)。
pub(crate) fn codex_base_has_kaya_marks(base_path: &Path) -> bool {
    let Ok(table) = read_toml_table(base_path) else {
        return false;
    };
    table.get("model_provider").and_then(|v| v.as_str()) == Some(CODEX_PROVIDER_ID)
        || table
            .get("model_providers")
            .and_then(|p| p.get(CODEX_PROVIDER_ID))
            .is_some()
        || table
            .get("model_catalog_json")
            .and_then(|v| v.as_str())
            .is_some_and(|p| p.ends_with(CODEX_CATALOG_FILE))
}

pub(crate) fn codex_base_takeover_header_covers(base_path: &Path) -> bool {
    read_toml_table(base_path).is_ok_and(|table| {
        table
            .get("model_providers")
            .and_then(|providers| providers.get(CODEX_PROVIDER_ID))
            .and_then(|provider| provider.get("http_headers"))
            .and_then(|headers| {
                headers.get(kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER)
            })
            .and_then(|value| value.as_str())
            == Some(kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER_VALUE)
    })
}

pub(crate) fn codex_profile_takeover_disabled_header_covers(codex_home: &Path) -> bool {
    let Some(profile_path) = config_path_for("codex", codex_home) else {
        return false;
    };
    read_toml_table(&profile_path).is_ok_and(|table| {
        table
            .get("model_providers")
            .and_then(|providers| providers.get(CODEX_PROVIDER_ID))
            .and_then(|provider| provider.get("http_headers"))
            .and_then(|headers| {
                headers.get(kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER)
            })
            .and_then(|value| value.as_str())
            == Some(kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER_DISABLED_VALUE)
    })
}

/// 全局接管写 base(2026-10-19 全量目录 Task 13):把 profile 里的 kaya
/// 托管键(顶层 `model_provider` / `model` / `model_catalog_json`(有
/// 才写,目录增强失败时 base 也不留悬空指针)/ `[model_providers."kaya"]`
/// 整块)覆写进官方 base `config.toml` —— 用户其它键 / provider 块 /
/// app 段一律保留。除内部接管标记按入口有意双投影(base 写启用值 `1`,
/// 普通 profile 写禁用值 `0`)外,其余配置值与 profile 同源(占位 token 经
/// profile 落 base,真实 key 永不出现)。无变化不写盘(不制造 .bak)。
///
/// **逐键可恢复性闸(2026-10-20 第三方复核 B 缺口)**:base 的三键是
/// 用户可能自己写过的(`model` / `model_provider` / `model_catalog_json`
/// 都是 codex 自己会在 UI 里落的键)。覆写它们前必须证明「盘上这个值在
/// `codex-base` 快照里有原值」(写回得回来)—— 证明不了就**一字节不写**
/// base + 留痕 `takeover_not_restorable:codex-base`。
/// 聚合口径(面级):任一键不可恢复 ⇒ 整个 base 接管放弃 —— 写一半会留下
/// `model_provider = "kaya"` + 用户自有 `model` 的半迁移态,比不写更坏。
///
/// `restorable` 由 sync 层算出(逐键判定后取并集):codex 的「受管键面」
/// 就是 base 面 —— profile(`$CODEX_HOME/kaya.config.toml`)是 kaya 自有
/// 文件,没有用户原值要保(`managed_key_paths("codex")` 为空即此意)。
fn codex_apply_base_takeover(
    base_path: &Path,
    profile: &toml::Table,
    restorable: bool,
) -> Result<Vec<String>, String> {
    if !restorable {
        return Ok(vec!["takeover_not_restorable:codex-base".to_string()]);
    }
    let mut base = read_toml_table(base_path)?;
    let mut changed = false;
    for key in ["model_provider", "model", "model_catalog_json"] {
        if let Some(v) = profile.get(key) {
            if base.get(key) != Some(v) {
                base.insert(key.into(), v.clone());
                changed = true;
            }
        } else if key == "model_catalog_json" && remove_kaya_owned_catalog_pointer(&mut base) {
            changed = true;
        }
    }
    if let Some(block) = profile
        .get("model_providers")
        .and_then(|p| p.get(CODEX_PROVIDER_ID))
    {
        let mut block = block.clone();
        let headers = block
            .as_table_mut()
            .ok_or("codex base kaya provider is not a table")?
            .entry("http_headers".to_string())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        headers
            .as_table_mut()
            .ok_or("codex base kaya http_headers is not a table")?
            .insert(
                kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER.to_string(),
                kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER_VALUE.into(),
            );
        let providers = base
            .entry("model_providers".to_string())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let providers = providers
            .as_table_mut()
            .ok_or("codex base config model_providers is not a table")?;
        if providers.get(CODEX_PROVIDER_ID) != Some(&block) {
            providers.insert(CODEX_PROVIDER_ID.into(), block);
            changed = true;
        }
    }
    if changed {
        let text = toml::to_string_pretty(&base).map_err(|e| format!("serialize: {e}"))?;
        write_with_backup(base_path, &text)?;
    }
    Ok(Vec::new())
}

/// codex 全局接管 base 配置的**唯一恢复原语**(2026-10-19 全量目录
/// Task 13,spec §7.4 三条恢复路径 —— 停网关全量 Revoke / 退出写回 /
/// boot 崩溃对账 —— 全部收敛到本函数,防语义漂移):
///
/// ① 无 `codex-base` 快照(存量 / 快照丢失)→ 纯摘除
///    ([`codex_strip_legacy`],与既有 unapply 语义一致),不重建用户值;
/// ② 有快照 → 先摘 kaya 痕迹,再经 core 统一恢复入口
///    `restore_snapshot_merged` 把用户原值写回(顶层三键逐键写回 +
///    `model_providers` 表条目级合并;per-agent 锁 / 原子写 / 读回校验 /
///    快照删除都在 core 那一边,0o600/0o700 不在这里重造);
/// ③ 读回校验:base 的 `model_provider` 不再是 `kaya` 且 kaya 痕迹清零
///    —— 失败把 ①② 重跑一遍,仍失败留 `snapshot_restore_failed:codex`
///    sentinel(零内容口径),快照保留待下一轮(boot 对账会继续)。
///
/// 返回本轮是否真的动过配置(sync 据它把动作记成 Applied);`warnings`
/// 收 core 恢复产出的 sentinel(kept_current / mismatch 等)。base 文件
/// 不存在时不重建用户配置(与 core 的 `snapshot_config_absent` 同口径)。
pub(crate) fn codex_restore_base_if_needed(
    kaya_root: &Path,
    codex_home: &Path,
    warnings: &mut Vec<String>,
) -> bool {
    let base_path = codex_home.join(kaya_core::agents::config::CODEX_BASE_CONFIG_FILE);
    let Ok(_path_guard) = kaya_core::agents::config_lock::acquire(&base_path) else {
        warnings.push("codex_base_lock_busy:codex".into());
        return false;
    };
    if !base_path.exists() {
        return false;
    }
    let has_snapshot =
        kaya_core::agents::config_snapshot::load_snapshot(kaya_root, "codex-base").is_some();
    if !has_snapshot {
        // 存量无快照:纯摘除。
        let Ok(mut base) = read_toml_table(&base_path) else {
            // base 读不出来(损坏 / 权限)—— 摘不掉,留痕(用户看得见
            // 「base 里还留着 kaya 形态」这件事)。
            warnings.push("codex_base_unreadable:codex".to_string());
            return false;
        };
        if codex_strip_legacy(&mut base) {
            let Ok(text) = toml::to_string_pretty(&base) else {
                return false;
            };
            if write_with_backup(&base_path, &text).is_err() {
                return false;
            }
            return true;
        }
        return false;
    }
    // 有快照:摘除 + 恢复快照 + 读回校验(失败重试一次)。
    for _attempt in 0..2 {
        match read_toml_table(&base_path) {
            Ok(mut base) => {
                if codex_strip_legacy(&mut base) {
                    if let Ok(text) = toml::to_string_pretty(&base) {
                        let _ = write_with_backup(&base_path, &text);
                    }
                }
            }
            Err(_) => {
                // base 读不出来 → 摘不掉 → 读回必然还有 kaya 痕迹;留痕。
                warnings.push("codex_base_unreadable:codex".to_string());
            }
        }
        // 恢复失败(IO / 锁忙)按 spec §7.4「失败重试一次」再试一轮,
        // 两轮都失败才判 Failed —— 快照保留,下轮 boot 对账再来。
        let restored = match kaya_core::agents::config_snapshot::restore_snapshot_merged(
            kaya_root,
            "codex-base",
            &base_path,
        ) {
            Ok(outcome) => {
                warnings.extend(outcome.warnings);
                true
            }
            Err(_) => false,
        };
        if restored && !codex_base_has_kaya_marks(&base_path) {
            return true;
        }
    }
    warnings.push("snapshot_restore_failed:codex".to_string());
    true
}

/// 从官方 base `config.toml`(2026-09-09 方案 B 之前的 kaya 布局)里摘掉
/// kaya 写过的痕迹,返回是否真的有改动。**apply 与 un-apply 共用同一份
/// 实现**(2026-09-10 评审 B2:早先只有 apply 会清理,删条目走 un-apply 时
/// 旧布局的 `model_provider="kaya"` / 顶层 `model` / 指向 kaya 生成 catalog
/// 的 `model_catalog_json` / 带明文 bearer 的 `[model_providers."kaya"]`
/// 全部留在盘上 —— 用户看到「删了条目还在用」,且 catalog 已被删则指针悬空;
/// 两份拷贝必然会漂移,所以抽成一个函数)。
///
/// 清理清单(逐条独立判定,只删这些):
/// - 顶层 `model_provider == "kaya"` → 删它,并连带删顶层 `model`(那是在
///   kaya 上下文里选的模型名);
/// - `model_catalog_json` 以 `kaya-model-catalog.json` 结尾 → 删(指向 kaya
///   生成物的指针,生成物本身由调用方删);
/// - `[model_providers."kaya"]` 块 → 删,空掉的 `model_providers` 表收掉。
///
/// 其它 provider / app 段(如 `[desktop]`)/ 用户键一律保留。
fn codex_strip_legacy(legacy: &mut toml::Table) -> bool {
    let mut changed = false;
    if legacy.get("model_provider").and_then(|v| v.as_str()) == Some(CODEX_PROVIDER_ID) {
        legacy.remove("model_provider");
        legacy.remove("model");
        changed = true;
    }
    if legacy
        .get("model_catalog_json")
        .and_then(|v| v.as_str())
        .is_some_and(|p| p.ends_with(CODEX_CATALOG_FILE))
    {
        legacy.remove("model_catalog_json");
        changed = true;
    }
    if let Some(providers) = legacy
        .get_mut("model_providers")
        .and_then(|v| v.as_table_mut())
    {
        if providers.remove(CODEX_PROVIDER_ID).is_some() {
            changed = true;
            if providers.is_empty() {
                legacy.remove("model_providers");
            }
        }
    }
    changed
}

/// kaya **profile** 专属的投影键摘除(2026-10-24 review):apply 会往
/// `$CODEX_HOME/kaya.config.toml` 顶层写绑定模型的默认档
/// (`model_reasoning_effort`),它是 kaya 投影,Revoke 必须摘掉 —— 否则
/// `codex --profile kaya` 仍会继承旧 kaya 档位,并覆盖 base config 里用户
/// 自己的档位。
///
/// **刻意不并进 [`codex_strip_legacy`]**:那个函数同时用于官方 base
/// `config.toml` 的旧布局清理,而 base 里的 `model_reasoning_effort` 是用户
/// 自己的键(unconditional 删除 = 丢用户配置)。
/// 前提：调用方只传 kaya 自有 kaya.config.toml；同名用户 base profile 不适用。
/// 本函数仅拥有 effort，不拥有 tune 或其它 profile 字段。
fn codex_strip_profile_projection(profile: &mut toml::Table) -> bool {
    profile.remove(CODEX_EFFORT_KEY).is_some()
}

/// codex un-apply:先摘掉官方 base config.toml 里的 kaya 痕迹(旧布局残留
/// —— 与 apply 同源的 [`codex_strip_legacy`],带 .bak、无改动不写盘),
/// 再对 kaya 的 profile 文件(`$CODEX_HOME/kaya.config.toml`,
/// `codex --profile kaya` 选取的那个)做**键级摘除**(2026-10-15 review
/// round-1 F1:不再整文件删除 —— Agent Tune 往同一 profile 写
/// `tui.status_line` / `notify` / `model_auto_compact_token_limit`,sync 的
/// Revoke 整删会把 tune 项静默抹掉)。摘除清单 = [`codex_strip_legacy`]
/// 的 kaya 标记(`model_provider == "kaya"` 连带顶层 `model` / 指向 kaya
/// catalog 的 `model_catalog_json` 指针 / `[model_providers."kaya"]` 块)
/// **加** profile 专属的 kaya 投影思考档位
/// ([`codex_strip_profile_projection`],2026-10-24 review);
/// 摘完剩余键为空才删文件(纯 kaya profile 的旧行为),非空写回(带 .bak,
/// tune 键与用户键原样保留;profile 自包含,缺失时被 codex 静默忽略、回退
/// base config)。生成的模型目录(`kaya-model-catalog.json`)是 sync 生成物、
/// 与 tune 无关,指针摘除后照删。什么都没动 → `Ok(false)`,不创建、不写盘。
fn codex_unapply(home: &Path) -> Result<bool, String> {
    let mut changed = false;

    // ① 旧布局残留(B2):2026-09-09 前 kaya 直接写官方 base config.toml,
    // 那里的指针 / provider 块(含明文 bearer)不属于 profile 文件,光摘
    // profile 清不掉 —— 用户会看到「删了条目、agent 还在用旧端点」,且
    // `model_catalog_json` 指向刚被删掉的 catalog(悬空)。
    let legacy_path = home.join(CODEX_BASE_CONFIG_FILE);
    let legacy_existed = legacy_path.exists();
    let mut legacy = read_toml_table(&legacy_path)?;
    if codex_strip_legacy(&mut legacy) && legacy_existed {
        let text = toml::to_string_pretty(&legacy).map_err(|e| format!("serialize: {e}"))?;
        write_with_backup(&legacy_path, &text)?;
        changed = true;
    }

    // ② profile 键级摘除(round-1 F1):与 ① 共用同一份判定实现;
    // 摘除后空壳才删文件,含 tune 键 / 用户键时写回保留。
    //
    // 2026-10-24 review:profile 还要摘 kaya 投影的思考档位
    // (`codex_strip_profile_projection`)—— 它不在 `codex_strip_legacy` 的
    // 清单里(那个函数也用于官方 base config,那里的同名键是用户的),漏摘
    // 会让 Revoke 后 `codex --profile kaya` 继续继承旧 kaya 档位。摘除同样
    // 计入 `changed`,纯 kaya 空 profile 才能走到删文件分支。
    let profile_path = config_path_for("codex", home).unwrap();
    if profile_path.exists() {
        let mut profile = read_toml_table(&profile_path)?;
        let mut profile_changed = codex_strip_profile_projection(&mut profile);
        profile_changed |= codex_strip_legacy(&mut profile);
        if profile_changed {
            changed = true;
            if profile.is_empty() {
                std::fs::remove_file(&profile_path)
                    .map_err(|e| format!("remove {}: {e}", profile_path.display()))?;
            } else {
                let text =
                    toml::to_string_pretty(&profile).map_err(|e| format!("serialize: {e}"))?;
                write_with_backup(&profile_path, &text)?;
            }
        }
    }

    // ③ 生成的 catalog 是 sync 生成物(与 tune 无关),照删。
    let catalog_path = home.join(CODEX_CATALOG_FILE);
    match std::fs::remove_file(&catalog_path) {
        Ok(()) => changed = true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("remove {}: {e}", catalog_path.display())),
    }
    Ok(changed)
}

/// codex_apply 的增强步骤(2026-09-08,修复「Model metadata not
/// found」警告 + /model 选择器不列自定义模型):生成/刷新
/// `$CODEX_HOME/kaya-model-catalog.json` 并把 profile 顶层
/// `model_catalog_json` 指向它(2026-09-09 方案 B 起写入 profile
/// 文件,不再写官方 base config.toml)。codex 的模型元数据(上下文
/// 窗口 / 推理档位 / 指令模板)全部来自模型 catalog,自定义 provider
/// 的 slug 不在 catalog 里就会报 fallback 警告且 picker 不渲染
/// (0.153.4 实测;`model_catalog_json` 是全量替换语义,无增量机制)。
///
/// base = `codex debug models --bundled`(与本机安装版本严格匹配,自带
/// base_instructions)—— **只作 donor 元数据来源**(2026-10-19 全量目录
/// Task 13 起):bundled 与用户自定义 catalog 条目都不再并回生成物,
/// catalog 是 kaya 别名的严格接管面(spec §7.4/§8.1);用户自己的
/// catalog 指针留在 base config 不动,不是 kaya 生成物。
///
/// 任何一步失败(找不到 codex 二进制 / 输出不是 JSON / 无 donor 条目 /
/// 写盘失败)都不判 apply 失败 —— catalog 只是 picker 与元数据增强,
/// provider 主配置本身已经可用。**但不静默**(2026-09-12):返回 `Some(reason)`
/// 由 apply 带出 → sync 层写 warn 级 app_log(tag models)并带进结果;
/// 此前静默跳过让「配了模型但 codex 找不到」没有任何可排查信号。
///
/// 2026-10-07(review R1):reason 从中文长句改为 sentinel
/// `agent_model_catalog_warning:<reason>[:detail]` —— 该警告自 P2 起经
/// `agents_model_bind` 回传直接上屏,措辞与语言归前端
/// `localizeAgentError`(清单见 `src/lib/agentErrors.ts`,两侧同 PR);
/// app_log 里的 message 也落 sentinel(事件名同名,grep 不受语言影响)。
fn remove_kaya_owned_catalog_pointer(table: &mut toml::Table) -> bool {
    let is_kaya_owned = table
        .get("model_catalog_json")
        .and_then(|v| v.as_str())
        .is_some_and(|p| p.ends_with(CODEX_CATALOG_FILE));
    if is_kaya_owned {
        table.remove("model_catalog_json");
        true
    } else {
        false
    }
}

fn codex_sync_model_catalog(
    home: &Path,
    model: &str,
    catalog_models: &[crate::agent_model_sync::CatalogProjectionRow],
    table: &mut toml::Table,
    codex_bin: Option<&Path>,
) -> Option<String> {
    use kaya_core::agents::detect::run_version;
    let Some(bin) = codex_bin else {
        remove_kaya_owned_catalog_pointer(table);
        return Some("agent_model_catalog_warning:no_binary".to_string());
    };
    let args = [
        "debug".to_string(),
        "models".to_string(),
        "--bundled".to_string(),
    ];
    let Some(out) = run_version(bin, &args, std::time::Duration::from_secs(15)) else {
        remove_kaya_owned_catalog_pointer(table);
        return Some("agent_model_catalog_warning:run_failed".to_string());
    };
    let Some(bundled) = parse_first_json_object(&out) else {
        remove_kaya_owned_catalog_pointer(table);
        return Some("agent_model_catalog_warning:not_json".to_string());
    };
    // bundled 只取 donor(bundled 条目自身不落输出,严格接管)。
    let base_models = catalog_json_models(&bundled);
    let Some(catalog) = build_codex_model_catalog(&base_models, model, catalog_models) else {
        remove_kaya_owned_catalog_pointer(table);
        return Some("agent_model_catalog_warning:no_donor".to_string());
    };
    let Ok(text) = serde_json::to_string_pretty(&catalog) else {
        return Some("agent_model_catalog_warning:serialize_failed".to_string());
    };
    // 生成物不含用户数据且可随时重建,不走 .bak 约定。
    let catalog_path = home.join(CODEX_CATALOG_FILE);
    if std::fs::write(&catalog_path, text).is_err() {
        return Some(format!(
            "agent_model_catalog_warning:write_failed:{}",
            catalog_path.display()
        ));
    }
    table.insert(
        "model_catalog_json".into(),
        catalog_path.display().to_string().into(),
    );
    None
}

/// catalog JSON 的 `models` 数组(缺省/非法形态回空数组)。
fn catalog_json_models(v: &serde_json::Value) -> Vec<serde_json::Value> {
    v.get("models")
        .and_then(|m| m.as_array())
        .cloned()
        .unwrap_or_default()
}

/// run_version 合并了 stderr(版本探测约定),`codex debug models` 的
/// JSON 前后可能夹带告警行 —— 从首个 `{` 起流式解析第一个 JSON 值。
fn parse_first_json_object(text: &str) -> Option<serde_json::Value> {
    let start = text.find('{')?;
    serde_json::Deserializer::from_str(&text[start..])
        .into_iter::<serde_json::Value>()
        .next()?
        .ok()
}

fn codex_catalog_description(row: &crate::agent_model_sync::CatalogProjectionRow) -> String {
    let marker = if row.adapter.as_deref() == Some(crate::gateway_tauri::ADAPTER_RESPONSES_TO_CHAT)
    {
        " · Responses→Chat"
    } else {
        ""
    };
    format!("{} (via Kaya){marker}", row.display)
}

/// donor 只提供当前 Codex 版本的结构与描述模板;可用档位及默认档必须来自
/// 当前投影行。空集合表示未知,绝不能继承 donor 的能力。
fn codex_reasoning_projection(
    donor: &serde_json::Value,
    row: &crate::agent_model_sync::CatalogProjectionRow,
) -> (Vec<serde_json::Value>, Option<String>) {
    let donor_levels = donor
        .get("supported_reasoning_levels")
        .and_then(|v| v.as_array());
    let levels = row
        .thinking_efforts
        .iter()
        .filter_map(|raw| {
            let effort = raw.trim().to_lowercase();
            if !codex_effort_allowed(&effort) {
                return None;
            }
            let preset = donor_levels
                .and_then(|items| {
                    items
                        .iter()
                        .find(|item| item["effort"].as_str() == Some(&effort))
                        .cloned()
                })
                .unwrap_or_else(|| serde_json::json!({"effort": effort, "description": effort}));
            Some(preset)
        })
        .collect::<Vec<_>>();
    let default = row
        .thinking_default
        .as_deref()
        .map(str::trim)
        .map(str::to_lowercase)
        .filter(|effort| {
            codex_effort_allowed(effort)
                && levels
                    .iter()
                    .any(|level| level["effort"].as_str() == Some(effort))
        });
    (levels, default)
}

/// 由全量投影行生成「kaya 别名 catalog」(纯函数,便于单测)。
/// 2026-10-19(全量目录 Task 13,spec §7.4):catalog 只输出
/// `catalog_models`(全量候选投影:绑定行 + 同协议候选 + Chat-only 适配
/// 候选),**不再并回 bundled / 用户自定义条目** —— 网关形态是严格接管,
/// picker 即全量目录。codex 要求每个 catalog 条目携带 `base_instructions`
/// 或 `model_messages.instructions_template`(0.153.4 实测缺了整份文件
/// 解析失败),所以每行整体克隆 donor —— 优先 gpt-5.5(稳定、无
/// availability_nux),否则第一个 base_instructions 非空的条目 —— 再覆写
/// 身份字段。
///
/// 行序:`default_alias`(绑定模型)行置顶(投影排序已保证,这里防御性
/// 重排),其余行按输入顺序;同 alias 只出现一次(防御)。priority 直接
/// 取投影行的 0/1/2;适配行(`adapter == Some("responses_to_chat")`)的
/// description 加 `· Responses→Chat` 标记,原生行不带。窗口只写有效元数据，
/// ChatGPT 原生模型优先使用匹配精确上游 ID 的本机指令模板。
fn build_codex_model_catalog(
    base_models: &[serde_json::Value],
    default_alias: &str,
    catalog_models: &[crate::agent_model_sync::CatalogProjectionRow],
) -> Option<serde_json::Value> {
    if catalog_models.is_empty() {
        return None;
    }
    let has_instructions = |m: &serde_json::Value| {
        m.get("base_instructions")
            .and_then(|s| s.as_str())
            .is_some_and(|s| !s.is_empty())
            || m.pointer("/model_messages/instructions_template")
                .and_then(|s| s.as_str())
                .is_some_and(|s| !s.is_empty())
    };
    let donor = base_models
        .iter()
        .find(|m| m.get("slug").and_then(|s| s.as_str()) == Some("gpt-5.5") && has_instructions(m))
        .or_else(|| base_models.iter().find(|m| has_instructions(m)))?;
    // 身份字段覆写(每行共用同一份规则;priority / description 区分绑定行、
    // 候选行与适配行)。第三方端点没有 codex 的速度分层与新模型引导,
    // 清掉防 UI 提供不存在的档位。
    let override_identity = |obj: &mut serde_json::Map<String, serde_json::Value>,
                             row: &crate::agent_model_sync::CatalogProjectionRow,
                             template: &serde_json::Value,
                             exact: bool| {
        obj.insert("slug".into(), row.alias.clone().into());
        obj.insert("display_name".into(), row.display.clone().into());
        obj.insert("description".into(), codex_catalog_description(row).into());
        for (key, value) in [
            ("context_window", row.context_window),
            (
                "max_context_window",
                row.codex_max_context_window.or(row.context_window),
            ),
        ] {
            obj.remove(key);
            if let Some(value) = value {
                obj.insert(key.into(), value.into());
            }
        }
        if !exact {
            obj.remove("comp_hash");
            obj.remove("auto_compact_token_limit");
        }
        obj.insert("priority".into(), (row.priority as i64).into());
        obj.insert("visibility".into(), "list".into());
        obj.insert("supported_in_api".into(), true.into());
        obj.insert("additional_speed_tiers".into(), serde_json::json!([]));
        obj.insert("service_tiers".into(), serde_json::json!([]));
        obj.insert("availability_nux".into(), serde_json::Value::Null);
        obj.insert("upgrade".into(), serde_json::Value::Null);
        let (levels, default) = codex_reasoning_projection(template, row);
        obj.insert(
            "supported_reasoning_levels".into(),
            serde_json::Value::Array(levels),
        );
        obj.insert(
            "default_reasoning_level".into(),
            default.map(serde_json::Value::String).unwrap_or_default(),
        );
        // 2026-10-20(批次一 spec §3.3):视觉能力按投影有效值覆写,不再
        // 整体继承 donor —— bundled 里 11 个模型**全部**声明
        // `input_modalities = ["text","image"]`,纯文本模型经网关接进来
        // 会被误判可发图(实发即 400)。
        //
        // 字段名以本机 `codex debug models --bundled`(codex-cli
        // 0.153.4,2026-10-20 实测)为准:目录里**没有** `supports_vision`
        // 字段,视觉能力走 `input_modalities` 字符串数组。donor 的其它
        // modality 与 `text` 保留,只增删 `image`(至多一份)。
        let mut modalities: Vec<serde_json::Value> = obj
            .get("input_modalities")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|v| v.as_str().is_some_and(|s| s != "image"))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if !modalities.iter().any(|v| v.as_str() == Some("text")) {
            modalities.insert(0, serde_json::Value::String("text".into()));
        }
        if row.vision_effective {
            modalities.push(serde_json::Value::String("image".into()));
        }
        obj.insert(
            "input_modalities".into(),
            serde_json::Value::Array(modalities),
        );
    };
    let mut models = Vec::with_capacity(catalog_models.len());
    let mut seen = std::collections::HashSet::new();
    // 绑定模型行置顶:先扫 default_alias 命中行,再按输入顺序补其余行。
    let ordered: Vec<&crate::agent_model_sync::CatalogProjectionRow> = catalog_models
        .iter()
        .filter(|row| row.alias == default_alias)
        .chain(
            catalog_models
                .iter()
                .filter(|row| row.alias != default_alias),
        )
        .collect();
    for row in ordered {
        if !seen.insert(row.alias.clone()) {
            continue; // 同 alias 只出现一次(防御)
        }
        let exact = row
            .codex_native
            .then(|| {
                base_models.iter().find(|m| {
                    m["slug"].as_str() == Some(row.upstream_model.as_str()) && has_instructions(m)
                })
            })
            .flatten();
        let template = exact.unwrap_or(donor);
        let mut entry = template.clone();
        override_identity(entry.as_object_mut()?, row, template, exact.is_some());
        models.push(entry);
    }
    Some(serde_json::json!({ "models": models }))
}

// —— 公共入口（核心逻辑，接收 home 便于单测） ——

pub fn get_status(agent_id: &str, home: &Path) -> Result<ModelConfigStatus, String> {
    match agent_id {
        "claude-code" => claude_get(home),
        "kimi-code" => kimi_get(home),
        "opencode" => opencode_get(home),
        "codex" => codex_get(home),
        _ => Ok(unsupported()),
    }
}

/// 写入 agent 的模型配置。返回**非致命警告**(2026-09-12 起:codex 的
/// catalog 生成失败不再静默)—— 调用方(`agent_model_sync`)负责把警告
/// 写 app_log(tag models)并带进 sync 结果;`Err` 仍只表示配置本身没写成。
fn acquire_model_config_locks(
    agent_id: &str,
    home: &Path,
) -> Result<Vec<kaya_core::agents::config_lock::ConfigPathGuard>, String> {
    let mut paths = vec![config_path_for(agent_id, home).ok_or("unsupported_agent")?];
    if agent_id == "codex" {
        paths.push(home.join(CODEX_BASE_CONFIG_FILE));
    }
    paths.sort();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    paths
        .iter()
        .map(|path| kaya_core::agents::config_lock::acquire_until(path, deadline))
        .collect()
}

pub fn apply_config(
    agent_id: &str,
    home: &Path,
    args: &ModelConfigApplyArgs,
) -> Result<Vec<String>, String> {
    let _path_guards = acquire_model_config_locks(agent_id, home)?;
    match agent_id {
        "claude-code" => claude_apply(home, args),
        "kimi-code" => kimi_apply(home, args),
        "opencode" => opencode_apply(home, args),
        "codex" => codex_apply(home, args),
        _ => Err(format!("agent {agent_id} does not support model config")),
    }
}

/// 空串 / 全空白视为「没有 key」(与各 `*_get` 的 `has_api_key` 口径一致)。
fn non_empty(s: &str) -> Option<String> {
    (!s.trim().is_empty()).then(|| s.to_string())
}

/// codex provider 块里的凭据:bearer(`experimental_bearer_token`)是明文 key
/// 本体;`env_key`(官方推荐的环境变量机制)存的是**变量名**而非 key 本身。
/// `include_env_ref` = 同步比对口径(env_key 同样算「这份配置已带凭据」,
/// 与 `codex_provider_status` 的判定口径一致);adoption 的三元组 key 比对
/// 必须拿到明文,env_key 的变量名永远不等于 keychain key,参与比对只会
/// 制造假 mismatch —— 那条路径走 `current_plaintext_api_key`(2026-10-12
/// 多账号),env_key 形态在那里得 None,调用方退回二元组旧行为。
fn codex_provider_key(
    table: &toml::Table,
    provider_id: &str,
    include_env_ref: bool,
) -> Option<String> {
    let provider = table
        .get("model_providers")
        .and_then(|ps| ps.get(provider_id))?;
    let bearer = provider
        .get(CODEX_BEARER_FIELD)
        .and_then(|v| v.as_str())
        .and_then(non_empty);
    if bearer.is_some() || !include_env_ref {
        return bearer;
    }
    provider
        .get("env_key")
        .and_then(|v| v.as_str())
        .and_then(non_empty)
}

/// 配置文件里当前**明文** key —— claude-code 只读 `env.ANTHROPIC_AUTH_TOKEN`
/// (2026-09-10 复审 n4:kaya 的托管凭据字段只有它;`ANTHROPIC_API_KEY` 是
/// 用户自己的字段,**不读也不清** —— 认它会让同步把一把 kaya 从未写过的
/// 用户密钥当成「kaya 写的 key」,清 key 时删掉它。口径与 `claude_get` 的
/// `has_api_key` 严格对称:两处都只看 AUTH_TOKEN,`entry_key_present` 也说
/// 同一件事,drift 判定才不自相矛盾。代价:只设了 API_KEY 的配置在这里读成
/// `None`、面板显示「未配置密钥」—— 这是「kaya 托管字段」的正确含义);
/// kimi-code 读 `providers."kaya-switch".api_key`;
/// opencode 读 `provider.kaya.options.apiKey`;codex 读
/// `[model_providers."kaya"]` 的 bearer、其次 env_key(优先 profile 文件,
/// profile 未落 kaya 布局时回退旧版 base config.toml,优先级与 codex_get
/// 一致)。读不出 / 缺失 / 空串 → `None`。
///
/// **仅供同步比对,status 永不携带 key** —— 本函数不跨越 IPC 边界(不是
/// `#[tauri::command]`,也不进 `ModelConfigStatus`),前端永远看不到它。
pub(crate) fn current_api_key(agent_id: &str, home: &Path) -> Option<String> {
    managed_credential(agent_id, home, true)
}

/// 配置文件里当前**明文** key(2026-10-12 多账号 adoption 三元组比对专用):
/// 与 [`current_api_key`] 的唯一差异是 codex 的 `env_key` 形态返回 None ——
/// 那是变量名不是 key 本体,与 keychain key 比对必然假 mismatch。读不出 /
/// 缺失 / 空串 → None,调用方据此退回「只比端点」的二元组旧行为(不得比
/// 三元组引入前更差)。
pub(crate) fn current_plaintext_api_key(agent_id: &str, home: &Path) -> Option<String> {
    managed_credential(agent_id, home, false)
}

/// 两家的公共读取本体:`include_env_ref` 只影响 codex(见 `codex_provider_key`)。
fn managed_credential(agent_id: &str, home: &Path, include_env_ref: bool) -> Option<String> {
    match agent_id {
        "claude-code" => {
            let path = config_path_for("claude-code", home)?;
            let obj = read_json_object(&path).ok()?;
            let env = obj.get("env")?.as_object()?;
            non_empty(env.get(CLAUDE_CREDENTIAL_KEY)?.as_str()?)
        }
        "kimi-code" => {
            let path = config_path_for("kimi-code", home)?;
            let table = read_toml_table(&path).ok()?;
            non_empty(
                table
                    .get("providers")?
                    .get(KIMI_PROVIDER_NAME)?
                    .get("api_key")?
                    .as_str()?,
            )
        }
        "opencode" => {
            let path = config_path_for("opencode", home)?;
            let obj = read_json_object(&path).ok()?;
            non_empty(
                obj.get("provider")?
                    .get(OPENCODE_PROVIDER_ID)?
                    .get("options")?
                    .get("apiKey")?
                    .as_str()?,
            )
        }
        "codex" => {
            let profile = read_toml_table(&config_path_for("codex", home)?).ok()?;
            if let Some(provider_id) = profile.get("model_provider").and_then(|v| v.as_str()) {
                return codex_provider_key(&profile, provider_id, include_env_ref);
            }
            let legacy = read_toml_table(&home.join(CODEX_BASE_CONFIG_FILE)).ok()?;
            codex_provider_key(
                &legacy,
                legacy.get("model_provider")?.as_str()?,
                include_env_ref,
            )
        }
        _ => None,
    }
}

/// 移除 kaya 托管的痕迹(模型库条目被删 / 该协议端点被摘掉时用),返回
/// 「是否真的改动过」。幂等:配置已是干净的 → `Ok(false)` 且**不写盘**
/// (不制造 .bak 噪音);文件不存在 → `Ok(false)` 且不创建文件。
/// 只删 kaya 自己写过的键,逐 agent 清单见各 `*_unapply`;用户自己的字段 /
/// 其它 provider / 其它 picker 行一律不动。
///
/// 不支持的 agent id 与 `get_status` 对未知 id 回 `unsupported()` 同姿态:
/// 视作「没有 kaya 痕迹可撤」,回 `Ok(false)` 而非报错(调用方按 no-op 处理)。
pub fn unapply_config(agent_id: &str, home: &Path) -> Result<bool, String> {
    if !SUPPORTED_AGENT_IDS.contains(&agent_id) {
        return Ok(false);
    }
    let _path_guards = acquire_model_config_locks(agent_id, home)?;
    match agent_id {
        "claude-code" => claude_unapply(home),
        "kimi-code" => kimi_unapply(home),
        "opencode" => opencode_unapply(home),
        "codex" => codex_unapply(home),
        // SUPPORTED_AGENT_IDS 保证只有上面四个能走到这里。
        _ => Ok(false),
    }
}

/// Revoke 后撤除干净度校验(2026-10-15):读回 agent 配置,确认 kaya 托管
/// 标记已清零 —— 占位 token(`kayagw_` 前缀)/ 模型别名(`kaya/` 前缀)/
/// kaya picker 行 / kaya 专属 provider 块。用户自有值(含第三方网关的
/// key 与 URL)不含这些标记,不误判。
///
/// 各 agent 判定口径与各自 un-apply 的摘除清单一一对应:
/// - claude-code:`env` 字符串值无 `kayagw_` / `kaya/` 前缀、picker
///   options 无 kaya 标记行、顶层 `model` 非 `kaya/` 前缀;
/// - kimi-code:无 `[providers."kaya-switch"]` 块,`models` 下无任何
///   `kaya-switch/*` 键(2026-10-19 全量目录:一批候选条目),`default_model`
///   非 `kaya-switch/` 前缀;
/// - opencode:无 `provider.kaya` 块,顶层 `model` 非 `kaya/` 前缀,
///   `enabled_providers` 非 kaya 门形态(非 `["kaya"]`,Task 12);
/// - codex:profile 文件不存在即干净;存在则要求无 kaya 标记键
///   (`model_provider == "kaya"` 指针 / `[model_providers."kaya"]` 块 /
///   指向 kaya catalog 的 `model_catalog_json`)—— Agent Tune 往同一
///   profile 写 tune 键,un-apply 是键级摘除(摘完非空写回保留),纯
///   tune / 用户键 profile 是合法残留,不算脏。
///
/// 只读,不写盘;agent 不受支持、配置文件不存在或读不出一律视为干净 ——
/// 校验的目的是抓「un-apply 摘完还留标记」,读失败的配置不归这里管。
pub fn kaya_marks_cleared(agent_id: &str, home: &Path) -> bool {
    let Some(path) = config_path_for(agent_id, home) else {
        return true;
    };
    if !path.exists() {
        return true;
    }
    match agent_id {
        "claude-code" => match read_json_object(&path) {
            Ok(obj) => {
                let env_clean = obj
                    .get("env")
                    .and_then(|v| v.as_object())
                    .is_none_or(|env| {
                        // 2026-10-15 发版 review round-2:只扫 kaya 托管键
                        // —— 此前扫全部 env 字符串值,用户自有键(托管清单
                        // 管不到)的值带 kayagw_ / kaya/ 前缀会恒判不干净,
                        // 每个 Revoke 轮都空转补摘 + 推 verify_failed 误导
                        // 告警。
                        CLAUDE_MANAGED_ENV_KEYS.iter().all(|k| {
                            env.get(*k).and_then(|v| v.as_str()).is_none_or(|s| {
                                !s.starts_with(kaya_core::gateway::config::PLACEHOLDER_PREFIX)
                                    && !s.starts_with(KAYA_MODEL_ALIAS_PREFIX)
                            })
                        })
                    });
                let picker_clean = obj
                    .get("modelPicker")
                    .and_then(|v| v.get("options"))
                    .and_then(|v| v.as_array())
                    .is_none_or(|rows| !rows.iter().any(is_kaya_picker_row));
                let model_clean = obj
                    .get("model")
                    .and_then(|v| v.as_str())
                    .is_none_or(|m| !m.starts_with(KAYA_MODEL_ALIAS_PREFIX));
                env_clean && picker_clean && model_clean
            }
            Err(_) => true,
        },
        "kimi-code" => match read_toml_table(&path) {
            Ok(table) => {
                let providers_clean = table
                    .get("providers")
                    .and_then(|v| v.as_table())
                    .is_none_or(|p| !p.contains_key(KIMI_PROVIDER_NAME));
                // 2026-10-19 全量目录 Task 11:apply 写全量候选,models 下是
                // 一批 kaya-switch/<slug> 条目 —— 任何一个残留都算脏(旧
                // 判定只查固定 main 一条,会漏摘)。
                let models_clean = table
                    .get("models")
                    .and_then(|v| v.as_table())
                    .is_none_or(|m| !m.keys().any(|k| k.starts_with("kaya-switch/")));
                let default_clean = table
                    .get("default_model")
                    .and_then(|v| v.as_str())
                    .is_none_or(|m| !m.starts_with("kaya-switch/"));
                providers_clean && models_clean && default_clean
            }
            Err(_) => true,
        },
        "opencode" => match read_json_object(&path) {
            Ok(obj) => {
                let provider_clean = obj
                    .get("provider")
                    .and_then(|v| v.as_object())
                    .is_none_or(|p| !p.contains_key(OPENCODE_PROVIDER_ID));
                let model_clean = obj
                    .get("model")
                    .and_then(|v| v.as_str())
                    .is_none_or(|m| !m.starts_with(KAYA_MODEL_ALIAS_PREFIX));
                // 2026-10-19(全量目录 Task 12):残留 kaya 门形态(`["kaya"]`)
                // 同样算脏 —— 判定口径与 opencode_unapply 的摘除清单一致
                // (unapply 在无快照 / 原不存在时摘的正是这个值;用户自有
                // 白名单值不会被误判)。
                let gate_clean = obj.get("enabled_providers")
                    != Some(&serde_json::json!([OPENCODE_PROVIDER_ID]));
                provider_clean && model_clean && gate_clean
            }
            Err(_) => true,
        },
        "codex" => match read_toml_table(&path) {
            Ok(profile) => {
                let provider_ptr = profile.get("model_provider").and_then(|v| v.as_str())
                    == Some(CODEX_PROVIDER_ID);
                let provider_block = profile
                    .get("model_providers")
                    .and_then(|v| v.as_table())
                    .is_some_and(|p| p.contains_key(CODEX_PROVIDER_ID));
                let catalog_ptr = profile
                    .get("model_catalog_json")
                    .and_then(|v| v.as_str())
                    .is_some_and(|p| p.ends_with(CODEX_CATALOG_FILE));
                !(provider_ptr || provider_block || catalog_ptr)
            }
            Err(_) => true,
        },
        _ => true,
    }
}

// home 解析($HOME / KIMI_CODE_HOME / CODEX_HOME 覆盖)在 kaya_core::agents::config::agent_home。

/// 一个 agent 的 status 取数路径:**先对该 agent 跑一次身份登记(顺带收敛悬空
/// 绑定)→ 读配置文件状态 → 填绑定 id 与「绑定条目在 keychain 里有没有 key」**。
///
/// `agents_model_config_get` 与 `agents_model_bind` 共用同一条路径(status 的
/// 形状与语义只允许有一处实现)。
///
/// **调用方不得持有 `STORE_LOCK`**:`adopt_binding_for` 自己取锁 —— `agents_model_bind`
/// 正是在 `mutate_library` 返回(锁已释放)之后才调它。
///
/// `mode`(§14.5,T11 review 收口):网关三态透传进登记(此前内部硬编码
/// `Disabled`,ForeignOwned 下登记里的悬空收敛会 un-apply 写配置)。
/// 返回第三元 = 登记是否改了 bindings(M-b:改动时命令层向 Active 网关
/// 重推路由快照)。
pub(crate) fn status_with_binding(
    base_home: &Path,
    agent_id: &str,
    region: crate::auth_region::Region,
    staging: bool,
    read_mode: impl Fn() -> crate::agent_model_sync::GatewaySyncMode,
) -> (
    Result<ModelConfigStatus, String>,
    Vec<crate::model_library::LogNote>,
    bool,
) {
    // 2026-09-10 复审 m3:登记排在读 status **之前** ——
    // `adopt_binding_for` 内部的悬空绑定收敛会 un-apply 该 agent 的
    // 配置,先读 status 拿到的是收敛前的陈旧快照(面板还显示着刚被
    // 摘掉的 kaya 端点 / key)。
    let mut notes = Vec::new();
    let mut binding = None;
    let mut bindings_changed = false;
    if let Ok(store) = crate::model_library::store_path() {
        // 2026-10-12 多账号:登记的三元组 key 比对要读 keychain,与下方
        // entry_key_present 同一个 service namespace。
        let keys = crate::model_library::keychain_store(region, staging);
        let (bound, adopted, changed) = crate::model_library::adopt_binding_for(
            &store, base_home, agent_id, &*keys, &read_mode,
        );
        binding = bound;
        notes = adopted;
        bindings_changed = changed;
    }
    let home = match agent_home(agent_id) {
        Ok(home) => home,
        Err(e) => return (Err(e), notes, bindings_changed),
    };
    // 2026-09-10 复审 M-1:读 status 失败也把 notes 一起带出去 ——
    // 上面的 adoption 可能已经 un-apply + 清绑定 + 落盘,那些痕迹
    // 不能因为「这次读 status 失败」而没有任何日志(早先这里用 `?`
    // 直接早退,notes 被整个丢掉)。
    let mut status = match get_status(agent_id, &home) {
        Ok(status) => status,
        Err(e) => return (Err(e), notes, bindings_changed),
    };
    if let Some(entry_id) = binding.as_deref() {
        // 「绑定条目的 key」查哪个 keychain 键名:默认按绑定目标 id 直查
        // (旧行为,库读不出的窄态不回归);v2 库能解析出 legacy 载体的
        // 归宿 provider 时改查 provider 级键名(2026-10-17 review M-8:
        // 迁移已把 key 搬到 `llm_api_key_<p_id>` 并删旧键,直查老 `m_`
        // id 会把「有 key」误报 false)。
        let mut key_target = entry_id.to_string();
        // §17.3/§17.5(2026-10-14):per-agent 开关状态 + 冲突徽标,随 status
        // 回传(只读复算,与 sync 裁决同一分类器;读不出来一律不亮徽标)。
        if let Ok(store_path) = crate::model_library::store_path() {
            if let Ok(store) = crate::model_library::load_library(&store_path) {
                let detail = crate::model_library::bindings_detail_of(&store);
                if let Some(b) = detail.get(agent_id) {
                    key_target = crate::model_library::binding_key_target(&store, b);
                    // Task 11(2026-10-16):绑定模型 id 随 status 回传(与
                    // entry_id 同源)—— 前端两级「默认模型」select 的当前值
                    // 由 entry_id(provider id)+ model_id 合成;legacy 载体
                    // 绑定 model_id 为 None(前端按协议首个启用覆盖模型近似
                    // 显示,正常读路径会被回填成新形状)。
                    status.model_id = b.model_id.clone();
                    status.via_gateway = b.via_gateway;
                    if b.via_gateway == Some(true) {
                        if let Ok(providers) = crate::model_library::providers_of(&store) {
                            let mut keys = crate::model_library::keychain_store(region, staging);
                            status.drift_conflict = crate::agent_model_sync::is_drift_conflict(
                                agent_id,
                                base_home,
                                b,
                                &providers,
                                &mut *keys,
                                read_mode().active(),
                            );
                        }
                    }
                }
            }
        }
        // keychain 读失败 → None(不阻断读 status:面板退化成「没有
        // 存在性信号」而不是整个卡片报错)。
        status.entry_key_present = crate::model_library::entry_key_present(
            &key_target,
            &mut *crate::model_library::keychain_store(region, staging),
        );
    }
    status.entry_id = binding;
    (Ok(status), notes, bindings_changed)
}

#[tauri::command]
pub async fn agents_model_config_get(
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::auth_tauri::AuthState>,
    agent_id: String,
) -> Result<ModelConfigStatus, String> {
    // 2026-09-10 agent 绑定 spec §3.2 / §4.3:读前先对该 agent 跑一次身份登记
    // (升级用户此前用「使用」配过、库里还没有绑定记录 —— 唯一匹配就认领),
    // 再把绑定 id 填进 status —— 面板的「使用中」由它判定,不再靠值猜。
    // 登记要的是**用户 home**(agent_model_sync 内部再按 KIMI_CODE_HOME /
    // CODEX_HOME 与 ~/.codex 解析),不能传 agent_home(codex)(那是 ~/.codex
    // 本身,再拼一次 .codex 就错了)。
    let base = crate::model_library::agent_base_home()?;
    crate::gateway_tauri::recover_app_gateway_for_external_access(&app, "agents_model_config_get")
        .await;
    // m2:绑定条目的 keychain key 是否存在 —— 前端 drift 判定要多看这一维
    // (配置文件里的明文 key 被外部改掉 / 清掉时,只比 base_url/model 看不出来)。
    let region = state.region();
    let staging = state.staging.load(std::sync::atomic::Ordering::Relaxed);
    let (result, notes) = tauri::async_runtime::spawn_blocking(move || {
        // 持库锁后取网关模式，登记改了绑定时重推路由快照。
        let (result, mut notes, changed) =
            status_with_binding(&base, &agent_id, region, staging, || {
                crate::gateway_tauri::snapshot_for_sync(&app)
            });
        if changed {
            let _ = crate::gateway_tauri::push_snapshot_after_mutate(&app, &mut notes);
        }
        (result, notes)
    })
    .await
    .map_err(|e| format!("agents_model_config_get join error: {e}"))?;
    // 日志先送达,再决定返回 / 抛错:失败路径上 adoption 已经做过的事
    // (悬空绑定收敛的 un-apply / 清绑定)必须留痕。
    crate::model_library::log_notes(notes).await;
    result
}

/// 若文件已存在且权限宽于 0o600，收紧到 0o600（2026-08-20 review C3：
/// 旧版本经 `std::fs::write` 落盘的 0644 配置/密钥文件会被读取路径
/// 顺带修正）。失败静默 —— 读取不因权限修正失败而中断。
/// 与 kaya-core `agents/config.rs::tighten_permissions` 同款实现。
#[cfg(unix)]
pub fn tighten_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(m) = std::fs::metadata(path) {
        if m.permissions().mode() & 0o777 != 0o600 {
            let mut perms = m.permissions();
            perms.set_mode(0o600);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
}

#[cfg(not(unix))]
pub fn tighten_permissions(_path: &Path) {}

#[cfg(test)]
pub(crate) fn strip_thinking_snapshot_evidence(root: &Path) {
    let mut snap = kaya_core::agents::config_snapshot::load_snapshot(root, "claude-code").unwrap();
    for key in CLAUDE_SUPPORTED_CAPABILITY_ENV_KEYS
        .iter()
        .copied()
        .chain([CLAUDE_EFFORT_ENV_KEY])
    {
        snap.keys.remove(&format!("env.{key}"));
    }
    snap.keys.remove(CLAUDE_EFFORT_SETTING_KEY);
    snap.last_applied_values.clear();
    kaya_core::agents::config_snapshot::write_snapshot(root, &snap).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(base: &str, key: &str, model: &str) -> ModelConfigApplyArgs {
        ModelConfigApplyArgs {
            base_url: base.into(),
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
        }
    }

    /// 显式清 key 的 apply(模型库那条条目已经没有 key 时同步传的形态:
    /// `api_key` 空 + `clear_api_key` 真)。
    fn clear_args(base: &str, model: &str) -> ModelConfigApplyArgs {
        ModelConfigApplyArgs {
            base_url: base.into(),
            api_key: String::new(),
            model: model.into(),
            clear_api_key: true,
            catalog_models: Vec::new(),
            default_alias: String::new(),
            claude_api_key_snapshot: None,

            managed_keys_restorable: true,
            replace_models: false,
            takeover_entries: None,
            model_display: None,
            enabled_providers_supported: false,
            codex_base_takeover: false,
        }
    }

    fn read_json_at(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// 全量投影行 fixture(Task 10):claude 的写入路径只消费 alias /
    /// display / context_window,其余字段取中性缺省。
    fn catalog_row(
        alias: &str,
        display: &str,
        context_window: Option<u64>,
    ) -> crate::agent_model_sync::CatalogProjectionRow {
        crate::agent_model_sync::CatalogProjectionRow {
            alias: alias.into(),
            upstream_model: String::new(),
            codex_native: false,
            codex_max_context_window: None,
            display: display.into(),
            context_window,
            max_output_tokens: None,
            vision: true,
            adapter: None,
            priority: 0,
            display_name: None,
            capabilities: vec!["tool_use".to_string()],
            vision_effective: true,
            thinking_efforts: Vec::new(),
            thinking_default: None,
        }
    }

    /// 2026-10-19(全量目录 Task 10):网关形态的 picker 写**全量投影**
    /// (`args.catalog_models`,绑定模型置顶;spec §7.1);tier 路由值指向
    /// `args.default_alias`、显示名指向绑定显示名、上下文取默认模型的
    /// 元数据(缺席回退共享常量)。
    #[test]
    fn claude_unproven_cleanup_warning_is_content_free_and_deduplicated() {
        let home = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            warn_unproven_claude_cleanup(home.path(), "missing_snapshot", 2);
        }
        let dir = home.path().join(".kaya/logs");
        let file = std::fs::read_dir(dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let text = std::fs::read_to_string(file).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("missing_snapshot") && text.contains("key_count"));
        assert!(!text.contains(home.path().to_str().unwrap()));
    }

    #[test]
    fn claude_legacy_snapshot_missing_context_records_real_apply_and_revokes() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".kaya");
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{}").unwrap();
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, false)
            .unwrap();
        let mut snap =
            kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
        snap.keys.remove("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS");
        kaya_core::agents::config_snapshot::write_snapshot(&root, &snap).unwrap();
        let mut a = args(
            "http://127.0.0.1:19737",
            "kayagw_claude-code_x",
            "kaya/test",
        );
        a.default_alias = "kaya/test".into();
        a.catalog_models = vec![catalog_row("kaya/test", "test", Some(1_048_576))];
        apply_config("claude-code", home.path(), &a).unwrap();
        let snap = kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
        assert_eq!(
            snap.last_applied_values
                .get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                .map(String::as_str),
            Some("1048576")
        );
        crate::agent_model_sync::unapply_agent("claude-code", home.path()).unwrap();
        assert!(read_json_at(&path)["env"]
            .get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
            .is_none());
    }

    #[test]
    fn claude_flag_revoke_retries_after_unapply_written_and_restore_failed() {
        for original in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let root = home.path().join(".kaya");
            let path = config_path_for("claude-code", home.path()).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                &path,
                serde_json::json!({"modelPicker":{"replaceBuiltInOptions":original}}).to_string(),
            )
            .unwrap();
            kaya_core::agents::config_snapshot::capture_if_needed(
                &root,
                "claude-code",
                &path,
                false,
            )
            .unwrap();
            std::fs::write(&path,serde_json::json!({"env":{"ANTHROPIC_AUTH_TOKEN":"kayagw_claude-code_x"},"modelPicker":{"replaceBuiltInOptions":true}}).to_string()).unwrap();
            assert!(unapply_config("claude-code", home.path()).unwrap());
            assert!(read_json_at(&path)["env"]
                .get("ANTHROPIC_AUTH_TOKEN")
                .is_none());
            // 真实 unapply 已写盘；让下一步 write_atomic 确定失败。
            let blocked = path.with_extension("kaya-tmp");
            std::fs::create_dir(&blocked).unwrap();
            assert!(kaya_core::agents::config_snapshot::restore_snapshot_merged(
                &root,
                "claude-code",
                &path
            )
            .is_err());
            assert!(
                kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").is_some()
            );
            std::fs::remove_dir(&blocked).unwrap();
            crate::agent_model_sync::unapply_agent("claude-code", home.path()).unwrap();
            let after = read_json_at(&path);
            assert_eq!(after["modelPicker"]["replaceBuiltInOptions"], original);
            assert!(
                kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").is_none()
            );
            crate::agent_model_sync::unapply_agent("claude-code", home.path()).unwrap();
            assert_eq!(read_json_at(&path), after);
        }
    }

    #[test]
    fn claude_flag_user_edit_or_deletion_is_preserved() {
        for current in [None, Some(false)] {
            let home = tempfile::tempdir().unwrap();
            let root = home.path().join(".kaya");
            let path = config_path_for("claude-code", home.path()).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, r#"{"modelPicker":{"replaceBuiltInOptions":true}}"#).unwrap();
            kaya_core::agents::config_snapshot::capture_if_needed(
                &root,
                "claude-code",
                &path,
                false,
            )
            .unwrap();
            let obj = current
                .map(|v| serde_json::json!({"modelPicker":{"replaceBuiltInOptions":v}}))
                .unwrap_or(serde_json::json!({}));
            std::fs::write(&path, obj.to_string()).unwrap();
            crate::agent_model_sync::unapply_agent("claude-code", home.path()).unwrap();
            assert_eq!(
                read_json_at(&path)["modelPicker"].get("replaceBuiltInOptions"),
                current.map(serde_json::Value::Bool).as_ref()
            );
        }
    }

    #[test]
    fn kimi_effort_normalizes_once_and_preserves_acceptance() {
        assert_eq!(kimi_default_effort(Some(&" HIGH ".to_string())), "high");
        assert_eq!(
            kimi_support_efforts(&[" HIGH ".into(), "high".into(), "unknown".into()]),
            vec!["high"]
        );
        // 共享模型词表扩到 ultra 不得顺带扩大 Kimi 的原生能力面。
        assert!(!kimi_effort_allowed("ultra"));
        assert_eq!(
            kimi_support_efforts(&["low".into(), "ultra".into()]),
            vec!["low"]
        );
        assert_eq!(kimi_default_effort(Some(&"ultra".to_string())), "");
    }

    #[test]
    fn ultra_is_not_written_into_other_agents_native_config() {
        let home = tempfile::tempdir().unwrap();
        let row = crate::agent_model_sync::CatalogProjectionRow {
            alias: "kaya/deepseek-chat".into(),
            upstream_model: String::new(),
            codex_native: false,
            codex_max_context_window: None,
            display: "Deepseek (deepseek-chat)".into(),
            context_window: Some(131_072),
            max_output_tokens: Some(8_192),
            vision: true,
            adapter: None,
            priority: 0,
            display_name: None,
            capabilities: vec!["tool_use".into(), "thinking".into()],
            vision_effective: true,
            thinking_efforts: vec!["low".into(), "ultra".into()],
            thinking_default: Some("ultra".into()),
        };
        let rows = vec![row];

        let mut kimi_args = args(
            "http://127.0.0.1:19737",
            "kayagw_kimi-code_x",
            "kaya/deepseek-chat",
        );
        kimi_args.default_alias = "kaya/deepseek-chat".into();
        kimi_args.catalog_models = rows.clone();
        apply_config("kimi-code", home.path(), &kimi_args).unwrap();
        let kimi_path = config_path_for("kimi-code", home.path()).unwrap();
        let kimi = read_toml_at(&kimi_path);
        let entry = &kimi["models"]["kaya-switch/deepseek-chat"];
        assert_eq!(entry["support_efforts"].as_array().unwrap().len(), 1);
        assert_eq!(entry["support_efforts"][0].as_str(), Some("low"));
        assert!(entry.get("default_effort").is_none());
        assert!(kimi_models_covers(
            home.path(),
            "kaya/deepseek-chat",
            "kaya/deepseek-chat",
            &rows,
        ));

        let mut opencode_args = args(
            "http://127.0.0.1:19737",
            "kayagw_opencode_x",
            "kaya/deepseek-chat",
        );
        opencode_args.default_alias = "kaya/deepseek-chat".into();
        opencode_args.catalog_models = rows.clone();
        apply_config("opencode", home.path(), &opencode_args).unwrap();
        let opencode_path = config_path_for("opencode", home.path()).unwrap();
        let opencode = read_json_at(&opencode_path);
        assert!(opencode["provider"]["kaya"]["models"]["deepseek-chat"]
            .get("options")
            .and_then(|options| options.get("reasoningEffort"))
            .is_none());
        assert!(opencode_models_covers(
            home.path(),
            "kaya/deepseek-chat",
            &rows,
            OpencodeGateCheck::NotApplicable,
        ));
    }

    #[test]
    fn opencode_default_effort_uses_its_own_closed_set() {
        assert_eq!(
            opencode_default_effort(Some(&"high".to_string())),
            Some("high".into())
        );
        assert_eq!(opencode_default_effort(Some(&"ultra".to_string())), None);
        assert_eq!(opencode_default_effort(Some(&"unknown".to_string())), None);
    }

    #[test]
    fn claude_flag_only_snapshot_never_authorizes_unproven_connection_keys() {
        for original in [None, Some(false), Some(true)] {
            let home = tempfile::tempdir().unwrap();
            let root = home.path().join(".kaya");
            let path = config_path_for("claude-code", home.path()).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "{}").unwrap();
            kaya_core::agents::config_snapshot::capture_if_needed(
                &root,
                "claude-code",
                &path,
                false,
            )
            .unwrap();
            let mut snap =
                kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
            snap.keys.clear();
            snap.keys.insert(
                "modelPicker.replaceBuiltInOptions".into(),
                original.map(serde_json::Value::Bool),
            );
            kaya_core::agents::config_snapshot::write_snapshot(&root, &snap).unwrap();
            let current = serde_json::json!({"env":{"ANTHROPIC_BASE_URL":"https://user.example", "ANTHROPIC_AUTH_TOKEN":"user-secret"},"modelPicker":{"replaceBuiltInOptions":true}});
            std::fs::write(&path, current.to_string()).unwrap();
            crate::agent_model_sync::unapply_agent("claude-code", home.path()).unwrap();
            let after = read_json_at(&path);
            assert_eq!(after["env"], current["env"]);
            assert_eq!(
                after["modelPicker"].get("replaceBuiltInOptions"),
                original.map(serde_json::Value::Bool).as_ref()
            );
            crate::agent_model_sync::unapply_agent("claude-code", home.path()).unwrap();
            assert_eq!(read_json_at(&path), after);
        }
        for shape in ["missing", "corrupt", "unknown"] {
            let home = tempfile::tempdir().unwrap();
            let root = home.path().join(".kaya");
            let path = config_path_for("claude-code", home.path()).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let current = serde_json::json!({"env":{"ANTHROPIC_BASE_URL":"https://user.example","ANTHROPIC_AUTH_TOKEN":"user-secret","CLAUDE_CODE_EFFORT_LEVEL":"high"},"modelPicker":{"replaceBuiltInOptions":true}});
            std::fs::write(&path, current.to_string()).unwrap();
            if shape != "missing" {
                kaya_core::agents::config_snapshot::capture_if_needed(
                    &root,
                    "claude-code",
                    &path,
                    true,
                )
                .unwrap();
                if shape == "corrupt" {
                    std::fs::write(
                        kaya_core::agents::config_snapshot::snapshot_path(&root, "claude-code"),
                        "invalid",
                    )
                    .unwrap();
                }
            }
            crate::agent_model_sync::unapply_agent("claude-code", home.path()).unwrap();
            assert_eq!(read_json_at(&path), current, "{shape}");
        }
    }

    #[test]
    fn codex_profile_projection_owns_only_effort() {
        let mut profile: toml::Table = toml::from_str(
            "model_reasoning_effort = 'high'\nnotify = ['notify']\n[tui]\nstatus_line = ['model']",
        )
        .unwrap();
        assert!(codex_strip_profile_projection(&mut profile));
        assert!(profile.contains_key("notify") && profile.contains_key("tui"));
        assert!(!codex_strip_profile_projection(&mut profile));
    }

    #[test]
    fn claude_apply_writes_all_catalog_models_and_tiers() {
        let home = tempfile::tempdir().unwrap();
        let mut a = args(
            "http://127.0.0.1:4567",
            "kayagw_claude-code_test",
            "kaya/b1",
        );
        a.catalog_models = vec![
            catalog_row("kaya/b1", "Bound (b1)", Some(200_000)),
            catalog_row("kaya/o1", "Other (o1)", None),
        ];
        a.default_alias = "kaya/b1".into();
        a.replace_models = true;
        a.model_display = Some("Bound (b1)".into());
        apply_config("claude-code", home.path(), &a).unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        let cfg = read_json_at(&path);
        let opts = cfg["modelPicker"]["options"].as_array().unwrap();
        assert_eq!(opts.len(), 2, "全量投影逐行落 picker: {opts:?}");
        assert_eq!(opts[0]["model"], "kaya/b1");
        assert_eq!(opts[0]["label"], "Bound (b1)");
        assert_eq!(opts[1]["model"], "kaya/o1");
        assert_eq!(opts[1]["label"], "Other (o1)");
        let env = &cfg["env"];
        assert_eq!(env["ANTHROPIC_MODEL"], "kaya/b1");
        assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL"], "kaya/b1");
        assert_eq!(env["ANTHROPIC_DEFAULT_SONNET_MODEL"], "kaya/b1");
        assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "kaya/b1");
        assert_eq!(env["ANTHROPIC_SMALL_FAST_MODEL"], "kaya/b1");
        assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME"], "Bound (b1)");
        assert_eq!(
            env["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "200000",
            "默认模型的上下文元数据优先于共享回退常量"
        );
    }

    fn read_toml_at(path: &Path) -> toml::Table {
        toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn kaya_marks_cleared_claude() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let path = kaya_core::agents::config::config_path_for("claude-code", home).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // 脏:占位 token + 别名 + kaya picker 行
        std::fs::write(&path, r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"kayagw_claude-code_x","ANTHROPIC_MODEL":"kaya/m_1"},"modelPicker":{"options":[{"model":"kaya/m_1","description":"Custom model · configured by kaya"}]},"model":"kaya/m_1"}"#).unwrap();
        assert!(!kaya_marks_cleared("claude-code", home));
        // 干净:用户自有值(含第三方网关)不误判
        std::fs::write(&path, r#"{"env":{"ANTHROPIC_BASE_URL":"https://old-gw.example","ANTHROPIC_AUTH_TOKEN":"sk-user-own"},"model":"claude-opus-4-1"}"#).unwrap();
        assert!(kaya_marks_cleared("claude-code", home));
        // 2026-10-15 发版 review round-2:用户自有的**非托管** env 键值带
        // kayagw_ / kaya/ 前缀不判脏(此前扫全部 env 值,恒 false 导致
        // Revoke 轮空转补摘 + verify_failed 误导告警);托管键带 kaya 值
        // 仍判脏。
        std::fs::write(&path, r#"{"env":{"MY_OWN_GATEWAY":"kaya/custom","OTHER":"kayagw_user_own"},"model":"claude-opus-4-1"}"#).unwrap();
        assert!(
            kaya_marks_cleared("claude-code", home),
            "非托管键的 kaya 前缀值不判脏"
        );
        std::fs::write(
            &path,
            r#"{"env":{"MY_OWN_GATEWAY":"kaya/custom","ANTHROPIC_MODEL":"kaya/m_1"}}"#,
        )
        .unwrap();
        assert!(
            !kaya_marks_cleared("claude-code", home),
            "托管键的 kaya 值仍判脏"
        );
        // 文件不存在也算干净
        std::fs::remove_file(&path).unwrap();
        assert!(kaya_marks_cleared("claude-code", home));
    }

    #[test]
    fn unsupported_agent_reports_unsupported() {
        let home = tempfile::tempdir().unwrap();
        let s = get_status("my-agent", home.path()).unwrap();
        assert!(!s.supported);
        assert!(s.config_path.is_none());
        assert!(apply_config("my-agent", home.path(), &args("https://x", "k", "m")).is_err());
    }

    /// §14.1 期望形态:loopback + kaya/ 别名 → "gateway";有端点值 → "direct"。
    #[test]
    fn gateway_form_detection_and_alias_extraction() {
        // 别名提取的三要素:loopback base_url + 数字端口 + kaya/ 前缀 model。
        assert_eq!(
            gateway_alias_entry_id("http://127.0.0.1:19737", "kaya/m_ab12cd34"),
            Some("m_ab12cd34")
        );
        assert_eq!(
            gateway_alias_entry_id("http://127.0.0.1:19737/v1", "kaya/m_ab12cd34"),
            Some("m_ab12cd34")
        );
        for (b, m) in [
            ("https://api.deepseek.com/v1", "kaya/m_ab12cd34"), // 非 loopback
            ("http://127.0.0.1:19737", "deepseek-chat"),        // 无 kaya/ 前缀
            ("http://127.0.0.1:19737", "kaya/"),                // 空 id
            ("http://127.0.0.1:abc", "kaya/m_ab12cd34"),        // 非数字端口
            ("http://127.0.0.1:19737x", "kaya/m_ab12cd34"),     // 端口段粘连
            ("http://localhost:19737", "kaya/m_ab12cd34"),      // 非 127.0.0.1 字面量
        ] {
            assert_eq!(gateway_alias_entry_id(b, m), None, "{b} {m}");
        }
        // form 三值:gateway / direct / None。
        assert_eq!(
            config_form(Some("http://127.0.0.1:19737"), Some("kaya/m_x")).as_deref(),
            Some("gateway")
        );
        assert_eq!(
            config_form(Some("https://api.deepseek.com/v1"), Some("deepseek-chat")).as_deref(),
            Some("direct")
        );
        // 用户自己的 loopback 端点(本地代理)model 不带 kaya/ → direct,不误判。
        assert_eq!(
            config_form(Some("http://127.0.0.1:11434"), Some("qwen3")).as_deref(),
            Some("direct")
        );
        assert_eq!(config_form(None, None), None);
    }

    // 别名后缀段 → (provider, model) 归一的认领侧语义已由
    // `agent_model_sync::resolve_alias_segment_v2` 的单测覆盖(v1
    // `resolve_alias_segment` 与其双查契约测试随 Task 9 退役删除)。

    /// 网关形态配置经 get_status 读出 form = "gateway"(四家共用一个
    /// status_from_parts,抽 claude 与 kimi 两家验证)。
    #[test]
    fn get_status_reports_gateway_form() {
        let home = tempfile::tempdir().unwrap();
        apply_config(
            "claude-code",
            home.path(),
            &args(
                "http://127.0.0.1:19737",
                "kayagw_claude-code_abc",
                "kaya/m_ab12cd34",
            ),
        )
        .unwrap();
        let s = get_status("claude-code", home.path()).unwrap();
        assert_eq!(s.form.as_deref(), Some("gateway"));
        apply_config(
            "kimi-code",
            home.path(),
            &args(
                "http://127.0.0.1:19737",
                "kayagw_kimi-code_abc",
                "kaya/m_ab12cd34",
            ),
        )
        .unwrap();
        let s = get_status("kimi-code", home.path()).unwrap();
        assert_eq!(s.form.as_deref(), Some("gateway"));
        // 直连形态 → direct;空配置 → None。
        apply_config(
            "kimi-code",
            home.path(),
            &args("https://api.kimi.com/coding/v1", "sk-1", "kimi-for-coding"),
        )
        .unwrap();
        assert_eq!(
            get_status("kimi-code", home.path())
                .unwrap()
                .form
                .as_deref(),
            Some("direct")
        );
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(get_status("kimi-code", empty.path()).unwrap().form, None);
    }

    #[test]
    fn claude_roundtrip_preserves_unknown_fields_and_backs_up() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".claude").join("settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"permissions":{"allow":["Bash(ls*)"]},"env":{"FOO":"bar"}}"#,
        )
        .unwrap();

        apply_config(
            "claude-code",
            home.path(),
            &args("https://relay.example/v1", "sk-1", "claude-sonnet-4"),
        )
        .unwrap();

        let s = get_status("claude-code", home.path()).unwrap();
        assert_eq!(s.base_url.as_deref(), Some("https://relay.example/v1"));
        assert_eq!(s.model.as_deref(), Some("claude-sonnet-4"));
        assert!(s.has_api_key);

        let text = std::fs::read_to_string(&path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        // 未知字段保留
        assert_eq!(v["permissions"]["allow"][0], "Bash(ls*)");
        assert_eq!(v["env"]["FOO"], "bar");
        assert_eq!(v["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-1");
        // 备份生成
        assert!(home
            .path()
            .join(".claude")
            .join("settings.json.bak")
            .exists());
    }

    #[test]
    fn claude_empty_api_key_keeps_existing_auth() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"sk-old"}}"#).unwrap();
        apply_config("claude-code", home.path(), &args("https://x/v1", "", "m1")).unwrap();
        let s = get_status("claude-code", home.path()).unwrap();
        assert!(s.has_api_key);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-old");
    }

    #[test]
    fn claude_apply_maps_tiers_and_registers_picker_row() {
        // 2026-09-09:Claude Code 2.1.x 的模型元数据来自内置 catalog,
        // 自定义模型(如 deepseek-v4-flash)不在其中,与 codex 同类三连:
        // picker 选档把 claude-* 发往第三方端点(404)、启动报
        // unrecognized-model 通知且 auto-compact 按 200k 假定窗口执行、
        // /model 列表找不到自定义模型。apply 必须补齐 tier 映射 +
        // 后台小模型 + 保守窗口 + modelPicker 行。
        let home = tempfile::tempdir().unwrap();
        apply_config(
            "claude-code",
            home.path(),
            &args(
                "https://api.deepseek.com/anthropic",
                "sk-1",
                "deepseek-v4-flash",
            ),
        )
        .unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let env = &v["env"];
        assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL"], "deepseek-v4-flash");
        assert_eq!(env["ANTHROPIC_DEFAULT_SONNET_MODEL"], "deepseek-v4-flash");
        assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "deepseek-v4-flash");
        assert_eq!(
            env["ANTHROPIC_DEFAULT_OPUS_MODEL_NAME"],
            "deepseek-v4-flash"
        );
        assert_eq!(
            env["ANTHROPIC_DEFAULT_SONNET_MODEL_NAME"],
            "deepseek-v4-flash"
        );
        assert_eq!(
            env["ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME"],
            "deepseek-v4-flash"
        );
        assert_eq!(env["ANTHROPIC_SMALL_FAST_MODEL"], "deepseek-v4-flash");
        assert_eq!(env["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "128000");
        let rows = v["modelPicker"]["options"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["model"], "deepseek-v4-flash");
        assert_eq!(rows[0]["label"], "deepseek-v4-flash");
        assert_eq!(rows[0]["behavesAs"], CLAUDE_BEHAVES_AS_MODEL);
    }

    #[test]
    fn claude_apply_replaces_kaya_picker_row_but_keeps_user_rows() {
        // 连续切换模型:旧 kaya 行被替换,用户手写行保留;
        // replaceBuiltInOptions 归 kaya 托管,apply 一律写 true(spec
        // §3.1;用户接管前的原值由 Phase A 快照在撤除时恢复)。
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"modelPicker":{"options":[{"model":"my-own","label":"mine"}],"replaceBuiltInOptions":true}}"#,
        )
        .unwrap();
        apply_config(
            "claude-code",
            home.path(),
            &args("https://x/v1", "k", "model-a"),
        )
        .unwrap();
        apply_config(
            "claude-code",
            home.path(),
            &args("https://x/v1", "k", "model-b"),
        )
        .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let rows = v["modelPicker"]["options"].as_array().unwrap();
        let models: Vec<&str> = rows.iter().filter_map(|r| r["model"].as_str()).collect();
        assert_eq!(rows.len(), 2);
        assert!(models.contains(&"my-own"));
        assert!(!models.contains(&"model-a"));
        assert!(models.contains(&"model-b"));
        // kaya 行排在最前
        assert_eq!(rows[0]["model"], "model-b");
        assert_eq!(v["modelPicker"]["replaceBuiltInOptions"], true);
    }

    /// §19(2026-10-14)+ Task 10:网关形态(model 是 `kaya/<slug>` 别名)的
    /// 显示面 —— tier `_NAME` 与 picker 行 label 用条目显示名(不再是
    /// 不透明 alias);tier `_MODEL` / SMALL_FAST 是默认模型别名(路由值);
    /// `catalog_models` 全量投影逐行加 picker 行(alias 互不相同,能活过
    /// claude-code picker 的行去重)。
    #[test]
    fn claude_apply_gateway_form_uses_display_name_and_catalog_rows() {
        let home = tempfile::tempdir().unwrap();
        let mut a = args(
            "http://127.0.0.1:19737",
            "kayagw_claude-code_x",
            "kaya/m_bound01",
        );
        a.model_display = Some("Deepseek".into());
        a.default_alias = "kaya/m_bound01".into();
        a.catalog_models = vec![
            catalog_row("kaya/m_bound01", "Deepseek", None),
            catalog_row("kaya/m_extra001", "GLM", None),
            catalog_row("kaya/m_extra002", "Kimi 编程套餐", None),
        ];
        apply_config("claude-code", home.path(), &a).unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let env = &v["env"];
        // 路由值保持别名。
        assert_eq!(env["ANTHROPIC_MODEL"], "kaya/m_bound01");
        assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL"], "kaya/m_bound01");
        assert_eq!(env["ANTHROPIC_SMALL_FAST_MODEL"], "kaya/m_bound01");
        // 显示名是条目名。
        assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL_NAME"], "Deepseek");
        assert_eq!(env["ANTHROPIC_DEFAULT_SONNET_MODEL_NAME"], "Deepseek");
        assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME"], "Deepseek");
        // picker:绑定行置顶 + 两条投影行,全带 kaya 标记(un-apply 可摘除)。
        let rows = v["modelPicker"]["options"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["model"], "kaya/m_bound01");
        assert_eq!(rows[0]["label"], "Deepseek");
        assert_eq!(rows[1]["model"], "kaya/m_extra001");
        assert_eq!(rows[1]["label"], "GLM");
        assert_eq!(rows[2]["model"], "kaya/m_extra002");
        assert_eq!(rows[2]["label"], "Kimi 编程套餐");
        for row in rows {
            assert!(is_kaya_picker_row(row), "投影行必须带 kaya 标记: {row}");
            assert_eq!(row["behavesAs"], CLAUDE_BEHAVES_AS_MODEL);
        }
    }

    /// Task 10:alias 去重 + 绑定行永远第一 —— 投影里重复 alias 只写一行
    /// (绑定行优先),绑定行即使被投影排到后面也仍在 picker 首位。
    #[test]
    fn claude_apply_dedupes_catalog_aliases_and_keeps_bound_first() {
        let home = tempfile::tempdir().unwrap();
        let mut a = args("http://127.0.0.1:19737", "kayagw_claude-code_x", "kaya/b1");
        a.default_alias = "kaya/b1".into();
        a.catalog_models = vec![
            catalog_row("kaya/o1", "Other", None),
            catalog_row("kaya/b1", "Bound", None),
            catalog_row("kaya/o1", "Other 重复", None),
            catalog_row("kaya/o2", "Third", None),
        ];
        apply_config("claude-code", home.path(), &a).unwrap();
        let v = read_json_at(&config_path_for("claude-code", home.path()).unwrap());
        let models: Vec<&str> = v["modelPicker"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["model"].as_str())
            .collect();
        assert_eq!(models, vec!["kaya/b1", "kaya/o1", "kaya/o2"]);
    }

    #[test]
    fn claude_omits_unknown_context_when_gateway_has_no_metadata() {
        let home = tempfile::tempdir().unwrap();
        let mut a = args("http://127.0.0.1:19737", "kayagw_claude-code_x", "kaya/m_b");
        a.default_alias = "kaya/m_b".into();
        a.catalog_models = vec![catalog_row("kaya/m_b", "B", None)];
        apply_config("claude-code", home.path(), &a).unwrap();
        let v = read_json_at(&config_path_for("claude-code", home.path()).unwrap());
        assert!(v["env"].get(CLAUDE_CONTEXT_ENV_KEY).is_none());
        assert!(claude_picker_covers(
            home.path(),
            &a.model,
            None,
            &a.catalog_models
        ));
    }

    #[test]
    fn claude_clears_only_proven_context_after_metadata_disappears() {
        use kaya_core::agents::config_snapshot::capture_if_needed;
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".kaya");
        let path = config_path_for("claude-code", home.path()).unwrap();
        capture_if_needed(&root, "claude-code", &path, false).unwrap();

        let mut args = args(
            "http://127.0.0.1:19737",
            "kayagw_claude-code_x",
            "kaya/main",
        );
        args.catalog_models = vec![catalog_row("kaya/main", "Main", Some(1_000_000))];
        apply_config("claude-code", home.path(), &args).unwrap();
        assert_eq!(
            read_json_at(&path)["env"][CLAUDE_CONTEXT_ENV_KEY],
            "1000000"
        );
        args.catalog_models[0].context_window = None;
        assert!(!claude_picker_covers(
            home.path(),
            &args.model,
            None,
            &args.catalog_models
        ));
        apply_config("claude-code", home.path(), &args).unwrap();
        let mut config = read_json_at(&path);
        assert!(config["env"].get(CLAUDE_CONTEXT_ENV_KEY).is_none());
        assert_eq!(config["env"]["ANTHROPIC_MODEL"], "kaya/main");

        config["env"][CLAUDE_CONTEXT_ENV_KEY] = "180000".into();
        std::fs::write(&path, config.to_string()).unwrap();
        apply_config("claude-code", home.path(), &args).unwrap();
        assert_eq!(read_json_at(&path)["env"][CLAUDE_CONTEXT_ENV_KEY], "180000");
    }

    #[test]
    fn claude_uses_and_restores_explicit_fast_model_when_eligible() {
        use kaya_core::agents::config_snapshot::{capture_if_needed, restore_snapshot_merged};
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".kaya");
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"env":{"ANTHROPIC_DEFAULT_HAIKU_MODEL":"fast-fixture"}}"#,
        )
        .unwrap();
        capture_if_needed(&root, "claude-code", &path, false).unwrap();

        let mut args = args(
            "http://127.0.0.1:19737",
            "kayagw_claude-code_x",
            "kaya/main",
        );
        let mut main = catalog_row("kaya/main", "Main", Some(1_000_000));
        main.capabilities.push("thinking".into());
        let mut fast = catalog_row("kaya/fast", "Fast", Some(200_000));
        fast.upstream_model = "fast-fixture".into();
        args.catalog_models = vec![main, fast];
        apply_config("claude-code", home.path(), &args).unwrap();
        let env = &read_json_at(&path)["env"];
        assert_eq!(env["ANTHROPIC_MODEL"], "kaya/main[1m]");
        assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "kaya/fast");
        assert_eq!(env["ANTHROPIC_SMALL_FAST_MODEL"], "kaya/fast");
        assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME"], "Fast");
        assert!(env
            .get("ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES")
            .is_none());
        assert!(claude_picker_covers(
            home.path(),
            &args.model,
            None,
            &args.catalog_models
        ));

        args.catalog_models.pop();
        assert!(!claude_picker_covers(
            home.path(),
            &args.model,
            None,
            &args.catalog_models
        ));
        apply_config("claude-code", home.path(), &args).unwrap();
        assert_eq!(
            read_json_at(&path)["env"]["ANTHROPIC_SMALL_FAST_MODEL"],
            "kaya/main[1m]"
        );
        claude_unapply(home.path()).unwrap();
        restore_snapshot_merged(&root, "claude-code", &path).unwrap();
        assert_eq!(
            read_json_at(&path)["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"],
            "fast-fixture"
        );
    }

    /// Task 10:`--settings` 启动隔离文件的生命周期 —— boot 兜底写 `{}`
    /// (缺失 / 空 / 内容坏),合法内容绝不 clobber;apply 写与 user settings
    /// 同款的 `env` + `modelPicker` + `effortLevel`(其它用户设置不复制);Revoke 复位 `{}`
    /// 且不删除(`--settings` 路径必须始终存在)。
    #[test]
    fn claude_launch_settings_file_is_created_empty_and_rewritten() {
        let home = tempfile::tempdir().unwrap();
        let path = claude_launch_settings_path(home.path());
        // 缺失 → boot 兜底写 {}。
        ensure_claude_launch_settings(home.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "{}");
        // 合法对象 → 原样不动(绝不 clobber 上一轮 apply 的真实内容)。
        std::fs::write(&path, r#"{"env":{"FOO":"bar"}}"#).unwrap();
        ensure_claude_launch_settings(home.path()).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("FOO"));
        // 内容坏(非 JSON / 非对象 / 空白)→ 重建为 {}。
        for bad in ["not json", "[1,2]", "   ", ""] {
            std::fs::write(&path, bad).unwrap();
            ensure_claude_launch_settings(home.path()).unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap().trim(),
                "{}",
                "坏内容 {bad:?} 必须重建"
            );
        }

        // apply:隔离文件只镜像 user settings 的 env + modelPicker 两块。
        let user_path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(user_path.parent().unwrap()).unwrap();
        std::fs::write(&user_path, r#"{"permissions":{"allow":["Bash(ls*)"]}}"#).unwrap();
        let mut a = args("http://127.0.0.1:19737", "kayagw_claude-code_x", "kaya/m_b");
        a.default_alias = "kaya/m_b".into();
        a.model_display = Some("Deepseek".into());
        a.catalog_models = vec![
            catalog_row("kaya/m_b", "Deepseek", None),
            catalog_row("kaya/m_o1", "Other", None),
        ];
        apply_config("claude-code", home.path(), &a).unwrap();
        let root = home.path().join(".kaya");
        kaya_core::agents::config_snapshot::capture_if_needed(
            &root,
            "claude-code",
            &user_path,
            true,
        )
        .unwrap();
        kaya_core::agents::config_snapshot::record_applied_values(
            &root,
            "claude-code",
            [(
                "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS".to_string(),
                DEFAULT_CONTEXT_WINDOW_TOKENS.to_string(),
            )]
            .into_iter()
            .collect(),
        )
        .unwrap();
        let body: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let keys: Vec<&String> = body.as_object().unwrap().keys().collect();
        assert_eq!(keys, vec!["env", "modelPicker"], "只含 env + modelPicker");
        assert_eq!(body["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:19737");
        assert_eq!(body["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "kaya/m_b");
        assert_eq!(
            body["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME"],
            "Deepseek"
        );
        assert_eq!(body["modelPicker"]["replaceBuiltInOptions"], true);
        let models: Vec<&str> = body["modelPicker"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["model"].as_str())
            .collect();
        assert_eq!(models, vec!["kaya/m_b", "kaya/m_o1"]);
        // 与 user settings 的 env / modelPicker 逐字相同(同款内容)。
        let user = read_json_at(&user_path);
        assert_eq!(body["env"], user["env"]);
        assert_eq!(body["modelPicker"], user["modelPicker"]);

        // Revoke:隔离文件复位 `{}`(不删除),user settings 只摘 kaya 键。
        assert!(unapply_config("claude-code", home.path()).unwrap());
        assert!(path.exists(), "--settings 路径必须始终存在");
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "{}");
        let user = read_json_at(&user_path);
        assert_eq!(user["permissions"]["allow"][0], "Bash(ls*)");
        assert!(user.get("env").is_none() || user["env"].as_object().unwrap().is_empty());

        // user settings 已干净而隔离文件残留 kaya 内容(写盘顺序窗口 /
        // 手工清配置)→ un-apply 同样必须复位隔离文件(否则 kaya 启动的
        // claude 仍指着已关停的网关)。
        std::fs::write(
            &path,
            r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:19737"}}"#,
        )
        .unwrap();
        assert!(unapply_config("claude-code", home.path()).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "{}");
        // 已是 {} + user settings 无 kaya 键 → 幂等零改动。
        assert!(!unapply_config("claude-code", home.path()).unwrap());
    }

    /// Task 10:隔离文件含占位 token,必须 0o600(目录 0o700)。
    #[cfg(unix)]
    #[test]
    fn claude_launch_settings_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        ensure_claude_launch_settings(home.path()).unwrap();
        let path = claude_launch_settings_path(home.path());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "隔离文件必须 0o600");
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "隔离文件目录必须 0o700");
    }

    /// 2026-10-20(最终评审 triage 2):kimi / opencode 的第二维读回判定
    /// 矩阵 —— 少一条、多一条、条目被改坏、default_model 指错,都必须判
    /// false(触发 apply 重写自愈);覆盖住才算一致。
    #[test]
    fn kimi_and_opencode_models_covers_matrix() {
        let home = tempfile::tempdir().unwrap();
        let kimi_rows = vec![
            catalog_row("kaya/m_b", "Bound", None),
            catalog_row("kaya/m_o", "Other", None),
        ];

        // ── kimi ──
        let mut k = args("http://127.0.0.1:19737", "kayagw_kimi-code_x", "kaya/m_b");
        k.default_alias = "kaya/m_b".into();
        k.catalog_models = kimi_rows.clone();
        apply_config("kimi-code", home.path(), &k).unwrap();
        assert!(kimi_models_covers(
            home.path(),
            "kaya/m_b",
            "kaya/m_b",
            &kimi_rows
        ));

        // 少一条(投影里有、盘上没了)→ false。
        let mut fewer = kimi_rows.clone();
        fewer.pop();
        assert!(!kimi_models_covers(
            home.path(),
            "kaya/m_b",
            "kaya/m_b",
            &fewer
        ));

        // 多一条(库里已删的残留)→ false。
        let mut more = kimi_rows.clone();
        more.push(catalog_row("kaya/m_stale", "Stale", None));
        assert!(!kimi_models_covers(
            home.path(),
            "kaya/m_b",
            "kaya/m_b",
            &more
        ));

        // 条目被改坏(model 变成裸模型名 = 网关 400)→ false。
        let kpath = config_path_for("kimi-code", home.path()).unwrap();
        let mut table = read_toml_at(&kpath);
        table["models"]["kaya-switch/m_o"]["model"] = toml::Value::String("bare-model".into());
        std::fs::write(&kpath, toml::to_string(&table).unwrap()).unwrap();
        assert!(!kimi_models_covers(
            home.path(),
            "kaya/m_b",
            "kaya/m_b",
            &kimi_rows
        ));

        // 用户自建的其它键(哪怕 provider 恰好写着 kaya-switch)不归 kaya
        // 管:apply 不会重写它 → 判定不得把它算进期望集合(否则永远
        // 不覆盖 → 每轮重写 + verify_failed)。
        let mut table = read_toml_at(&kpath);
        table["models"]["kaya-switch/m_o"]["model"] = toml::Value::String("kaya/m_o".into());
        table["models"]["kaya-switch/m_o"]["provider"] = toml::Value::String("kaya-switch".into());
        let mut own = toml::Table::new();
        own.insert("provider".into(), toml::Value::String("kaya-switch".into()));
        own.insert("model".into(), toml::Value::String("user-own".into()));
        table["models"]
            .as_table_mut()
            .unwrap()
            .insert("my-own".to_string(), toml::Value::Table(own));
        std::fs::write(&kpath, toml::to_string(&table).unwrap()).unwrap();
        assert!(
            kimi_models_covers(home.path(), "kaya/m_b", "kaya/m_b", &kimi_rows),
            "用户自有键不参与判定(apply 修不了它,不能永远不覆盖)"
        );
        let mut table = read_toml_at(&kpath);
        table["models"].as_table_mut().unwrap().remove("my-own");
        std::fs::write(&kpath, toml::to_string(&table).unwrap()).unwrap();

        // 上下文元数据漂移(库里改了 context window)→ false(Minor-4)。
        let mut table = read_toml_at(&kpath);
        table["models"]["kaya-switch/m_o"]["model"] = toml::Value::String("kaya/m_o".into());
        table["models"]["kaya-switch/m_o"]["max_context_size"] = toml::Value::Integer(4096);
        std::fs::write(&kpath, toml::to_string(&table).unwrap()).unwrap();
        assert!(
            !kimi_models_covers(home.path(), "kaya/m_b", "kaya/m_b", &kimi_rows),
            "上下文窗口漂移必须判不覆盖(apply 会按元数据重写)"
        );

        // default_model 指错 → false。
        let mut table = read_toml_at(&kpath);
        table["models"]["kaya-switch/m_o"]["max_context_size"] =
            toml::Value::Integer(KIMI_DEFAULT_CONTEXT);
        table["models"]["kaya-switch/m_o"]["model"] = toml::Value::String("kaya/m_o".into());
        table["default_model"] = toml::Value::String("kaya-switch/m_o".into());
        std::fs::write(&kpath, toml::to_string(&table).unwrap()).unwrap();
        assert!(!kimi_models_covers(
            home.path(),
            "kaya/m_b",
            "kaya/m_b",
            &kimi_rows
        ));

        // ── opencode ──
        let mut o = args("http://127.0.0.1:19737", "kayagw_opencode_x", "kaya/m_b");
        o.default_alias = "kaya/m_b".into();
        o.catalog_models = kimi_rows.clone();
        o.enabled_providers_supported = true;
        // 严格接管:replace_models + 快照可用(takeover_entries)→ 门被写上。
        o.replace_models = true;
        o.takeover_entries = Some(TakeoverEntries {
            providers: vec![],
            models: vec![],
        });
        apply_config("opencode", home.path(), &o).unwrap();
        assert!(opencode_models_covers(
            home.path(),
            "kaya/m_b",
            &kimi_rows,
            OpencodeGateCheck::MustBeKaya
        ));

        // 少一条 → false。
        assert!(!opencode_models_covers(
            home.path(),
            "kaya/m_b",
            &fewer,
            OpencodeGateCheck::MustBeKaya
        ));
        // 多一条 → false。
        assert!(!opencode_models_covers(
            home.path(),
            "kaya/m_b",
            &more,
            OpencodeGateCheck::MustBeKaya
        ));
        // id 被改坏(不再是完整别名)→ false。
        let opath = config_path_for("opencode", home.path()).unwrap();
        let mut v = read_json_at(&opath);
        v["provider"]["kaya"]["models"]["m_o"]["id"] = serde_json::json!("bare-model");
        std::fs::write(&opath, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        assert!(!opencode_models_covers(
            home.path(),
            "kaya/m_b",
            &kimi_rows,
            OpencodeGateCheck::MustBeKaya
        ));
        // 显示名漂移 → false。
        let mut v = read_json_at(&opath);
        v["provider"]["kaya"]["models"]["m_o"]["id"] = serde_json::json!("kaya/m_o");
        v["provider"]["kaya"]["models"]["m_o"]["name"] = serde_json::json!("旧名字");
        std::fs::write(&opath, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        assert!(!opencode_models_covers(
            home.path(),
            "kaya/m_b",
            &kimi_rows,
            OpencodeGateCheck::MustBeKaya
        ));
        // 门缺失(版本支持且已接管时必须写门)→ false;未接管(快照不可用)
        // → 不算漂移(true)。
        let mut v = read_json_at(&opath);
        v["provider"]["kaya"]["models"]["m_o"]["name"] = serde_json::json!("Other");
        v.as_object_mut().unwrap().remove("enabled_providers");
        std::fs::write(&opath, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        assert!(!opencode_models_covers(
            home.path(),
            "kaya/m_b",
            &kimi_rows,
            OpencodeGateCheck::MustBeKaya
        ));
        assert!(opencode_models_covers(
            home.path(),
            "kaya/m_b",
            &kimi_rows,
            OpencodeGateCheck::NotApplicable
        ));
        // 写前判定口径:门缺失 = 漂移(该写);门是用户自有值 = 不算漂移。
        assert!(!opencode_models_covers(
            home.path(),
            "kaya/m_b",
            &kimi_rows,
            OpencodeGateCheck::MissingIsDrift
        ));
        let mut v = read_json_at(&opath);
        v["enabled_providers"] = serde_json::json!(["openai"]);
        std::fs::write(&opath, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        assert!(opencode_models_covers(
            home.path(),
            "kaya/m_b",
            &kimi_rows,
            OpencodeGateCheck::MissingIsDrift
        ));

        // 上下文元数据漂移(带 context 的行):limit 必须与库里的
        // context / 输出上限一致(Minor-4)。
        let rows_with_ctx = vec![catalog_row("kaya/m_b", "Bound", Some(200_000))];
        let mut o2 = args("http://127.0.0.1:19737", "kayagw_opencode_x", "kaya/m_b");
        o2.default_alias = "kaya/m_b".into();
        o2.catalog_models = rows_with_ctx.clone();
        apply_config("opencode", home.path(), &o2).unwrap();
        assert!(
            opencode_models_covers(
                home.path(),
                "kaya/m_b",
                &rows_with_ctx,
                OpencodeGateCheck::NotApplicable
            ),
            "带 context 的行:limit 与库一致时判覆盖"
        );
        let mut v = read_json_at(&opath);
        v["provider"]["kaya"]["models"]["m_b"]["limit"] =
            serde_json::json!({"context": 4096, "output": 0});
        std::fs::write(&opath, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        assert!(
            !opencode_models_covers(
                home.path(),
                "kaya/m_b",
                &rows_with_ctx,
                OpencodeGateCheck::NotApplicable
            ),
            "上下文元数据漂移必须判不覆盖(apply 会按元数据重写)"
        );
    }

    /// 2026-10-20(批次一 spec §3.1/§3.2):`kimi_models_covers` 的第二维
    /// 比对从 `{别名, 上下文}` 扩到 `{别名, 上下文, display_name,
    /// capabilities, max_output_size}` —— 三个新维度各改一处都必须判
    /// 不覆盖(apply 一次性重写补齐),全一致才判覆盖。老配置(只有
    /// provider/model/max_context_size 三字段)首次必然判不覆盖 → 重写
    /// 后稳定。
    #[test]
    fn kimi_covers_new_dimensions() {
        let home = tempfile::tempdir().unwrap();
        let row = || crate::agent_model_sync::CatalogProjectionRow {
            alias: "kaya/deepseek-chat".into(),
            upstream_model: String::new(),
            codex_native: false,
            codex_max_context_window: None,
            display: "Deepseek (deepseek-chat)".into(),
            context_window: Some(131_072),
            max_output_tokens: Some(8_192),
            vision: true,
            adapter: None,
            priority: 0,
            display_name: Some("DeepSeek (deepseek-chat)".into()),
            capabilities: vec!["tool_use".into(), "image_in".into()],
            vision_effective: true,
            thinking_efforts: Vec::new(),
            thinking_default: None,
        };
        let path = config_path_for("kimi-code", home.path()).unwrap();
        let covers = |rows: &[crate::agent_model_sync::CatalogProjectionRow]| {
            kimi_models_covers(
                home.path(),
                "kaya/deepseek-chat",
                "kaya/deepseek-chat",
                rows,
            )
        };
        let baseline = row();
        let apply = |rows: &[crate::agent_model_sync::CatalogProjectionRow]| {
            let mut a = args(
                "http://127.0.0.1:19737",
                "kayagw_kimi-code_x",
                "kaya/deepseek-chat",
            );
            a.default_alias = "kaya/deepseek-chat".into();
            a.catalog_models = rows.to_vec();
            apply_config("kimi-code", home.path(), &a).unwrap();
        };
        // 盘上条目经 `kimi_apply` 产出(kaya 托管键 = `kaya-switch/*`)。
        let entry_key = "kaya-switch/deepseek-chat";
        apply(std::slice::from_ref(&baseline));
        let table = read_toml_at(&path);
        let entry = table["models"][entry_key].as_table().unwrap();
        // 交付面:六个字段齐备。
        assert_eq!(entry["provider"].as_str(), Some("kaya-switch"));
        assert_eq!(entry["model"].as_str(), Some("kaya/deepseek-chat"));
        assert_eq!(entry["max_context_size"].as_integer(), Some(131_072));
        assert_eq!(
            entry["display_name"].as_str(),
            Some("DeepSeek (deepseek-chat)")
        );
        assert_eq!(entry["max_output_size"].as_integer(), Some(8_192));
        assert_eq!(
            entry["capabilities"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>()),
            Some(vec!["tool_use", "image_in"])
        );
        // 1) 全一致 → 覆盖。
        assert!(covers(std::slice::from_ref(&baseline)));

        // 逐维漂移各判不覆盖(改一处,判一次,再复位)。
        let drift = |mutate: &dyn Fn(&mut toml::Table)| {
            let mut t = read_toml_at(&path);
            mutate(&mut t);
            std::fs::write(&path, toml::to_string(&t).unwrap()).unwrap();
            let judged = covers(std::slice::from_ref(&baseline));
            apply(std::slice::from_ref(&baseline));
            judged
        };
        // 2) 显示名改一字 → 不覆盖。
        assert!(!drift(&|t| {
            t["models"][entry_key]["display_name"] = toml::Value::String("旧名字".into());
        }));
        // 3) capabilities 删 image_in → 不覆盖(能力词表是 kimi 侧功能开关)。
        assert!(!drift(&|t| {
            t["models"][entry_key]["capabilities"] =
                toml::Value::Array(vec![toml::Value::String("tool_use".into())]);
        }));
        // 4) 输出上限改值 → 不覆盖。
        assert!(!drift(&|t| {
            t["models"][entry_key]["max_output_size"] = toml::Value::Integer(4_096);
        }));
        // 5) 老配置(条目只有 provider/model/max_context_size 三字段)→
        //    不覆盖 → 重写补齐后稳定。
        let mut legacy = read_toml_at(&path);
        {
            let entry = legacy["models"][entry_key].as_table_mut().unwrap();
            entry.remove("display_name");
            entry.remove("max_output_size");
            entry.remove("capabilities");
        }
        std::fs::write(&path, toml::to_string(&legacy).unwrap()).unwrap();
        assert!(
            !covers(std::slice::from_ref(&baseline)),
            "老配置缺新字段必须判不覆盖(sync 一次性重写补齐)"
        );
        apply(std::slice::from_ref(&baseline));
        assert!(
            covers(std::slice::from_ref(&baseline)),
            "重写补齐后判覆盖,之后不再每轮重写"
        );
    }

    /// 2026-10-24:思考档位的**写入 + 读回**闭环(四家)。
    ///
    /// 每家写的是不同的键(kimi `support_efforts` / `default_effort`、
    /// codex `model_reasoning_effort`、opencode `options.reasoningEffort` +
    /// `variants.<档位>.reasoningEffort`、claude `_SUPPORTED_CAPABILITIES` + `effortLevel`),
    /// 但契约相同:**有正向信息才写、没信息不写、漂移必须判不覆盖**
    /// (否则档位改了 agent 侧永远不刷新)且 apply 重写一次后稳定。
    #[test]
    fn thinking_efforts_projected_and_read_back_for_all_agents() {
        let home = tempfile::tempdir().unwrap();
        let efforts: Vec<String> = ["low", "high", "max"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let row = |alias: &str| crate::agent_model_sync::CatalogProjectionRow {
            alias: alias.into(),
            upstream_model: String::new(),
            codex_native: false,
            codex_max_context_window: None,
            display: "Deepseek (deepseek-chat)".into(),
            context_window: Some(131_072),
            max_output_tokens: Some(8_192),
            vision: true,
            adapter: None,
            priority: 0,
            display_name: None,
            capabilities: vec!["tool_use".into(), "thinking".into()],
            vision_effective: true,
            thinking_efforts: efforts.clone(),
            thinking_default: Some("high".into()),
        };
        let rows = vec![row("kaya/deepseek-chat")];

        // —— kimi-code ——
        {
            let mut a = args(
                "http://127.0.0.1:19737",
                "kayagw_kimi-code_x",
                "kaya/deepseek-chat",
            );
            a.default_alias = "kaya/deepseek-chat".into();
            a.catalog_models = rows.clone();
            apply_config("kimi-code", home.path(), &a).unwrap();
            let path = config_path_for("kimi-code", home.path()).unwrap();
            let table = read_toml_at(&path);
            let entry = &table["models"]["kaya-switch/deepseek-chat"];
            assert_eq!(
                entry["support_efforts"]
                    .as_array()
                    .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>()),
                Some(vec!["low", "high", "max"]),
                "kimi 必须写 support_efforts(否则只有 on/off、没有档位)"
            );
            assert_eq!(entry["default_effort"].as_str(), Some("high"));
            assert!(
                kimi_models_covers(
                    home.path(),
                    "kaya/deepseek-chat",
                    "kaya/deepseek-chat",
                    &rows
                ),
                "apply 后必须判覆盖"
            );
            // 档位漂移(少一档)→ 不覆盖。
            let mut t = read_toml_at(&path);
            t["models"]["kaya-switch/deepseek-chat"]["support_efforts"] =
                toml::Value::Array(vec![toml::Value::String("low".into())]);
            std::fs::write(&path, toml::to_string(&t).unwrap()).unwrap();
            assert!(
                !kimi_models_covers(
                    home.path(),
                    "kaya/deepseek-chat",
                    "kaya/deepseek-chat",
                    &rows
                ),
                "support_efforts 漂移必须判不覆盖"
            );
            // 默认档漂移 → 不覆盖。
            apply_config("kimi-code", home.path(), &a).unwrap();
            let mut t = read_toml_at(&path);
            t["models"]["kaya-switch/deepseek-chat"]["default_effort"] =
                toml::Value::String("max".into());
            std::fs::write(&path, toml::to_string(&t).unwrap()).unwrap();
            assert!(
                !kimi_models_covers(
                    home.path(),
                    "kaya/deepseek-chat",
                    "kaya/deepseek-chat",
                    &rows
                ),
                "default_effort 漂移必须判不覆盖"
            );
        }

        // —— opencode ——
        {
            let mut a = args(
                "http://127.0.0.1:19737",
                "kayagw_opencode_x",
                "kaya/deepseek-chat",
            );
            a.default_alias = "kaya/deepseek-chat".into();
            a.catalog_models = rows.clone();
            apply_config("opencode", home.path(), &a).unwrap();
            let path = config_path_for("opencode", home.path()).unwrap();
            let v = read_json_at(&path);
            assert_eq!(
                v["provider"]["kaya"]["models"]["deepseek-chat"]["options"]["reasoningEffort"]
                    .as_str(),
                Some("high"),
                "opencode 必须保留 options.reasoningEffort"
            );
            assert_eq!(
                v["provider"]["kaya"]["models"]["deepseek-chat"]["variants"]
                    .as_object()
                    .map(|variants| variants.keys().map(String::as_str).collect::<Vec<_>>()),
                Some(vec!["high", "low", "max"]),
                "variants 的序列化顺序就是首次 Ctrl+T 的选择顺序"
            );
            assert_eq!(
                v["provider"]["kaya"]["models"]["deepseek-chat"]["variants"],
                serde_json::json!({
                    "low": {"reasoningEffort": "low"},
                    "high": {"reasoningEffort": "high"},
                    "max": {"reasoningEffort": "max"}
                }),
                "opencode 1.19.5 的 variants 必须是对象形式"
            );
            assert!(opencode_models_covers(
                home.path(),
                "kaya/deepseek-chat",
                &rows,
                OpencodeGateCheck::NotApplicable
            ));
            let mut v = read_json_at(&path);
            v["provider"]["kaya"]["models"]["deepseek-chat"]["options"]["reasoningEffort"] =
                serde_json::json!("low");
            std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
            assert!(
                !opencode_models_covers(
                    home.path(),
                    "kaya/deepseek-chat",
                    &rows,
                    OpencodeGateCheck::NotApplicable
                ),
                "reasoningEffort 漂移必须判不覆盖"
            );
            apply_config("opencode", home.path(), &a).unwrap();
            let mut v = read_json_at(&path);
            v["provider"]["kaya"]["models"]["deepseek-chat"]["variants"]["low"]["settings"]
                ["reasoningEffort"] = serde_json::json!("medium");
            std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
            assert!(
                !opencode_models_covers(
                    home.path(),
                    "kaya/deepseek-chat",
                    &rows,
                    OpencodeGateCheck::NotApplicable
                ),
                "variants 漂移必须判不覆盖"
            );
        }

        // —— claude-code ——
        {
            let mut a = args(
                "http://127.0.0.1:19737",
                "kayagw_claude-code_x",
                "kaya/deepseek-chat",
            );
            a.default_alias = "kaya/deepseek-chat".into();
            a.catalog_models = rows.clone();
            apply_config("claude-code", home.path(), &a).unwrap();
            let path = config_path_for("claude-code", home.path()).unwrap();
            let v = read_json_at(&path);
            let env = &v["env"];
            for key in [
                "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
                "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
            ] {
                assert_eq!(
                    env[key].as_str(),
                    Some("effort,max_effort,thinking"),
                    "claude 必须声明 effort / max_effort / thinking 能力: {key}"
                );
            }
            assert_eq!(v[CLAUDE_EFFORT_SETTING_KEY], "high");
            assert!(env.get(CLAUDE_EFFORT_ENV_KEY).is_none());
            assert!(claude_picker_covers(
                home.path(),
                "kaya/deepseek-chat",
                None,
                &rows
            ));
            let mut v = read_json_at(&path);
            v[CLAUDE_EFFORT_SETTING_KEY] = serde_json::json!("low");
            std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
            assert!(
                !claude_picker_covers(home.path(), "kaya/deepseek-chat", None, &rows),
                "effortLevel 漂移必须判不覆盖"
            );
        }
    }

    /// 2026-10-24 review 阻塞修复:kimi 的 `support_efforts` /
    /// `default_effort` 必须**原样保留 `minimal`** —— 真机复验 Kimi Code
    /// 2.3.0 接受该档(`kimi doctor` 通过、请求体带 `reasoning_effort:
    /// minimal`)。apply 与 covers 共用同一口径,写盘保持投影顺序,读回完整
    /// round-trip 稳定(不判漂移、不误删用户手写的有效档位)。
    #[test]
    fn kimi_efforts_roundtrip_keeps_minimal() {
        let home = tempfile::tempdir().unwrap();
        let efforts: Vec<String> = ["minimal", "low", "medium", "high"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let rows = vec![crate::agent_model_sync::CatalogProjectionRow {
            alias: "kaya/gpt-5".into(),
            upstream_model: String::new(),
            codex_native: false,
            codex_max_context_window: None,
            display: "302ai (gpt-5)".into(),
            context_window: Some(400_000),
            max_output_tokens: None,
            vision: false,
            adapter: None,
            priority: 0,
            display_name: None,
            capabilities: vec!["tool_use".into(), "thinking".into()],
            vision_effective: false,
            thinking_efforts: efforts,
            thinking_default: Some("minimal".into()),
        }];
        let mut a = args("http://127.0.0.1:19737", "kayagw_kimi-code_x", "kaya/gpt-5");
        a.default_alias = "kaya/gpt-5".into();
        a.catalog_models = rows.clone();
        apply_config("kimi-code", home.path(), &a).unwrap();
        let path = config_path_for("kimi-code", home.path()).unwrap();
        let table = read_toml_at(&path);
        let entry = &table["models"]["kaya-switch/gpt-5"];
        assert_eq!(
            entry["support_efforts"]
                .as_array()
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>()),
            Some(vec!["minimal", "low", "medium", "high"]),
            "minimal 是 kimi 认的档位,必须原样写入(保持投影顺序)"
        );
        assert_eq!(
            entry.get("default_effort").and_then(|v| v.as_str()),
            Some("minimal"),
            "默认档就是 minimal → 必须写进 default_effort"
        );
        assert!(
            kimi_models_covers(home.path(), "kaya/gpt-5", "kaya/gpt-5", &rows),
            "apply 写下的形态必须判覆盖(apply 与 covers 同一口径)"
        );
        // 用户手改成同一集合的不同顺序 = 语义等价,不该判漂移后重写。
        let mut t = read_toml_at(&path);
        t["models"]["kaya-switch/gpt-5"]["support_efforts"] = toml::Value::Array(
            ["high", "low", "medium", "minimal"]
                .iter()
                .map(|s| toml::Value::String((*s).into()))
                .collect(),
        );
        std::fs::write(&path, toml::to_string(&t).unwrap()).unwrap();
        assert!(
            kimi_models_covers(home.path(), "kaya/gpt-5", "kaya/gpt-5", &rows),
            "顺序差异不算漂移(covers 侧比较统一排序)"
        );
        // 真漂移 1(默认档被改)→ 判不覆盖,apply 自愈回声明值。
        let mut t = read_toml_at(&path);
        t.get_mut("models")
            .and_then(|m| m.get_mut("kaya-switch/gpt-5"))
            .and_then(|e| e.as_table_mut())
            .expect("条目应存在")
            .insert("default_effort".into(), toml::Value::String("high".into()));
        std::fs::write(&path, toml::to_string(&t).unwrap()).unwrap();
        assert!(
            !kimi_models_covers(home.path(), "kaya/gpt-5", "kaya/gpt-5", &rows),
            "盘上 default_effort 与声明不一致必须判漂移"
        );
        apply_config("kimi-code", home.path(), &a).unwrap();
        assert_eq!(
            read_toml_at(&path)["models"]["kaya-switch/gpt-5"]
                .get("default_effort")
                .and_then(|v| v.as_str()),
            Some("minimal"),
            "重写后回到声明值"
        );
        assert!(kimi_models_covers(
            home.path(),
            "kaya/gpt-5",
            "kaya/gpt-5",
            &rows
        ));
        // 真漂移 2(support 集被删掉 minimal —— 正好是「covers 共用过滤会误判
        // 并清掉有效档」那条路径)→ 判不覆盖,apply 把 minimal 补回。
        let mut t = read_toml_at(&path);
        t["models"]["kaya-switch/gpt-5"]["support_efforts"] = toml::Value::Array(
            ["low", "medium", "high"]
                .iter()
                .map(|s| toml::Value::String((*s).into()))
                .collect(),
        );
        std::fs::write(&path, toml::to_string(&t).unwrap()).unwrap();
        assert!(
            !kimi_models_covers(home.path(), "kaya/gpt-5", "kaya/gpt-5", &rows),
            "盘上 support_efforts 少了 minimal 必须判漂移"
        );
        apply_config("kimi-code", home.path(), &a).unwrap();
        assert_eq!(
            read_toml_at(&path)["models"]["kaya-switch/gpt-5"]["support_efforts"]
                .as_array()
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>()),
            Some(vec!["minimal", "low", "medium", "high"]),
            "重写后补回 minimal"
        );
        assert!(kimi_models_covers(
            home.path(),
            "kaya/gpt-5",
            "kaya/gpt-5",
            &rows
        ));
    }

    /// 2026-10-24 review M1(同轮真机复验后修正):codex 的
    /// `model_reasoning_effort` 必须**原样保留 `minimal`** —— Codex CLI
    /// 0.160.1 `debug prompt-input` 正常、启动输出显示 `reasoning effort:
    /// minimal`、Responses 请求体带 `{"reasoning":{"effort":"minimal",
    /// "summary":"auto"}}`。apply 与 `codex_catalog_metadata_covers` 共用
    /// 同一口径,写盘 / 读回完整 round-trip。
    #[test]
    fn codex_reasoning_effort_roundtrip_keeps_minimal() {
        let home = tempfile::tempdir().unwrap();
        let rows = vec![crate::agent_model_sync::CatalogProjectionRow {
            alias: "kaya/gpt-5".into(),
            upstream_model: String::new(),
            codex_native: false,
            codex_max_context_window: None,
            display: "302ai (gpt-5)".into(),
            context_window: Some(400_000),
            max_output_tokens: None,
            vision: false,
            adapter: None,
            priority: 0,
            display_name: None,
            capabilities: vec!["tool_use".into(), "thinking".into()],
            vision_effective: false,
            thinking_efforts: ["minimal", "low", "medium", "high"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            thinking_default: Some("minimal".into()),
        }];
        let mut a = args("http://127.0.0.1:19737", "kayagw_codex_x", "kaya/gpt-5");
        a.default_alias = "kaya/gpt-5".into();
        a.catalog_models = rows.clone();
        apply_config("codex", home.path(), &a).unwrap();
        let path = config_path_for("codex", home.path()).unwrap();
        let profile = read_toml_table(&path).unwrap();
        assert_eq!(
            profile
                .get("model_reasoning_effort")
                .and_then(|v| v.as_str()),
            Some("minimal"),
            "minimal 是 codex 认的档位,必须原样写入"
        );
        assert!(
            codex_catalog_metadata_covers(home.path(), &rows),
            "写入后的形态必须判覆盖(apply 与 covers 同一口径)"
        );
        // 用户手改成别的有效档 → 判不覆盖,apply 自愈回声明值。
        let mut profile = read_toml_table(&path).unwrap();
        profile.insert(
            "model_reasoning_effort".into(),
            toml::Value::String("high".into()),
        );
        std::fs::write(&path, toml::to_string_pretty(&profile).unwrap()).unwrap();
        assert!(
            !codex_catalog_metadata_covers(home.path(), &rows),
            "盘上与声明不一致必须判不覆盖"
        );
        apply_config("codex", home.path(), &a).unwrap();
        assert_eq!(
            read_toml_table(&path)
                .unwrap()
                .get("model_reasoning_effort")
                .and_then(|v| v.as_str()),
            Some("minimal"),
            "重写后回到声明值"
        );
        assert!(
            codex_catalog_metadata_covers(home.path(), &rows),
            "自愈后重新判覆盖(闭环)"
        );
    }

    /// 默认档必须低于会话内 `/effort` 选择:最高优先级环境变量会让
    /// session-only 选择始终被默认值压回。
    #[test]
    fn claude_default_effort_does_not_override_session_selection() {
        let home = tempfile::tempdir().unwrap();
        let mut row = catalog_row("kaya/deepseek-chat", "DeepSeek", None);
        row.thinking_efforts = vec!["low".into(), "high".into()];
        row.thinking_default = Some("high".into());
        let rows = vec![row];
        let mut a = args(
            "http://127.0.0.1:19737",
            "kayagw_claude-code_x",
            "kaya/deepseek-chat",
        );
        a.default_alias = "kaya/deepseek-chat".into();
        a.catalog_models = rows.clone();
        apply_config("claude-code", home.path(), &a).unwrap();

        let settings = read_json_at(&config_path_for("claude-code", home.path()).unwrap());
        assert_eq!(settings["effortLevel"], "high");
        assert!(settings["env"].get(CLAUDE_EFFORT_ENV_KEY).is_none());
        let launch = read_json_at(&claude_launch_settings_path(home.path()));
        assert_eq!(launch["effortLevel"], "high");
        assert!(launch["env"].get(CLAUDE_EFFORT_ENV_KEY).is_none());
        assert!(claude_picker_covers(
            home.path(),
            "kaya/deepseek-chat",
            None,
            &rows
        ));
    }

    /// 官方不允许把 max 写进持久 effortLevel;它仍可由运行时配置做
    /// session-only 选择,但不能用最高优先级环境变量锁死整个会话。
    #[test]
    fn claude_max_default_effort_is_not_persistent_or_forced() {
        let home = tempfile::tempdir().unwrap();
        let mut row = catalog_row("kaya/deepseek-chat", "DeepSeek", None);
        row.thinking_efforts = vec!["high".into(), "max".into()];
        row.thinking_default = Some("max".into());
        let rows = vec![row];
        let mut a = args(
            "http://127.0.0.1:19737",
            "kayagw_claude-code_x",
            "kaya/deepseek-chat",
        );
        a.default_alias = "kaya/deepseek-chat".into();
        a.catalog_models = rows.clone();
        apply_config("claude-code", home.path(), &a).unwrap();

        let settings = read_json_at(&config_path_for("claude-code", home.path()).unwrap());
        assert!(settings.get("effortLevel").is_none());
        assert!(settings["env"].get(CLAUDE_EFFORT_ENV_KEY).is_none());
        assert!(claude_picker_covers(
            home.path(),
            "kaya/deepseek-chat",
            None,
            &rows
        ));
    }

    /// 新快照必须覆盖思考能力 / 默认档原值:实际 apply 覆盖、unapply 摘除、
    /// generic restore 写回,完整 Revoke 往返不得丢用户配置。
    #[test]
    fn claude_revoke_roundtrip_restores_thinking_effort_values() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".kaya");
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let originals = [
            (
                "env.ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
                "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
                "user-opus-capabilities",
            ),
            (
                "env.ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
                "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
                "user-sonnet-capabilities",
            ),
            (
                "env.ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
                "user-haiku-capabilities",
            ),
            (
                "env.CLAUDE_CODE_EFFORT_LEVEL",
                "CLAUDE_CODE_EFFORT_LEVEL",
                "medium",
            ),
        ];
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "effortLevel": "medium",
                "env": {
                    "ANTHROPIC_BASE_URL": "https://user.example/v1",
                    "ANTHROPIC_MODEL": "user-model",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES": "user-opus-capabilities",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES": "user-sonnet-capabilities",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES": "user-haiku-capabilities",
                    "CLAUDE_CODE_EFFORT_LEVEL": "medium"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, false)
            .unwrap();
        let snap = kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
        for (dotted, _, original) in originals {
            assert_eq!(
                snap.keys.get(dotted),
                Some(&Some(serde_json::json!(original))),
                "新快照必须保存 {dotted} 的用户原值"
            );
        }
        assert_eq!(
            snap.keys.get(CLAUDE_EFFORT_SETTING_KEY),
            Some(&Some("medium".into()))
        );

        let mut row = catalog_row("kaya/deepseek-chat", "DeepSeek", Some(131_072));
        row.capabilities = vec!["tool_use".into(), "thinking".into()];
        row.thinking_efforts = vec!["low".into(), "high".into()];
        row.thinking_default = Some("high".into());
        let mut a = args(
            "http://127.0.0.1:19737",
            "kayagw_claude-code_x",
            "kaya/deepseek-chat",
        );
        a.default_alias = "kaya/deepseek-chat".into();
        a.catalog_models = vec![row.clone()];
        apply_config("claude-code", home.path(), &a).unwrap();
        // 生产路径在 apply + 读回通过后记所有权证据(`record_applied_evidence`);
        // 这里补记同一份值集合 —— 否则 Revoke 的逐键证据闸(2026-10-24
        // review)会判「无法证明是 kaya 写的」而保留它们。
        kaya_core::agents::config_snapshot::record_applied_values(
            &root,
            "claude-code",
            claude_thinking_projection_values(Some(&row), None),
        )
        .unwrap();
        let applied = read_json_at(&path);
        for (_, key, _) in originals {
            if key == CLAUDE_EFFORT_ENV_KEY {
                assert!(applied["env"].get(key).is_none());
            } else {
                assert!(applied["env"].get(key).is_some());
            }
        }
        assert_eq!(applied[CLAUDE_EFFORT_SETTING_KEY], "high");

        assert!(unapply_config("claude-code", home.path()).unwrap());
        let removed = read_json_at(&path);
        for (_, key, _) in originals {
            assert!(
                removed["env"].get(key).is_none(),
                "unapply 必须摘除 {key},再由快照恢复用户原值"
            );
        }
        assert!(removed.get(CLAUDE_EFFORT_SETTING_KEY).is_none());
        let outcome = kaya_core::agents::config_snapshot::restore_snapshot_merged(
            &root,
            "claude-code",
            &path,
        )
        .unwrap();
        assert!(outcome.kaya_removed, "{:?}", outcome.warnings);
        let restored = read_json_at(&path);
        for (_, key, original) in originals {
            assert_eq!(restored["env"][key], original, "Revoke 必须恢复 {key}");
        }
        assert_eq!(restored[CLAUDE_EFFORT_SETTING_KEY], "medium");
        assert_eq!(
            restored["env"]["ANTHROPIC_BASE_URL"],
            "https://user.example/v1"
        );
        assert_eq!(restored["env"]["ANTHROPIC_MODEL"], "user-model");
    }

    /// 旧 v2 快照没有新键覆盖时,sync 的面级闸会判不可恢复;apply 必须
    /// 保留盘上现状,不能把缺覆盖的值当成可安全覆写的 kaya 值。
    #[test]
    fn claude_non_restorable_apply_preserves_thinking_effort_values() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = serde_json::json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://user.example/v1",
                "ANTHROPIC_MODEL": "user-model",
                "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES": "user-opus",
                "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES": "user-sonnet",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES": "user-haiku",
                "CLAUDE_CODE_EFFORT_LEVEL": "medium"
            }
        });
        std::fs::write(&path, serde_json::to_string_pretty(&original).unwrap()).unwrap();
        let mut a = args_with_gate(
            "http://127.0.0.1:19737",
            "kayagw_claude-code_x",
            "kaya/deepseek-chat",
            false,
        );
        let mut row = catalog_row("kaya/deepseek-chat", "DeepSeek", None);
        row.thinking_efforts = vec!["low".into(), "high".into()];
        row.thinking_default = Some("high".into());
        a.default_alias = "kaya/deepseek-chat".into();
        a.catalog_models = vec![row];
        let warnings = apply_config("claude-code", home.path(), &a).unwrap();
        assert!(warnings.contains(&"takeover_not_restorable:claude-code".to_string()));
        assert_eq!(read_json_at(&path), original, "缺快照覆盖不得继续覆写");
    }

    /// 官方持久 `effortLevel` 词表不含共享模型库的 `minimal`:
    /// apply 不得写入,covers 必须按同一过滤口径判覆盖并清掉旧 env 残留。
    #[test]
    fn claude_minimal_default_effort_is_not_written_and_covers() {
        let home = tempfile::tempdir().unwrap();
        let mut row = catalog_row("kaya/deepseek-chat", "DeepSeek", None);
        row.capabilities = vec!["tool_use".into(), "thinking".into()];
        row.thinking_efforts = vec!["minimal".into()];
        row.thinking_default = Some("minimal".into());
        assert_eq!(
            claude_supported_capabilities(Some(&row)).as_deref(),
            Some("thinking")
        );
        let rows = vec![row];
        let mut a = args(
            "http://127.0.0.1:19737",
            "kayagw_claude-code_x",
            "kaya/deepseek-chat",
        );
        a.default_alias = "kaya/deepseek-chat".into();
        a.catalog_models = rows.clone();
        apply_config("claude-code", home.path(), &a).unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        assert!(
            read_json_at(&path)["env"]
                .get("CLAUDE_CODE_EFFORT_LEVEL")
                .is_none(),
            "Claude 不支持 minimal,不得写入"
        );
        assert!(claude_picker_covers(
            home.path(),
            "kaya/deepseek-chat",
            None,
            &rows
        ));

        let mut stale = read_json_at(&path);
        stale["env"]["CLAUDE_CODE_EFFORT_LEVEL"] = serde_json::json!("minimal");
        std::fs::write(&path, serde_json::to_string_pretty(&stale).unwrap()).unwrap();
        assert!(
            !claude_picker_covers(home.path(), "kaya/deepseek-chat", None, &rows),
            "不支持的旧值必须判漂移"
        );
        apply_config("claude-code", home.path(), &a).unwrap();
        assert!(read_json_at(&path)["env"]
            .get("CLAUDE_CODE_EFFORT_LEVEL")
            .is_none());
        assert!(claude_picker_covers(
            home.path(),
            "kaya/deepseek-chat",
            None,
            &rows
        ));
    }

    /// 2026-10-20(review Important #1):`kimi_apply` 空投影分支的**实际
    /// 写入**与 `kimi_models_covers` 空投影分支的**期望面**必须逐字对称。
    ///
    /// 这条回归是 review 抓到的真缺陷:`covers` 空分支按 brief 预设期望
    /// `display_name = model` + `capabilities = ["tool_use"]`,而 apply 空
    /// 分支(契约「旧行为逐字不变」)只写三字段 —— 读回来是 `""` / `[]`,
    /// 恒不相等 → 每轮 sync 都重写一遍,post-write 读回校验也过不去。
    ///
    /// 这里钉的是**两边同时**:先断言 apply 空投影写出的条目就是三字段
    /// (把「逐字不变」契约本身钉住),再断言 covers 对同一份配置判 true
    /// (钉住读回)。任一侧单方面改形状,本测试即红。
    #[test]
    fn kimi_empty_projection_covers_matches_apply() {
        let home = tempfile::tempdir().unwrap();
        let a = args("http://127.0.0.1:19737", "kayagw_kimi-code_x", "kaya/m_b");
        assert!(
            a.catalog_models.is_empty(),
            "本用例的前提是空投影(直连 / 旧调用)"
        );
        apply_config("kimi-code", home.path(), &a).unwrap();
        let path = config_path_for("kimi-code", home.path()).unwrap();
        let table = read_toml_at(&path);
        let entry = table["models"][KIMI_MODEL_ALIAS].as_table().unwrap();
        // apply 侧:恰好三字段,逐字沿用旧行为。
        let mut keys: Vec<&str> = entry.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["max_context_size", "model", "provider"],
            "空投影分支只写三字段(旧行为逐字不变)"
        );
        assert_eq!(entry["provider"].as_str(), Some("kaya-switch"));
        assert_eq!(entry["model"].as_str(), Some("kaya/m_b"));
        assert_eq!(
            entry["max_context_size"].as_integer(),
            Some(KIMI_DEFAULT_CONTEXT)
        );
        // covers 侧:对同一份配置必须判覆盖(否则每轮重写 + readback 失败)。
        assert!(
            kimi_models_covers(home.path(), "kaya/m_b", "", &[]),
            "covers 空投影期望面必须与 apply 实际写入逐字对称"
        );
        // 存量用户盘上已有的三字段老条目同样判覆盖(不该被平白重写)。
        assert!(
            kimi_models_covers(home.path(), "kaya/m_b", "kaya/m_b", &[]),
            "default_alias 形态同样判覆盖"
        );
    }

    /// §19 + Task 10:`claude_picker_covers` 健康判定矩阵 —— 显示面陈旧
    /// (_NAME 还是别名)→ false;picker 的 kaya 行 alias 集合必须与期望
    /// (绑定别名 ∪ 全量投影)**精确相等**(少了 / 多了都触发重写);
    /// 用户手写行不参与判定;直连形态期望 `_NAME == model`。
    #[test]
    fn claude_picker_covers_matrix() {
        let home = tempfile::tempdir().unwrap();
        // 文件缺失 → false(交给 apply 路径)。
        assert!(!claude_picker_covers(home.path(), "m1", None, &[]));

        // 直连形态:apply 后 _NAME == model,covers 成立。
        apply_config("claude-code", home.path(), &args("https://x/v1", "k", "m1")).unwrap();
        assert!(claude_picker_covers(home.path(), "m1", None, &[]));
        // 直连形态但期望显示名不同 → false(调用方不会这么传,防御口径)。
        assert!(!claude_picker_covers(
            home.path(),
            "m1",
            Some("别的名"),
            &[]
        ));

        // 网关形态:apply(display + 全量投影)后 covers 成立。
        let mut a = args("http://127.0.0.1:19737", "kayagw_claude-code_x", "kaya/m_b");
        a.model_display = Some("Deepseek".into());
        a.default_alias = "kaya/m_b".into();
        a.catalog_models = vec![
            catalog_row("kaya/m_b", "Deepseek", None),
            catalog_row("kaya/m_e1", "GLM", None),
        ];
        apply_config("claude-code", home.path(), &a).unwrap();
        let catalog = vec![
            catalog_row("kaya/m_b", "Deepseek", None),
            catalog_row("kaya/m_e1", "GLM", None),
        ];
        assert!(claude_picker_covers(
            home.path(),
            "kaya/m_b",
            Some("Deepseek"),
            &catalog
        ));
        // 改名后期望新显示名 → 旧配置不满足(触发重写)。
        assert!(!claude_picker_covers(
            home.path(),
            "kaya/m_b",
            Some("DeepSeek 新名"),
            &catalog
        ));
        // 期望多一条投影而配置没有 → false(少了)。
        let mut more = catalog.clone();
        more.push(catalog_row("kaya/m_e2", "另一个", None));
        assert!(!claude_picker_covers(
            home.path(),
            "kaya/m_b",
            Some("Deepseek"),
            &more
        ));

        // Task 10 精确集合:盘上**多**一条 kaya 行(库里模型已删的残留)
        // 同样判不覆盖 —— 否则残留 alias 永远留在 picker 里,选中即死。
        let path = config_path_for("claude-code", home.path()).unwrap();
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        v["modelPicker"]["options"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "model": "kaya/m_gone",
                "label": "已删模型",
                "description": format!("Custom model · {CLAUDE_PICKER_ROW_NOTE}"),
            }));
        std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        assert!(
            !claude_picker_covers(home.path(), "kaya/m_b", Some("Deepseek"), &catalog),
            "多余的 kaya 行必须触发重写(精确集合)"
        );
        // 用户手写行(无 kaya 标记)不参与集合判定。
        apply_config("claude-code", home.path(), &a).unwrap();
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        v["modelPicker"]["options"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"model": "kaya/m_e2", "label": "用户自己加的"}));
        std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        claude_write_launch_settings(home.path(), v.as_object().unwrap()).unwrap();
        assert!(claude_picker_covers(
            home.path(),
            "kaya/m_b",
            Some("Deepseek"),
            &catalog
        ));
        // 用户手写的 alias 行不能顶替投影里缺失的行。
        assert!(!claude_picker_covers(
            home.path(),
            "kaya/m_b",
            Some("Deepseek"),
            &more
        ));
    }

    /// spec §3.1(2026-10-15):picker 干净化 —— 网关形态 apply 把
    /// `modelPicker.replaceBuiltInOptions` 纳入托管键写 true(内置 lineup
    /// 隐藏,picker 只剩 kaya 行 + Default 行);用户手写行不带 kaya 标记,
    /// 原样保留;用户原值(含 false)由 Phase A 快照在撤除时恢复。
    #[test]
    fn claude_apply_sets_replace_built_in_options() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // 用户曾显式关掉内置替换 + 手写一行 picker。
        std::fs::write(
            &path,
            r#"{"modelPicker":{"replaceBuiltInOptions":false,"options":[{"model":"my-own","label":"mine"}]}}"#,
        )
        .unwrap();
        apply_config(
            "claude-code",
            home.path(),
            &args("http://127.0.0.1:19737", "kayagw_claude-code_x", "kaya/m_b"),
        )
        .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v["modelPicker"]["replaceBuiltInOptions"], true,
            "网关形态下该键归 kaya 托管,一律写 true"
        );
        let models: Vec<&str> = v["modelPicker"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["model"].as_str())
            .collect();
        assert!(models.contains(&"my-own"), "用户手写行保留: {models:?}");
        assert!(models.contains(&"kaya/m_b"));
    }

    /// spec §3.1 / §4.3:un-apply 摘除 kaya 托管的 replaceBuiltInOptions
    /// (kaya 写入的 true 净除);用户接管前的原值由 Phase A 快照恢复写回,
    /// 不在本层断言(快照恢复 round-trip 见 agent_model_sync 测试)。
    #[test]
    fn claude_unapply_removes_replace_built_in_options() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"modelPicker":{"options":[{"model":"my-own","label":"mine"}]}}"#,
        )
        .unwrap();
        apply_config(
            "claude-code",
            home.path(),
            &args("http://127.0.0.1:19737", "kayagw_claude-code_x", "kaya/m_b"),
        )
        .unwrap();
        assert!(unapply_config("claude-code", home.path()).unwrap());
        let v = read_json_at(&path);
        assert!(
            v["modelPicker"].get("replaceBuiltInOptions").is_none(),
            "kaya 托管键必须摘除: {v}"
        );
        let rows: Vec<&str> = v["modelPicker"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["model"].as_str())
            .collect();
        assert_eq!(rows, vec!["my-own"], "用户手写行保留");
    }

    /// spec §5.1:covers 判定新增一维 —— `replaceBuiltInOptions == true`。
    /// 老配置(无该键)判不覆盖 → 下一跳 sync 重写补全(values_in_sync 时
    /// 不进 §17.4 drift 裁决,直接 apply 自愈,不告警)。
    #[test]
    fn picker_covers_requires_replace_built_in() {
        let home = tempfile::tempdir().unwrap();
        apply_config(
            "claude-code",
            home.path(),
            &args("http://127.0.0.1:19737", "kayagw_claude-code_x", "kaya/m_b"),
        )
        .unwrap();
        assert!(claude_picker_covers(home.path(), "kaya/m_b", None, &[]));
        // 摘掉该键模拟 §3.1 之前写出的老配置 → 判不覆盖。
        let path = config_path_for("claude-code", home.path()).unwrap();
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        v["modelPicker"]
            .as_object_mut()
            .unwrap()
            .remove("replaceBuiltInOptions");
        std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        assert!(!claude_picker_covers(home.path(), "kaya/m_b", None, &[]));
        // 显式 false 同样不算覆盖。
        v["modelPicker"]["replaceBuiltInOptions"] = serde_json::json!(false);
        std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        assert!(!claude_picker_covers(home.path(), "kaya/m_b", None, &[]));
        // 补齐 true → 恢复覆盖。
        v["modelPicker"]["replaceBuiltInOptions"] = serde_json::json!(true);
        std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        assert!(claude_picker_covers(home.path(), "kaya/m_b", None, &[]));
    }

    #[test]
    fn claude_apply_updates_legacy_default_context_window_to_model_metadata() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!(
                r#"{{"env":{{"CLAUDE_CODE_MAX_CONTEXT_TOKENS":"{DEFAULT_CONTEXT_WINDOW_TOKENS}"}}}}"#
            ),
        )
        .unwrap();
        let mut a = args("https://x/v1", "k", "kaya/k3");
        a.default_alias = "kaya/k3".into();
        a.catalog_models = vec![catalog_row("kaya/k3", "K3.1 Pro", Some(1_048_576))];
        apply_config("claude-code", home.path(), &a).unwrap();
        assert_eq!(
            read_json_at(&path)["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            "1048576"
        );
        let launch = home.path().join(".kaya/agents/claude/settings.json");
        assert_eq!(
            read_json_at(&launch)["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            "1048576",
            "启动隔离配置必须同步同一个 1M 窗口"
        );
    }

    #[test]
    fn claude_default_context_survives_launch_write_failure_and_later_upgrades() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        kaya_core::agents::config_snapshot::capture_if_needed(
            &home.path().join(".kaya"),
            "claude-code",
            &path,
            false,
        )
        .unwrap();
        let launch = claude_launch_settings_path(home.path());
        std::fs::create_dir_all(&launch).unwrap();

        let a = args("http://127.0.0.1:19737", "kayagw_claude-code_x", "kaya/k3");
        apply_config("claude-code", home.path(), &a).unwrap_err();
        assert_eq!(
            read_json_at(&path)["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            "128000",
            "故障注入必须先让 user settings 写成功"
        );
        let evidence = kaya_core::agents::config_snapshot::load_snapshot(
            &home.path().join(".kaya"),
            "claude-code",
        )
        .unwrap();
        assert_eq!(
            evidence
                .last_applied_values
                .get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
            Some(&"128000".to_string()),
            "launch 写失败不得丢失已落盘的默认上下文 ownership"
        );

        std::fs::remove_dir(&launch).unwrap();
        apply_config("claude-code", home.path(), &a).unwrap();
        let mut upgraded = a;
        upgraded.default_alias = "kaya/k3".into();
        upgraded.catalog_models = vec![catalog_row("kaya/k3", "K3.1 Pro", Some(1_048_576))];
        apply_config("claude-code", home.path(), &upgraded).unwrap();
        let config = read_json_at(&path);
        assert_eq!(config["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "1048576");
        assert_eq!(config["env"]["ANTHROPIC_MODEL"], "kaya/k3[1m]");
    }

    #[test]
    fn claude_apply_upgrades_legacy_context_without_evidence_when_metadata_changes() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let root = home.path().join(".kaya");
        // 旧版 kaya 接管时该键不存在(快照 keys 记为缺席),写入发生在
        // 拍摄之后 —— 证据表为空,但键缺席证明 kaya 是唯一可能写入者。
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, false)
            .unwrap();
        std::fs::write(
            &path,
            format!(
                r#"{{"env":{{"CLAUDE_CODE_MAX_CONTEXT_TOKENS":"{DEFAULT_CONTEXT_WINDOW_TOKENS}"}}}}"#
            ),
        )
        .unwrap();
        let mut a = args("https://x/v1", "k", "kaya/k3");
        a.default_alias = "kaya/k3".into();
        a.catalog_models = vec![catalog_row("kaya/k3", "K3.1 Pro", Some(1_048_576))];
        apply_config("claude-code", home.path(), &a).unwrap();
        let config = read_json_at(&path);
        assert_eq!(
            config["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "1048576",
            "旧版 kaya 写入的默认窗口必须随新元数据升级"
        );
        assert_eq!(config["env"]["ANTHROPIC_MODEL"], "kaya/k3[1m]");
        let snapshot =
            kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
        assert_eq!(
            snapshot
                .displaced_values
                .get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
            Some(&serde_json::json!(DEFAULT_CONTEXT_WINDOW_TOKENS.to_string())),
            "认领覆写前必须留下被覆写的旧值"
        );

        // Revoke 写回被认领覆写的旧值,而不是按 keys 的「接管前不存在」删掉。
        let (changed, _) =
            crate::agent_model_sync::unapply_agent("claude-code", home.path()).unwrap();
        assert!(changed);
        assert_eq!(
            read_json_at(&path)["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            DEFAULT_CONTEXT_WINDOW_TOKENS.to_string(),
            "推断型认领的值在 Revoke 时必须恢复为被覆写原值"
        );
    }

    #[test]
    fn claude_context_snapshot_failure_blocks_settings_overwrite() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let root = home.path().join(".kaya");
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, false)
            .unwrap();
        let original = format!(
            r#"{{"env":{{"CLAUDE_CODE_MAX_CONTEXT_TOKENS":"{DEFAULT_CONTEXT_WINDOW_TOKENS}"}}}}"#
        );
        std::fs::write(&path, &original).unwrap();
        let snapshot_tmp = kaya_core::agents::config_snapshot::snapshot_path(&root, "claude-code")
            .with_extension("kaya-tmp");
        std::fs::create_dir(&snapshot_tmp).unwrap();
        let mut a = args("https://x/v1", "k", "kaya/k3");
        a.default_alias = "kaya/k3".into();
        a.catalog_models = vec![catalog_row("kaya/k3", "K3.1 Pro", Some(1_048_576))];
        assert!(apply_config("claude-code", home.path(), &a).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(
            kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code")
                .unwrap()
                .last_applied_values
                .is_empty()
        );
    }

    #[test]
    fn claude_context_displaced_value_survives_settings_write_failure() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let root = home.path().join(".kaya");
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, false)
            .unwrap();
        std::fs::write(
            &path,
            r#"{"env":{"CLAUDE_CODE_MAX_CONTEXT_TOKENS":"128000"}}"#,
        )
        .unwrap();
        std::fs::create_dir(path.with_extension("kaya-tmp")).unwrap();
        let mut a = args("https://x/v1", "k", "kaya/k3");
        a.default_alias = "kaya/k3".into();
        a.catalog_models = vec![catalog_row("kaya/k3", "K3.1 Pro", Some(1_048_576))];
        assert!(apply_config("claude-code", home.path(), &a).is_err());
        let snapshot =
            kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
        assert_eq!(
            snapshot
                .displaced_values
                .get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
            Some(&serde_json::json!("128000"))
        );
        assert!(
            snapshot.last_applied_values.is_empty(),
            "写后读回前不能认领所有权"
        );
    }

    #[test]
    fn claude_revoke_recovers_pending_context_after_ownership_write_failure() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        let root = home.path().join(".kaya");
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, false)
            .unwrap();
        let snapshot_tmp = kaya_core::agents::config_snapshot::snapshot_path(&root, "claude-code")
            .with_extension("kaya-tmp");
        let error = kaya_core::agents::config_snapshot::write_with_displaced_value(
            &root,
            "claude-code",
            "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS",
            serde_json::json!("128000"),
            "1048576",
            || {
                std::fs::create_dir(&snapshot_tmp).unwrap();
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, r#"{"env":{"CLAUDE_CODE_MAX_CONTEXT_TOKENS":"1048576","ANTHROPIC_MODEL":"kaya/k3"}}"#).unwrap();
                Ok(Some("1048576".to_string()))
            },
        ).unwrap_err();
        assert!(!error.is_empty());
        std::fs::remove_dir(&snapshot_tmp).unwrap();
        let snapshot =
            kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
        assert_eq!(
            snapshot
                .displaced_values
                .get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
            Some(&serde_json::json!("128000"))
        );
        assert_eq!(
            snapshot
                .pending_values
                .get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                .map(String::as_str),
            Some("1048576")
        );
        assert!(snapshot.last_applied_values.is_empty());
        crate::agent_model_sync::unapply_agent("claude-code", home.path()).unwrap();
        assert_eq!(
            read_json_at(&path)["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            "128000"
        );
    }

    #[test]
    fn claude_revoke_keeps_user_edit_after_pending_context_write() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        let root = home.path().join(".kaya");
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, false)
            .unwrap();
        let mut snap =
            kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
        snap.displaced_values.insert(
            "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS".into(),
            serde_json::json!("128000"),
        );
        snap.pending_values.insert(
            "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS".into(),
            "1048576".into(),
        );
        kaya_core::agents::config_snapshot::write_snapshot(&root, &snap).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"env":{"CLAUDE_CODE_MAX_CONTEXT_TOKENS":"262144","ANTHROPIC_MODEL":"kaya/k3"}}"#,
        )
        .unwrap();
        let mut a = args("https://x/v1", "k", "kaya/k3");
        a.default_alias = "kaya/k3".into();
        a.catalog_models = vec![catalog_row("kaya/k3", "K3.1 Pro", Some(262_144))];
        apply_config("claude-code", home.path(), &a).unwrap();
        assert_eq!(
            read_json_at(&path)["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            "262144",
            "中断后的重试不得覆盖用户新值"
        );
        crate::agent_model_sync::unapply_agent("claude-code", home.path()).unwrap();
        assert_eq!(
            read_json_at(&path)["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            "262144"
        );
    }

    #[test]
    fn claude_apply_does_not_claim_default_context_when_snapshot_is_corrupt() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!(
                r#"{{"env":{{"CLAUDE_CODE_MAX_CONTEXT_TOKENS":"{DEFAULT_CONTEXT_WINDOW_TOKENS}"}}}}"#
            ),
        )
        .unwrap();
        let root = home.path().join(".kaya");
        let snapshot = kaya_core::agents::config_snapshot::snapshot_path(&root, "claude-code");
        std::fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
        std::fs::write(&snapshot, "{not valid json").unwrap();
        let mut a = args("https://x/v1", "k", "kaya/k3");
        a.default_alias = "kaya/k3".into();
        a.catalog_models = vec![catalog_row("kaya/k3", "K3.1 Pro", Some(1_048_576))];
        apply_config("claude-code", home.path(), &a).unwrap();
        assert_eq!(
            read_json_at(&path)["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            DEFAULT_CONTEXT_WINDOW_TOKENS.to_string(),
            "损坏快照无法证明值由 kaya 写入,必须 fail-closed"
        );
    }

    #[test]
    fn claude_1m_models_use_suffix_across_routes_picker_and_readback() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        let rows = vec![
            catalog_row("kaya/k3", "K3.1 Pro", Some(1_048_576)),
            catalog_row("kaya/flash", "DeepSeek Flash", Some(200_000)),
        ];
        let mut a = args("http://127.0.0.1:19737", "kayagw_claude-code_x", "kaya/k3");
        a.default_alias = "kaya/k3".into();
        a.model_display = Some("K3.1 Pro".into());
        a.catalog_models = rows.clone();
        apply_config("claude-code", home.path(), &a).unwrap();

        let config = read_json_at(&path);
        for key in [
            "ANTHROPIC_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_SMALL_FAST_MODEL",
        ] {
            assert_eq!(config["env"][key], "kaya/k3[1m]", "路由键: {key}");
        }
        let picker_models: Vec<&str> = config["modelPicker"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["model"].as_str())
            .collect();
        assert_eq!(picker_models, vec!["kaya/k3[1m]", "kaya/flash"]);
        assert!(claude_picker_covers(
            home.path(),
            "kaya/k3",
            Some("K3.1 Pro"),
            &rows,
        ));
        assert_eq!(
            get_status("claude-code", home.path())
                .unwrap()
                .model
                .as_deref(),
            Some("kaya/k3"),
            "drift/readback 必须继续比较逻辑 alias,而不是 Claude 专用后缀"
        );

        let mut drifted = config;
        drifted["env"]["ANTHROPIC_MODEL"] = "kaya/k3".into();
        std::fs::write(&path, serde_json::to_string_pretty(&drifted).unwrap()).unwrap();
        assert!(
            !claude_picker_covers(home.path(), "kaya/k3", Some("K3.1 Pro"), &rows),
            "丢失 [1m] 会让 Claude 回退到 200K,必须触发自愈"
        );
    }

    #[test]
    fn claude_picker_covers_rejects_stale_launch_settings() {
        let home = tempfile::tempdir().unwrap();
        let rows = vec![catalog_row("kaya/k3", "K3.1 Pro", Some(1_048_576))];
        let mut a = args("http://127.0.0.1:19737", "kayagw_claude-code_x", "kaya/k3");
        a.default_alias = "kaya/k3".into();
        a.model_display = Some("K3.1 Pro".into());
        a.catalog_models = rows.clone();
        apply_config("claude-code", home.path(), &a).unwrap();
        assert!(claude_picker_covers(
            home.path(),
            "kaya/k3",
            Some("K3.1 Pro"),
            &rows,
        ));

        let launch = claude_launch_settings_path(home.path());
        let mut isolated = read_json_at(&launch);
        isolated["env"]["ANTHROPIC_MODEL"] = "kaya/k3".into();
        std::fs::write(&launch, serde_json::to_string_pretty(&isolated).unwrap()).unwrap();

        assert!(
            !claude_picker_covers(home.path(), "kaya/k3", Some("K3.1 Pro"), &rows),
            "启动隔离文件仍是 200K wire model 时必须触发自愈"
        );

        std::fs::remove_file(&launch).unwrap();
        assert!(
            !claude_picker_covers(home.path(), "kaya/k3", Some("K3.1 Pro"), &rows),
            "绑定投影存在时，缺失的启动隔离文件必须重建"
        );
        std::fs::write(&launch, "{}").unwrap();
        assert!(
            !claude_picker_covers(home.path(), "kaya/k3", Some("K3.1 Pro"), &rows),
            "绑定投影存在时，空隔离文件必须补齐，不能永远跳过自愈"
        );
    }

    #[test]
    fn claude_apply_preserves_user_default_context_after_kaya_ownership() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"env":{"CLAUDE_CODE_MAX_CONTEXT_TOKENS":"1048576"}}"#,
        )
        .unwrap();
        let root = home.path().join(".kaya");
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, true)
            .unwrap();
        kaya_core::agents::config_snapshot::record_applied_values(
            &root,
            "claude-code",
            [(
                "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS".to_string(),
                "1048576".to_string(),
            )]
            .into_iter()
            .collect(),
        )
        .unwrap();
        let mut config = read_json_at(&path);
        config["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"] = "128000".into();
        std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

        let mut a = args("https://x/v1", "k", "kaya/k3");
        a.default_alias = "kaya/k3".into();
        a.catalog_models = vec![catalog_row("kaya/k3", "K3.1 Pro", Some(1_048_576))];
        apply_config("claude-code", home.path(), &a).unwrap();
        let config = read_json_at(&path);
        assert_eq!(config["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "128000");
        assert_eq!(config["env"]["ANTHROPIC_MODEL"], "kaya/k3");
    }

    #[test]
    fn claude_apply_updates_kaya_owned_context_window_to_model_metadata() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"env":{"CLAUDE_CODE_MAX_CONTEXT_TOKENS":"200000"}}"#,
        )
        .unwrap();
        let root = home.path().join(".kaya");
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, true)
            .unwrap();
        kaya_core::agents::config_snapshot::record_applied_values(
            &root,
            "claude-code",
            [(
                "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS".to_string(),
                "200000".to_string(),
            )]
            .into_iter()
            .collect(),
        )
        .unwrap();
        let mut a = args("https://x/v1", "k", "kaya/k3");
        a.default_alias = "kaya/k3".into();
        a.catalog_models = vec![catalog_row("kaya/k3", "K3.1 Pro", Some(1_048_576))];
        apply_config("claude-code", home.path(), &a).unwrap();
        assert_eq!(
            read_json_at(&path)["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            "1048576"
        );
        assert!(
            kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code")
                .unwrap()
                .displaced_values
                .is_empty(),
            "硬证据命中的覆写是 kaya 自己的旧值,不需要 displaced 记录"
        );
    }

    #[test]
    fn claude_picker_covers_detects_context_window_drift_without_claiming_user_values() {
        let home = tempfile::tempdir().unwrap();
        let mut a = args("https://x/v1", "k", "kaya/k3");
        a.default_alias = "kaya/k3".into();
        a.model_display = Some("K3.1 Pro".into());
        a.catalog_models = vec![catalog_row("kaya/k3", "K3.1 Pro", None)];
        apply_config("claude-code", home.path(), &a).unwrap();
        let desired = vec![catalog_row("kaya/k3", "K3.1 Pro", Some(1_048_576))];
        assert!(!claude_picker_covers(
            home.path(),
            "kaya/k3",
            Some("K3.1 Pro"),
            &desired,
        ));

        let path = config_path_for("claude-code", home.path()).unwrap();
        let mut config = read_json_at(&path);
        config["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"] = "262144".into();
        std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
        claude_write_launch_settings(home.path(), config.as_object().unwrap()).unwrap();
        assert!(claude_picker_covers(
            home.path(),
            "kaya/k3",
            Some("K3.1 Pro"),
            &desired,
        ));

        a.catalog_models = desired;
        apply_config("claude-code", home.path(), &a).unwrap();
        let config = read_json_at(&path);
        assert_eq!(config["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "262144");
        assert_eq!(
            config["env"]["ANTHROPIC_MODEL"], "kaya/k3",
            "用户手调 256K 时不能再写 [1m] 强制覆盖实际上下文"
        );
        assert!(claude_picker_covers(
            home.path(),
            "kaya/k3",
            Some("K3.1 Pro"),
            &a.catalog_models,
        ));
    }

    #[test]
    fn claude_apply_never_overwrites_user_max_context_tokens() {
        // 非 kaya 旧默认值的用户手调值(如 Kimi 256k)永远优先。
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"env":{"CLAUDE_CODE_MAX_CONTEXT_TOKENS":"262144"}}"#,
        )
        .unwrap();
        apply_config("claude-code", home.path(), &args("https://x/v1", "k", "m1")).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "262144");
    }

    #[test]
    fn claude_apply_preserves_non_string_user_context_window() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"env":{"CLAUDE_CODE_MAX_CONTEXT_TOKENS":262144}}"#,
        )
        .unwrap();
        let mut a = args("https://x/v1", "k", "kaya/k3");
        a.default_alias = "kaya/k3".into();
        a.catalog_models = vec![catalog_row("kaya/k3", "K3.1 Pro", Some(1_048_576))];
        apply_config("claude-code", home.path(), &a).unwrap();
        assert_eq!(
            read_json_at(&path)["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            262144
        );
    }

    #[test]
    fn kimi_empty_api_key_keeps_existing_key() {
        // 与 claude_empty_api_key_keeps_existing_auth 同约定:空 key =
        // 不改动。kaya-switch provider 块整体重建,必须把已有 key 搬过来。
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("kimi-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"
default_model = "kaya-switch/main"

[providers."kaya-switch"]
type = "openai"
base_url = "https://old.example/v1"
api_key = "sk-old"

[models."kaya-switch/main"]
provider = "kaya-switch"
model = "old-model"
max_context_size = 262144
"#,
        )
        .unwrap();
        apply_config("kimi-code", home.path(), &args("https://x/v1", "", "m1")).unwrap();
        let s = get_status("kimi-code", home.path()).unwrap();
        assert!(s.has_api_key);
        let table: toml::Table = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            table["providers"]["kaya-switch"]["api_key"].as_str(),
            Some("sk-old")
        );
    }

    #[test]
    fn kimi_roundtrip_and_default_model_switch() {
        let home = tempfile::tempdir().unwrap();
        // 2026-10-15(Task 9):args.model 是 `kaya/<slug>` 别名,kimi 的
        // [models."kaya-switch/main"].model 逐字跟随(无本地拼装)。
        apply_config(
            "kimi-code",
            home.path(),
            &args("https://api.deepseek.com/v1", "sk-2", "kaya/deepseek"),
        )
        .unwrap();

        let s = get_status("kimi-code", home.path()).unwrap();
        assert_eq!(s.base_url.as_deref(), Some("https://api.deepseek.com/v1"));
        assert_eq!(s.model.as_deref(), Some("kaya/deepseek"));
        assert!(s.has_api_key);

        // 再切换到另一家:default_model 仍指向 kaya-switch,provider 被改写
        apply_config(
            "kimi-code",
            home.path(),
            &args(
                "https://open.bigmodel.cn/api/paas/v4",
                "sk-3",
                "kaya/glm-4-6",
            ),
        )
        .unwrap();
        let s2 = get_status("kimi-code", home.path()).unwrap();
        assert_eq!(
            s2.base_url.as_deref(),
            Some("https://open.bigmodel.cn/api/paas/v4")
        );
        assert_eq!(s2.model.as_deref(), Some("kaya/glm-4-6"));

        // TOML 内容合法且保留 kaya-switch 命名空间;model 字段是 slug 别名本体
        let text =
            std::fs::read_to_string(config_path_for("kimi-code", home.path()).unwrap()).unwrap();
        let table: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(table["default_model"].as_str(), Some("kaya-switch/main"));
        assert_eq!(
            table["models"]["kaya-switch/main"]["model"].as_str(),
            Some("kaya/glm-4-6")
        );
        assert_eq!(
            table["providers"]["kaya-switch"]["base_url"].as_str(),
            Some("https://open.bigmodel.cn/api/paas/v4")
        );
    }

    #[test]
    fn kimi_get_from_user_managed_config() {
        // 用户已有官方登录配置(managed provider)时能读出 base_url/model
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("kimi-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"
default_model = "kimi-code/k3"

[providers."managed:kimi-code"]
type = "kimi"
base_url = "https://api.kimi.com/coding/v1"
api_key = ""

[models."kimi-code/k3"]
provider = "managed:kimi-code"
model = "k3"
max_context_size = 1048576
"#,
        )
        .unwrap();
        let s = get_status("kimi-code", home.path()).unwrap();
        assert_eq!(
            s.base_url.as_deref(),
            Some("https://api.kimi.com/coding/v1")
        );
        assert_eq!(s.model.as_deref(), Some("k3"));
        assert!(!s.has_api_key);
    }

    #[test]
    fn opencode_empty_api_key_keeps_existing_key() {
        // 与 claude_empty_api_key_keeps_existing_auth 同约定:空 key =
        // 不改动。provider.kaya 块整体重建,必须把已有 options.apiKey 搬过来。
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("opencode", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"provider":{"kaya":{"npm":"@ai-sdk/openai-compatible","name":"kaya","options":{"baseURL":"https://old.example/v1","apiKey":"sk-old"},"models":{"old":{"name":"old"}}}},"model":"kaya/old"}"#,
        )
        .unwrap();
        apply_config("opencode", home.path(), &args("https://x/v1", "", "m1")).unwrap();
        let s = get_status("opencode", home.path()).unwrap();
        assert!(s.has_api_key);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["provider"]["kaya"]["options"]["apiKey"], "sk-old");
    }

    #[test]
    fn opencode_roundtrip_preserves_schema_and_other_providers() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("opencode", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"$schema":"https://opencode.ai/config.json","theme":"dark","provider":{"openrouter":{"options":{"baseURL":"https://openrouter.ai/api/v1"}}}}"#,
        )
        .unwrap();

        apply_config(
            "opencode",
            home.path(),
            &args("http://localhost:11434/v1", "", "qwen3-coder"),
        )
        .unwrap();

        let s = get_status("opencode", home.path()).unwrap();
        assert_eq!(s.base_url.as_deref(), Some("http://localhost:11434/v1"));
        assert_eq!(s.model.as_deref(), Some("qwen3-coder"));
        assert!(!s.has_api_key);

        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["$schema"], "https://opencode.ai/config.json");
        assert_eq!(v["theme"], "dark");
        // 其它 provider 条目保留
        assert_eq!(
            v["provider"]["openrouter"]["options"]["baseURL"],
            "https://openrouter.ai/api/v1"
        );
        assert_eq!(v["model"], "kaya/qwen3-coder");
        assert_eq!(v["provider"]["kaya"]["npm"], "@ai-sdk/openai-compatible");
    }

    /// 2026-10-15(Task 9):网关形态别名(`kaya/<slug>`)写入 —— 顶层
    /// model 是 alias 本体(单前缀,不再产出 `kaya/kaya/<slug>`);
    /// provider.models 键是剥前缀的 slug,条目 `id` 携带完整别名
    /// (opencode 出站请求体 model 取 `id`,网关路由契约不变);
    /// get 读回经 `id` 解析,与 args.model 对齐(readback_ok 一致)。
    #[test]
    fn opencode_apply_writes_single_prefixed_alias() {
        let home = tempfile::tempdir().unwrap();
        apply_config(
            "opencode",
            home.path(),
            &args(
                "http://127.0.0.1:19737",
                "kayagw_opencode_x",
                "kaya/deepseek-chat",
            ),
        )
        .unwrap();

        let v = read_json_at(&config_path_for("opencode", home.path()).unwrap());
        assert_eq!(v["model"], "kaya/deepseek-chat", "顶层 model 必须单前缀");
        let models = v["provider"]["kaya"]["models"].as_object().unwrap();
        assert!(
            models.len() == 1 && models.contains_key("deepseek-chat"),
            "models 键必须是剥前缀的 slug: {models:?}"
        );
        assert_eq!(models["deepseek-chat"]["id"], "kaya/deepseek-chat");
        assert_eq!(models["deepseek-chat"]["name"], "kaya/deepseek-chat");

        // 读回:status.model 经条目 `id` 解析回完整别名,与 args.model 一致
        let s = get_status("opencode", home.path()).unwrap();
        assert_eq!(s.model.as_deref(), Some("kaya/deepseek-chat"));
        assert_eq!(s.base_url.as_deref(), Some("http://127.0.0.1:19737"));
        assert!(s.has_api_key);
    }

    /// 2026-10-15(Task 9):存量双前缀配置(`kaya/kaya/<id>`,旧拼装产物)
    /// 收敛 —— 旧形态的 status.model 读出是 `kaya/<id>`(models 键无 `id`
    /// 回退键本身),与新 alias(`kaya/<slug>`)必然不等,sync 判 drift
    /// 重写;apply 后配置变单前缀新形态,文件里不再出现 `kaya/kaya/`。
    /// 顺带钉死:unapply 的「kaya/ 前缀才删」对单前缀形态同样成立。
    #[test]
    fn opencode_apply_converges_legacy_double_prefix() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("opencode", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"provider":{"kaya":{"npm":"@ai-sdk/openai-compatible","name":"kaya","options":{"baseURL":"http://127.0.0.1:19737","apiKey":"kayagw_opencode_x"},"models":{"kaya/m_ab12cd34":{"name":"kaya/m_ab12cd34"}}}},"model":"kaya/kaya/m_ab12cd34"}"#,
        )
        .unwrap();

        // 存量双前缀的读回形态:model = "kaya/m_ab12cd34"(旧 alias)——
        // 与新期望 alias 不等,values_match 判 drift → sync 重写(本测试
        // 直接调 apply 模拟那次重写)。
        let before = get_status("opencode", home.path()).unwrap();
        assert_eq!(before.model.as_deref(), Some("kaya/m_ab12cd34"));

        apply_config(
            "opencode",
            home.path(),
            &args("http://127.0.0.1:19737", "", "kaya/deepseek-chat"),
        )
        .unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("kaya/kaya/"), "不得残留双前缀: {text}");
        let v = read_json_at(&path);
        assert_eq!(v["model"], "kaya/deepseek-chat");
        // 空 key 不改动约定:占位 token 从旧块搬回
        assert_eq!(
            v["provider"]["kaya"]["options"]["apiKey"],
            "kayagw_opencode_x"
        );
        let s = get_status("opencode", home.path()).unwrap();
        assert_eq!(s.model.as_deref(), Some("kaya/deepseek-chat"));

        // unapply:单前缀顶层 model 同样命中「kaya/ 前缀才删」判定
        assert!(unapply_config("opencode", home.path()).unwrap());
        let v = read_json_at(&path);
        assert!(v.get("model").is_none(), "kaya 别名顶层 model 必须摘除");
        assert!(v.get("provider").is_none(), "provider.kaya 空壳收掉");
        assert!(!unapply_config("opencode", home.path()).unwrap());
    }

    // —— codex(profile 文件布局,2026-09-09 方案 B)——
    //
    // kaya 的 codex 配置全部写 `$CODEX_HOME/kaya.config.toml`(codex
    // `--profile kaya` 选取的 profile 文件;0.153.4 实测:[model_providers.*]
    // 表与 experimental_bearer_token 在 profile 文件里照常解析,缺失的
    // profile 文件被静默忽略、回退 base config)。顶层 config.toml 不再由
    // kaya 写入 —— ChatGPT 桌面 app 与 CLI 共享 config.toml,旧版 kaya 把
    // 顶层 model_provider 指到第三方后,app 改写顶层 model 就会把 OpenAI
    // 模型名打到第三方端点(「supported API model names are deepseek-v4-*,
    // but you passed gpt-5.6-luna」),app 全功能挂掉。apply 同时负责把
    // 2026-09-09 前写进 config.toml 的 kaya 痕迹迁走。

    /// 旧版布局种子:kaya 顶层指针 + kaya provider 块(含 bearer)+
    /// 指向 kaya 生成 catalog 的指针 + 其它 provider + 用户键 + 桌面 app 段。
    fn seed_legacy_codex_config(home: &Path) -> std::path::PathBuf {
        let path = home.join("config.toml");
        std::fs::write(
            &path,
            "model_provider = \"kaya\"\nmodel = \"old-model\"\nmodel_reasoning_effort = \"high\"\n\
             model_catalog_json = \"/tmp/kaya-model-catalog.json\"\n\n\
             [model_providers.\"kaya\"]\nname = \"kaya\"\nbase_url = \"https://old.example/v1\"\n\
             experimental_bearer_token = \"sk-old\"\nwire_api = \"responses\"\n\n\
             [model_providers.\"openai\"]\nname = \"OpenAI\"\nbase_url = \"https://api.openai.com/v1\"\n\n\
             [desktop]\nfollowUpQueueMode = \"steer\"\n",
        )
        .unwrap();
        path
    }

    fn read_codex_profile(home: &Path) -> toml::Table {
        toml::from_str(&std::fs::read_to_string(home.join("kaya.config.toml")).unwrap()).unwrap()
    }

    /// 2026-10-24:codex 的思考档位 = profile 的 `model_reasoning_effort`
    /// (官方 config-basic → Reasoning effort)。有显式默认档才写、没声明
    /// 就摘键;读回判定(`codex_catalog_metadata_covers_with`)必须发现漂移。
    #[test]
    fn codex_apply_writes_reasoning_effort_and_covers_detects_drift() {
        let home = tempfile::tempdir().unwrap();
        let mut row = catalog_row("kaya/deepseek-chat", "Deepseek", Some(131_072));
        row.capabilities = vec!["tool_use".into(), "thinking".into()];
        row.thinking_efforts = vec!["low".into(), "high".into(), "max".into()];
        row.thinking_default = Some("high".into());
        let rows = vec![row];

        let make_args = |rows: Vec<crate::agent_model_sync::CatalogProjectionRow>| {
            let mut a = args(
                "http://127.0.0.1:19737",
                "kayagw_codex_x",
                "kaya/deepseek-chat",
            );
            a.default_alias = "kaya/deepseek-chat".into();
            a.catalog_models = rows;
            a
        };
        codex_apply_with(home.path(), &make_args(rows.clone()), None).unwrap();
        let profile = read_codex_profile(home.path());
        assert_eq!(
            profile["model_reasoning_effort"].as_str(),
            Some("high"),
            "codex 必须写 model_reasoning_effort(否则只有默认档、用户没得选)"
        );
        assert!(
            codex_catalog_metadata_covers_with(home.path(), &rows, &|| true),
            "apply 后必须判覆盖"
        );

        // 档位漂移 → 不覆盖(apply 会重写)。
        let path = home.path().join("kaya.config.toml");
        let mut t: toml::Table = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        t.insert("model_reasoning_effort".into(), "low".into());
        std::fs::write(&path, toml::to_string(&t).unwrap()).unwrap();
        assert!(
            !codex_catalog_metadata_covers_with(home.path(), &rows, &|| true),
            "model_reasoning_effort 漂移必须判不覆盖"
        );

        // 库行没声明默认档 → apply 摘键(不留旧模型 / 旧档位的残留)。
        let mut no_default = catalog_row("kaya/deepseek-chat", "Deepseek", Some(131_072));
        no_default.capabilities = vec!["tool_use".into(), "thinking".into()];
        no_default.thinking_efforts = vec!["low".into(), "high".into()];
        codex_apply_with(home.path(), &make_args(vec![no_default]), None).unwrap();
        let profile = read_codex_profile(home.path());
        assert!(
            profile.get("model_reasoning_effort").is_none(),
            "未声明默认档必须摘键: {profile:?}"
        );
    }

    #[test]
    fn codex_apply_writes_profile_and_strips_legacy_top_level() {
        let home = tempfile::tempdir().unwrap();
        let config_path = seed_legacy_codex_config(home.path());

        apply_config(
            "codex",
            home.path(),
            &args("https://api.kimi.com/coding/v1", "sk-1", "kimi-for-coding"),
        )
        .unwrap();

        // profile 文件自包含:顶层指针 + provider 块 + bearer
        let profile = read_codex_profile(home.path());
        assert_eq!(profile["model_provider"].as_str(), Some("kaya"));
        assert_eq!(profile["model"].as_str(), Some("kimi-for-coding"));
        let kaya = &profile["model_providers"]["kaya"];
        assert_eq!(
            kaya["base_url"].as_str(),
            Some("https://api.kimi.com/coding/v1")
        );
        assert_eq!(kaya["wire_api"].as_str(), Some("responses"));
        assert_eq!(kaya["experimental_bearer_token"].as_str(), Some("sk-1"));

        // 顶层 config.toml:kaya 痕迹全清,app 段/用户键/其它 provider 保留
        let config: toml::Table =
            toml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert!(config.get("model_provider").is_none());
        assert!(config.get("model").is_none());
        assert!(
            config.get("model_catalog_json").is_none(),
            "指向 kaya 生成 catalog 的指针必须清除"
        );
        assert!(config["model_providers"].get("kaya").is_none());
        assert_eq!(config["model_reasoning_effort"].as_str(), Some("high"));
        assert!(config["model_providers"]["openai"].is_table());
        assert_eq!(
            config["desktop"]["followUpQueueMode"].as_str(),
            Some("steer")
        );
        // 清理走备份约定
        assert!(home.path().join("config.toml.bak").exists());

        // get 从 profile 读,状态路径指向 profile 文件
        let s = get_status("codex", home.path()).unwrap();
        assert!(s.supported);
        assert_eq!(
            s.base_url.as_deref(),
            Some("https://api.kimi.com/coding/v1")
        );
        assert_eq!(s.model.as_deref(), Some("kimi-for-coding"));
        assert!(s.has_api_key);
        let profile_display = home.path().join("kaya.config.toml").display().to_string();
        assert_eq!(s.config_path.as_deref(), Some(profile_display.as_str()));
    }

    #[test]
    fn codex_apply_backs_up_existing_profile_but_not_first_create() {
        let home = tempfile::tempdir().unwrap();
        apply_config("codex", home.path(), &args("https://a/v1", "sk-1", "m1")).unwrap();
        // 首次创建 profile 无旧文件可备份,不产生 .bak
        assert!(!home.path().join("kaya.config.toml.bak").exists());
        apply_config("codex", home.path(), &args("https://b/v1", "sk-2", "m2")).unwrap();
        let bak = std::fs::read_to_string(home.path().join("kaya.config.toml.bak")).unwrap();
        assert!(bak.contains("https://a/v1"), "备份应是上一版内容: {bak}");
    }

    /// 2026-09-12:catalog 生成失败不再静默 —— 返回可上报的 warn 消息,
    /// 由 sync 层写成 app_log(tag models)并带进结果;apply 本身照常成功。
    #[test]
    fn codex_apply_reports_warning_when_catalog_binary_missing() {
        let home = tempfile::tempdir().unwrap();
        let warnings = codex_apply_with(
            home.path(),
            &args("https://api.deepseek.com/v1", "sk-1", "deepseek-flash"),
            None,
        )
        .expect("catalog 失败不得让 apply 报错");
        assert_eq!(warnings.len(), 1, "缺二进制必须带一条警告: {warnings:?}");
        // 2026-10-07 review R1:警告是 sentinel,措辞归前端 localizeAgentError。
        assert_eq!(warnings[0], "agent_model_catalog_warning:no_binary");
        // 主配置照常写入(警告不阻断)
        let profile = read_codex_profile(home.path());
        assert_eq!(profile["model"].as_str(), Some("deepseek-flash"));
    }

    /// 2026-10-06:无 catalog 指针的 drift 判定按 codex 是否在场分流 ——
    /// 在场 → drift(sync 重写一次自愈,「先绑模型、后装 codex」场景);
    /// 缺席 → 维持 in-sync(不每次同步反复重写 + 告警)。detect 结果经
    /// 参数注入,与测试机器是否真装 codex 无关。
    #[test]
    fn codex_catalog_covers_without_pointer_depends_on_codex_presence() {
        let home = tempfile::tempdir().unwrap();
        let warnings = codex_apply_with(
            home.path(),
            &args("https://api.deepseek.com/v1", "sk-1", "deepseek-flash"),
            None,
        )
        .unwrap();
        assert_eq!(warnings.len(), 1, "无 codex 时 apply 跳过 catalog");
        assert!(
            !codex_catalog_covers_with(home.path(), "deepseek-flash", &[], &|| true),
            "无指针 + codex 在场 → drift(触发自愈重写)"
        );
        assert!(
            codex_catalog_covers_with(home.path(), "deepseek-flash", &[], &|| false),
            "无指针 + codex 缺席 → 不强制重试"
        );
    }

    /// profile 损坏(parse 失败)→ true:那不是「陈旧 catalog」,
    /// 由 apply 路径自己报错,不靠这里反复重写。文件不存在则走
    /// 无指针分支(read_toml_table 对 NotFound 返回空表),与
    /// 「从未生成成功」同口径:codex 在场判 drift、缺席不强制。
    #[test]
    fn codex_catalog_covers_treats_unreadable_profile_as_in_sync() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("kaya.config.toml"), "not [valid").unwrap();
        assert!(codex_catalog_covers_with(home.path(), "m1", &[], &|| true));
        let home2 = tempfile::tempdir().unwrap();
        assert!(!codex_catalog_covers_with(home2.path(), "m1", &[], &|| {
            true
        }));
        assert!(codex_catalog_covers_with(home2.path(), "m1", &[], &|| {
            false
        }));
    }

    /// 有指针时维持 2026-09-12 语义:catalog 覆盖目标模型 → true;缺模型
    /// 或指针悬空 → false(detect 结果不参与这两个分支)。
    #[test]
    fn codex_catalog_covers_checks_pointer_target() {
        let home = tempfile::tempdir().unwrap();
        let catalog = home.path().join(CODEX_CATALOG_FILE);
        std::fs::write(&catalog, r#"{"models":[{"slug":"m1"}]}"#).unwrap();
        let pointer = toml::Value::String(catalog.display().to_string()).to_string();
        std::fs::write(
            home.path().join("kaya.config.toml"),
            format!("model_catalog_json = {pointer}\nmodel = \"m1\"\n"),
        )
        .unwrap();
        assert!(codex_catalog_covers_with(home.path(), "m1", &[], &|| true));
        assert!(!codex_catalog_covers_with(home.path(), "m2", &[], &|| {
            false
        }));
        std::fs::remove_file(&catalog).unwrap();
        assert!(
            !codex_catalog_covers_with(home.path(), "m1", &[], &|| false),
            "指针悬空 → drift"
        );
    }

    /// 反例:codex 二进制可用且输出合法时不得报假警告,并真的生成
    /// 以目标模型置顶的 catalog。
    #[cfg(unix)]
    #[test]
    fn codex_apply_returns_no_warning_when_catalog_synced() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let fake = home.path().join("fake-codex");
        std::fs::write(
            &fake,
            "#!/bin/sh\nprintf '%s' '{\"models\":[{\"slug\":\"gpt-5.5\",\"base_instructions\":\"You are Codex.\"}]}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut a = args("https://api.deepseek.com/v1", "sk-1", "deepseek-flash");
        a.catalog_models = vec![codex_row("deepseek-flash", "deepseek-flash", None, 0)];
        let warnings = codex_apply_with(home.path(), &a, Some(&fake)).expect("apply 成功");
        assert!(warnings.is_empty(), "成功路径不能有警告: {warnings:?}");
        let catalog: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home.path().join(CODEX_CATALOG_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            catalog["models"][0]["slug"].as_str(),
            Some("deepseek-flash"),
            "首条必须是被绑定的目标模型"
        );
        assert_eq!(
            catalog["models"].as_array().unwrap().len(),
            1,
            "严格接管:只有 kaya 别名行,bundled 的 gpt-5.5 不并回"
        );
    }

    #[test]
    fn codex_empty_api_key_carries_bearer_from_legacy_config() {
        // 空 key = 不改动(同 claude/kimi 约定):旧版 config.toml 里的
        // bearer 必须随迁移搬进 profile,不能被静默清掉。
        let home = tempfile::tempdir().unwrap();
        seed_legacy_codex_config(home.path());
        apply_config("codex", home.path(), &args("https://x/v1", "", "m1")).unwrap();
        let profile = read_codex_profile(home.path());
        assert_eq!(
            profile["model_providers"]["kaya"]["experimental_bearer_token"].as_str(),
            Some("sk-old")
        );
        assert!(get_status("codex", home.path()).unwrap().has_api_key);
    }

    #[test]
    fn codex_empty_api_key_carries_bearer_from_existing_profile() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("kaya.config.toml"),
            "model_provider = \"kaya\"\nmodel = \"old\"\n\n[model_providers.\"kaya\"]\n\
             name = \"kaya\"\nbase_url = \"https://old.example/v1\"\nexperimental_bearer_token = \"sk-prof\"\n",
        )
        .unwrap();
        apply_config("codex", home.path(), &args("https://x/v1", "", "m1")).unwrap();
        let profile = read_codex_profile(home.path());
        assert_eq!(
            profile["model_providers"]["kaya"]["experimental_bearer_token"].as_str(),
            Some("sk-prof")
        );
        // 没有旧版 config.toml 时不得创建它
        assert!(!home.path().join("config.toml").exists());
    }

    #[test]
    fn codex_apply_leaves_foreign_provider_config_untouched() {
        // 顶层 model_provider 指向用户自己的 provider(非 kaya)时,
        // config.toml 一个字节都不动,也不产生 .bak。
        let home = tempfile::tempdir().unwrap();
        let text = "model_provider = \"other\"\nmodel = \"x\"\n\n[model_providers.\"other\"]\nname = \"o\"\nbase_url = \"https://o.example/v1\"\n";
        let config_path = home.path().join("config.toml");
        std::fs::write(&config_path, text).unwrap();
        apply_config(
            "codex",
            home.path(),
            &args("https://api.kimi.com/coding/v1", "sk-1", "m1"),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), text);
        assert!(!home.path().join("config.toml.bak").exists());
        assert!(home.path().join("kaya.config.toml").exists());
    }

    #[test]
    fn codex_profile_survives_desktop_app_rewrite_of_base_config() {
        // 方案 B 存在理由的叙事级回归(2026-09-09):kaya 配置已落在
        // profile 后,ChatGPT 桌面 app 随后改写 base config.toml(顶层
        // 指针拨回 openai、写自己的 model 与 app 段)。此后:
        // 1) get 仍回 kaya 配置(profile 优先,不受 app 改写影响);
        // 2) 用户再次从 kaya 侧 apply(换模型):只更新 profile,base
        //    config.toml 保持 app 写的内容一个字节不动(无 kaya 痕迹可清,
        //    不产生 .bak)——不迁回、不误清 app 段。
        let home = tempfile::tempdir().unwrap();
        apply_config(
            "codex",
            home.path(),
            &args("https://api.kimi.com/coding/v1", "sk-1", "kimi-for-coding"),
        )
        .unwrap();

        // app 改写 base(此前不存在 config.toml,app 自建官方形态)
        let app_text = "model_provider = \"openai\"\nmodel = \"gpt-6-astra\"\n\
                        model_reasoning_effort = \"high\"\n\n\
                        [model_providers.\"openai\"]\nname = \"OpenAI\"\nbase_url = \"https://api.openai.com/v1\"\n\n\
                        [desktop]\nfollowUpQueueMode = \"steer\"\n";
        let config_path = home.path().join("config.toml");
        std::fs::write(&config_path, app_text).unwrap();

        // 1) get 仍读到 profile 的 kaya 配置
        let s = get_status("codex", home.path()).unwrap();
        assert_eq!(
            s.base_url.as_deref(),
            Some("https://api.kimi.com/coding/v1"),
            "app 改写 base 后 get 不得被拨回官方"
        );
        assert_eq!(s.model.as_deref(), Some("kimi-for-coding"));
        assert!(s.has_api_key);

        // 2) 再次 apply:profile 换模型,base 逐字节不动、无 .bak
        apply_config(
            "codex",
            home.path(),
            &args("https://api.kimi.com/coding/v1", "", "deepseek-v4-flash"),
        )
        .unwrap();
        let profile = read_codex_profile(home.path());
        assert_eq!(profile["model"].as_str(), Some("deepseek-v4-flash"));
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            app_text,
            "base config.toml 是 app 的地盘,kaya 不得改动"
        );
        assert!(!home.path().join("config.toml.bak").exists());
    }

    #[test]
    fn codex_get_prefers_profile_and_falls_back_to_legacy() {
        // 旧版布局(无 profile):仍从 config.toml 顶层读(重新 apply 即迁移)
        let home = tempfile::tempdir().unwrap();
        seed_legacy_codex_config(home.path());
        let s = get_status("codex", home.path()).unwrap();
        assert_eq!(s.base_url.as_deref(), Some("https://old.example/v1"));
        assert_eq!(s.model.as_deref(), Some("old-model"));
        assert!(s.has_api_key);
        let legacy_display = home.path().join("config.toml").display().to_string();
        assert_eq!(s.config_path.as_deref(), Some(legacy_display.as_str()));

        // profile 存在时优先于旧版顶层
        std::fs::write(
            home.path().join("kaya.config.toml"),
            "model_provider = \"kaya\"\nmodel = \"new-model\"\n\n[model_providers.\"kaya\"]\n\
             base_url = \"https://new.example/v1\"\nenv_key = \"MY_KEY\"\n",
        )
        .unwrap();
        let s = get_status("codex", home.path()).unwrap();
        assert_eq!(s.base_url.as_deref(), Some("https://new.example/v1"));
        assert_eq!(s.model.as_deref(), Some("new-model"));
        assert!(s.has_api_key, "profile 块的 env_key 同样视为已配置");
        let profile_display = home.path().join("kaya.config.toml").display().to_string();
        assert_eq!(s.config_path.as_deref(), Some(profile_display.as_str()));
    }

    #[test]
    fn codex_get_without_model_provider_returns_empty_status() {
        // model_provider 缺省(= 官方 openai 登录)时回空状态,不误报。
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("config.toml"), "model = \"gpt-5\"\n").unwrap();
        let s = get_status("codex", home.path()).unwrap();
        assert!(s.supported);
        assert!(s.base_url.is_none());
        assert!(!s.has_api_key);
        // 配置文件不存在同样回空
        let home2 = tempfile::tempdir().unwrap();
        assert!(get_status("codex", home2.path())
            .unwrap()
            .base_url
            .is_none());
    }

    #[test]
    fn codex_env_key_counts_as_configured_and_survives_rebuild() {
        // 2026-09-08 review 修复:用户手改 kaya 块用官方推荐的 env_key
        // 时,状态卡片不得显示「未配置」;空 key apply 整块重建也不得
        // 把 env_key 丢掉(2026-09-09 起从旧版 config.toml 搬进 profile)。
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("config.toml"),
            "model_provider = \"kaya\"\nmodel = \"old\"\n\n[model_providers.\"kaya\"]\n\
             name = \"kaya\"\nbase_url = \"https://old.example/v1\"\nenv_key = \"MY_PROVIDER_KEY\"\n",
        )
        .unwrap();
        let s = get_status("codex", home.path()).unwrap();
        assert!(s.has_api_key, "env_key 应视为已配置 key");
        apply_config("codex", home.path(), &args("https://x/v1", "", "m1")).unwrap();
        let profile = read_codex_profile(home.path());
        assert_eq!(
            profile["model_providers"]["kaya"]["env_key"].as_str(),
            Some("MY_PROVIDER_KEY"),
            "空 key 迁移不得丢 env_key"
        );
        assert!(profile["model_providers"]["kaya"]
            .get("experimental_bearer_token")
            .is_none());
        // 再次空 key apply:从 profile 自身搬回
        apply_config("codex", home.path(), &args("https://x/v1", "", "m1")).unwrap();
        let profile = read_codex_profile(home.path());
        assert_eq!(
            profile["model_providers"]["kaya"]["env_key"].as_str(),
            Some("MY_PROVIDER_KEY")
        );
        // 显式给了新 key 时走 bearer,不残留 env_key(避免两种机制并存歧义)
        apply_config("codex", home.path(), &args("https://x/v1", "sk-new", "m1")).unwrap();
        let profile = read_codex_profile(home.path());
        assert_eq!(
            profile["model_providers"]["kaya"]["experimental_bearer_token"].as_str(),
            Some("sk-new")
        );
        assert!(profile["model_providers"]["kaya"].get("env_key").is_none());
    }

    // —— codex 模型目录(model_catalog_json,2026-09-08)——

    /// donor 夹具:带 base_instructions 的 gpt-5.5 + 无指令模板的裸条目。
    fn catalog_fixture() -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({"slug": "bare-model", "visibility": "list"}),
            serde_json::json!({
                "slug": "gpt-5.5",
                "display_name": "GPT-5.5",
                "base_instructions": "You are Codex…",
                "context_window": 272000,
                "max_context_window": 272000,
                "priority": 12,
                "visibility": "list",
                "additional_speed_tiers": ["fast"],
                "service_tiers": [{"id": "priority"}],
                "availability_nux": {"message": "new!"},
                // bundled 目录里 11 个模型**全部**声明视觉输入
                // (`codex debug models --bundled`,codex-cli 0.153.4
                // 2026-10-20 实测)—— donor 形状照抄,覆写行为才有意义。
                "input_modalities": ["text", "image"],
                "default_reasoning_level": "medium",
                "supported_reasoning_levels": [
                    {"effort": "low", "description": "Low donor"},
                    {"effort": "medium", "description": "Medium donor"},
                    {"effort": "high", "description": "High donor"},
                    {"effort": "xhigh", "description": "Extra high donor"},
                ],
            }),
        ]
    }

    /// codex 投影行 fixture(2026-10-19 全量目录 Task 13):adapter / priority
    /// 可调 —— 绑定模型行 priority 0(投影排序保证置顶),其余候选 1/2。
    fn codex_row(
        alias: &str,
        display: &str,
        adapter: Option<&str>,
        priority: u8,
    ) -> crate::agent_model_sync::CatalogProjectionRow {
        crate::agent_model_sync::CatalogProjectionRow {
            alias: alias.into(),
            upstream_model: String::new(),
            codex_native: false,
            codex_max_context_window: None,
            display: display.into(),
            context_window: None,
            max_output_tokens: None,
            vision: true,
            adapter: adapter.map(str::to_string),
            priority,
            display_name: None,
            capabilities: vec!["tool_use".to_string()],
            vision_effective: true,
            thinking_efforts: Vec::new(),
            thinking_default: None,
        }
    }

    /// 2026-10-19(全量目录 Task 13):catalog 只输出 kaya 别名行(原生 +
    /// 适配),bundled / 用户自定义条目一律不并回 —— 网关形态是严格接管,
    /// picker 即全量目录投影。donor(bundled)只提供 base_instructions 等
    /// 元数据模板,自身不落输出。
    #[test]
    fn codex_catalog_contains_only_kaya_aliases_and_adapter_rows() {
        let base = catalog_fixture();
        let rows = vec![
            codex_row("kaya/b1", "Bound (b1)", None, 0),
            codex_row("kaya/c1", "ChatOnly (c1)", Some("responses_to_chat"), 2),
        ];
        let catalog = build_codex_model_catalog(&base, "kaya/b1", &rows).unwrap();
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(models.len(), 2, "只有投影行,一行一条目: {models:?}");
        assert!(models
            .iter()
            .all(|m| m["slug"].as_str().unwrap().starts_with("kaya/")));
        assert!(models.iter().any(|m| m["slug"] == "kaya/c1"));
        assert!(models
            .iter()
            .all(|m| m["slug"] != "gpt-5.5" && m["slug"] != "bare-model"));
        // 绑定模型行置顶(投影排序);适配行带 `· Responses→Chat` 标记,原生行不带
        assert_eq!(models[0]["slug"], "kaya/b1");
        assert_eq!(models[0]["priority"], 0);
        assert_eq!(models[0]["description"], "Bound (b1) (via Kaya)");
        let adapted = &models[1];
        assert_eq!(adapted["slug"], "kaya/c1");
        assert_eq!(adapted["priority"], 2);
        assert_eq!(
            adapted["description"],
            "ChatOnly (c1) (via Kaya) · Responses→Chat"
        );
        // 指令模板随 donor 克隆(codex 缺了它整份解析失败)
        assert!(models
            .iter()
            .all(|m| m["base_instructions"].as_str() == Some("You are Codex…")));
    }

    /// 2026-10-20(批次一 spec §3.3):catalog 的视觉能力按投影有效值覆写,
    /// 不再整体继承 donor —— bundled 里每个模型都声明
    /// `input_modalities = ["text","image"]`,纯文本模型经网关接进来会被
    /// 误判可发图(实发即 400)。字段名以 `codex debug models --bundled`
    /// 实测为准:目录里没有 `supports_vision`,走 `input_modalities`。
    #[test]
    fn codex_catalog_overwrites_vision_modalities() {
        let with_vision = |alias: &str| {
            let mut row = codex_row(alias, "Row", None, 0);
            row.vision_effective = true;
            row
        };
        let without_vision = |alias: &str| {
            let mut row = codex_row(alias, "Row", None, 0);
            row.vision_effective = false;
            row
        };
        let catalog = build_codex_model_catalog(
            &catalog_fixture(),
            "kaya/b1",
            &[with_vision("kaya/b1"), without_vision("kaya/t1")],
        )
        .unwrap();
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(
            models[0]["input_modalities"],
            serde_json::json!(["text", "image"]),
            "vision 有效 on:保留 donor 的 text 并带 image"
        );
        assert_eq!(
            models[1]["input_modalities"],
            serde_json::json!(["text"]),
            "vision 有效 off:剥掉 donor 继承来的 image"
        );
        // donor 缺该字段(老 codex 目录形态)→ 至少补出 text。
        let bare = vec![serde_json::json!({
            "slug": "gpt-5.5",
            "base_instructions": "You are Codex…",
        })];
        let catalog =
            build_codex_model_catalog(&bare, "kaya/b1", &[without_vision("kaya/b1")]).unwrap();
        assert_eq!(
            catalog["models"][0]["input_modalities"],
            serde_json::json!(["text"]),
            "donor 无 input_modalities 时按投影有效值给最小集合"
        );
    }

    #[test]
    fn codex_catalog_detects_metadata_edits_without_slug_changes() {
        let home = tempfile::tempdir().unwrap();
        let mut row = codex_row("kaya/m", "Model", None, 0);
        row.context_window = Some(262144);
        row.vision_effective = false;
        let catalog =
            build_codex_model_catalog(&catalog_fixture(), &row.alias, &[row.clone()]).unwrap();
        let catalog_path = home.path().join("models.json");
        std::fs::write(&catalog_path, catalog.to_string()).unwrap();
        let profile = toml::Table::from_iter([(
            "model_catalog_json".into(),
            toml::Value::String(catalog_path.display().to_string()),
        )]);
        std::fs::write(
            config_path_for("codex", home.path()).unwrap(),
            toml::to_string(&profile).unwrap(),
        )
        .unwrap();
        assert!(codex_catalog_metadata_covers_with(
            home.path(),
            &[row.clone()],
            &|| true
        ));
        let mut changed = row.clone();
        changed.vision_effective = true;
        assert!(!codex_catalog_metadata_covers_with(
            home.path(),
            &[changed],
            &|| true
        ));
        let mut changed = row.clone();
        changed.context_window = Some(131072);
        assert!(!codex_catalog_metadata_covers_with(
            home.path(),
            &[changed],
            &|| true
        ));
        let mut changed = row.clone();
        changed.priority = 2;
        assert!(!codex_catalog_metadata_covers_with(
            home.path(),
            &[changed],
            &|| true
        ));
        let mut changed = row.clone();
        changed.adapter = Some(crate::gateway_tauri::ADAPTER_RESPONSES_TO_CHAT.into());
        assert!(!codex_catalog_metadata_covers_with(
            home.path(),
            &[changed],
            &|| true
        ));
        let mut changed = row.clone();
        changed.display = "Renamed".into();
        assert!(!codex_catalog_metadata_covers_with(
            home.path(),
            &[changed],
            &|| true
        ));
        // 只改档位也必须触发重写;重建后默认档再漂移仍应被检出。
        let mut changed = row.clone();
        changed.thinking_efforts = vec!["low".into(), "high".into(), "max".into()];
        changed.thinking_default = Some("max".into());
        assert!(!codex_catalog_metadata_covers_with(
            home.path(),
            &[changed.clone()],
            &|| true
        ));
        let rebuilt =
            build_codex_model_catalog(&catalog_fixture(), &changed.alias, &[changed.clone()])
                .unwrap();
        std::fs::write(&catalog_path, rebuilt.to_string()).unwrap();
        assert!(codex_catalog_metadata_covers_with(
            home.path(),
            &[changed.clone()],
            &|| true
        ));
        changed.thinking_default = Some("high".into());
        assert!(!codex_catalog_metadata_covers_with(
            home.path(),
            &[changed],
            &|| true
        ));
        // 二进制缺席时不可重建,不因显示元数据 drift 误判失败。
        assert!(codex_catalog_metadata_covers_with(
            home.path(),
            &[row.clone()],
            &|| false
        ));
        std::fs::write(&catalog_path, "{}").unwrap();
        assert!(!codex_catalog_metadata_covers_with(
            home.path(),
            &[row.clone()],
            &|| true
        ));
        assert!(codex_catalog_metadata_covers_with(
            home.path(),
            &[row.clone()],
            &|| false
        ));
    }

    #[test]
    fn codex_catalog_metadata_detects_stale_kaya_pointer_without_binary_and_strips_once() {
        let home = tempfile::tempdir().unwrap();
        let mut row = codex_row("kaya/m", "Model", None, 0);
        row.context_window = Some(262_144);
        let catalog =
            build_codex_model_catalog(&catalog_fixture(), &row.alias, &[row.clone()]).unwrap();
        let catalog_path = home.path().join(CODEX_CATALOG_FILE);
        std::fs::write(&catalog_path, catalog.to_string()).unwrap();

        let profile_path = config_path_for("codex", home.path()).unwrap();
        let mut a = args("http://127.0.0.1:19737", "kayagw_codex_x", &row.alias);
        a.default_alias = row.alias.clone();
        a.catalog_models = vec![row.clone()];
        codex_apply_with(home.path(), &a, None).unwrap();
        // 先写入真实有效的 kaya-model-catalog.json 与指向它的指针
        std::fs::write(&catalog_path, catalog.to_string()).unwrap();
        let mut profile = read_toml_table(&profile_path).unwrap();
        profile.insert(
            "model_catalog_json".into(),
            toml::Value::String(catalog_path.display().to_string()),
        );
        std::fs::write(&profile_path, toml::to_string_pretty(&profile).unwrap()).unwrap();

        assert!(codex_catalog_metadata_covers_with(
            home.path(),
            &[row.clone()],
            &|| false
        ));
        assert!(!codex_kaya_catalog_pointer_absent(&profile_path));

        // 无 codex 二进制时修改模型元数据，kaya 自有指针下的陈旧 catalog 必须被检出。
        let mut drifted = row.clone();
        drifted.context_window = Some(131_072);
        assert!(!codex_catalog_metadata_covers_with(
            home.path(),
            &[drifted.clone()],
            &|| false
        ));

        // 触发一次 codex_apply_with(..., None) 摘除陈旧 kaya 指针，之后 covers 恢复为 true。
        a.catalog_models = vec![drifted.clone()];
        let warnings = codex_apply_with(home.path(), &a, None).unwrap();
        assert_eq!(
            warnings,
            vec!["agent_model_catalog_warning:no_binary".to_string()]
        );
        assert!(codex_kaya_catalog_pointer_absent(&profile_path));
        assert!(codex_catalog_metadata_covers_with(
            home.path(),
            &[drifted],
            &|| false
        ));
    }

    #[test]
    fn codex_kaya_catalog_pointer_absent_handles_missing_parse_error_and_pointers() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        assert!(codex_kaya_catalog_pointer_absent(&missing));

        let invalid = dir.path().join("invalid.toml");
        std::fs::write(&invalid, "model_catalog_json = [unterminated").unwrap();
        assert!(!codex_kaya_catalog_pointer_absent(&invalid));

        let user_ptr = dir.path().join("user.toml");
        std::fs::write(&user_ptr, "model_catalog_json = \"/tmp/custom.json\"\n").unwrap();
        assert!(codex_kaya_catalog_pointer_absent(&user_ptr));

        let kaya_ptr = dir.path().join("kaya.toml");
        std::fs::write(
            &kaya_ptr,
            format!(
                "model_catalog_json = {}\n",
                toml::Value::String(dir.path().join(CODEX_CATALOG_FILE).display().to_string())
            ),
        )
        .unwrap();
        assert!(!codex_kaya_catalog_pointer_absent(&kaya_ptr));
    }

    /// 截图回归:donor 只到 xhigh,目标模型声明 low/high/max 时,原生目录
    /// 必须逐行投影目标值,而不是把 donor 的档位冒充成当前模型能力。
    #[test]
    fn codex_catalog_projects_row_reasoning_levels_and_default() {
        let mut row = codex_row(
            "kaya/deepseek-v4-1-flash",
            "OpenCode Go (deepseek-v4.1-flash)",
            None,
            0,
        );
        row.thinking_efforts = vec!["low".into(), "high".into(), "max".into(), "ultra".into()];
        row.thinking_default = Some("max".into());
        let alias = row.alias.clone();
        let catalog = build_codex_model_catalog(&catalog_fixture(), &alias, &[row]).unwrap();
        let entry = &catalog["models"][0];
        let levels = entry["supported_reasoning_levels"].as_array().unwrap();
        assert_eq!(
            levels
                .iter()
                .map(|v| v["effort"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["low", "high", "max", "ultra"]
        );
        assert_eq!(levels[0]["description"], "Low donor");
        assert_eq!(levels[1]["description"], "High donor");
        assert_eq!(levels[2]["description"], "max");
        assert_eq!(levels[3]["description"], "ultra");
        assert_eq!(entry["default_reasoning_level"], "max");
    }

    #[test]
    fn codex_catalog_unknown_or_invalid_reasoning_does_not_inherit_donor() {
        let unknown = codex_row("kaya/unknown", "Unknown", None, 0);
        let alias = unknown.alias.clone();
        let catalog = build_codex_model_catalog(&catalog_fixture(), &alias, &[unknown]).unwrap();
        assert_eq!(
            catalog["models"][0]["supported_reasoning_levels"],
            serde_json::json!([])
        );
        assert!(catalog["models"][0]["default_reasoning_level"].is_null());

        let mut invalid = codex_row("kaya/invalid", "Invalid", None, 0);
        invalid.thinking_efforts = vec!["low".into(), "high".into()];
        invalid.thinking_default = Some("max".into());
        let alias = invalid.alias.clone();
        let catalog = build_codex_model_catalog(&catalog_fixture(), &alias, &[invalid]).unwrap();
        assert!(catalog["models"][0]["default_reasoning_level"].is_null());
    }

    #[test]
    fn codex_catalog_build_uses_known_context_and_omits_unknown_context() {
        let mut row = codex_row("kaya/b1", "Bound (b1)", None, 0);
        row.context_window = Some(200_000);
        let catalog = build_codex_model_catalog(&catalog_fixture(), "kaya/b1", &[row]).unwrap();
        let first = &catalog["models"].as_array().unwrap()[0];
        assert_eq!(first["context_window"], 200_000);
        assert_eq!(first["max_context_window"], 200_000);
        assert_eq!(first["visibility"], "list");
        assert_eq!(first["supported_in_api"], true);
        assert_eq!(first["additional_speed_tiers"], serde_json::json!([]));
        assert_eq!(first["service_tiers"], serde_json::json!([]));
        assert!(first["availability_nux"].is_null());
        assert!(first["upgrade"].is_null());
        // 未知上下文不从模板继承，也不写入统一窗口。
        let catalog = build_codex_model_catalog(
            &catalog_fixture(),
            "kaya/b1",
            &[codex_row("kaya/b1", "Bound (b1)", None, 0)],
        )
        .unwrap();
        let first = &catalog["models"].as_array().unwrap()[0];
        assert!(first.get("context_window").is_none());
        assert!(first.get("max_context_window").is_none());
    }

    #[test]
    fn codex_catalog_uses_exact_subscription_template_and_separate_window_override_limit() {
        let mut templates = catalog_fixture();
        templates[1]["comp_hash"] = "wrong-hash".into();
        templates.push(serde_json::json!({
            "slug": "gpt-6.2-sol",
            "model_messages": {"instructions_template": "Sol-specific Codex prompt"},
            "comp_hash": "exact-hash",
            "context_window": 500_000,
            "max_context_window": 1_000_000,
            "supported_reasoning_levels": [{"effort": "low", "description": "Sol Low"}],
        }));
        let mut native = codex_row("kaya/sol", "Sol", None, 0);
        native.codex_native = true;
        native.upstream_model = "gpt-6.2-sol".into();
        native.context_window = Some(500_000);
        native.codex_max_context_window = Some(1_000_000);
        native.thinking_efforts = vec!["low".into(), "xhigh".into()];
        let adapted = codex_row("kaya/adapted", "Adapted", Some("responses_to_chat"), 2);
        let catalog =
            build_codex_model_catalog(&templates, "kaya/sol", &[native, adapted]).unwrap();
        let sol = &catalog["models"][0];
        assert_eq!(
            sol["model_messages"]["instructions_template"],
            "Sol-specific Codex prompt"
        );
        assert_eq!(sol["context_window"], 500_000);
        assert_eq!(sol["max_context_window"], 1_000_000);
        assert_eq!(
            sol["supported_reasoning_levels"][0]["description"],
            "Sol Low"
        );
        assert_eq!(sol["comp_hash"], "exact-hash");
        assert!(catalog["models"][1].get("comp_hash").is_none());
    }

    #[test]
    fn codex_catalog_build_dedupes_and_skips_without_donor() {
        // 与绑定行同 alias 的投影行只出现一次(防御重复)
        let rows = vec![
            codex_row("kaya/b1", "Bound (b1)", None, 0),
            codex_row("kaya/b1", "dup", None, 1),
        ];
        let catalog = build_codex_model_catalog(&catalog_fixture(), "kaya/b1", &rows).unwrap();
        let slugs: Vec<&str> = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["slug"].as_str())
            .collect();
        assert_eq!(
            slugs.iter().filter(|s| **s == "kaya/b1").count(),
            1,
            "同 alias 只能出现一次: {slugs:?}"
        );
        // 空投影 → None(调用方 sentinel no_donor,不写 catalog)
        assert!(build_codex_model_catalog(&catalog_fixture(), "m1", &[]).is_none());
        // 无 donor(全部缺 base_instructions)→ None,调用方静默跳过
        assert!(build_codex_model_catalog(
            &[serde_json::json!({"slug": "x", "visibility": "list"})],
            "m1",
            &[codex_row("kaya/x", "X", None, 0)]
        )
        .is_none());
        assert!(
            build_codex_model_catalog(&[], "m1", &[codex_row("kaya/x", "X", None, 0)]).is_none()
        );
    }

    /// 2026-10-19(全量目录 Task 13):严格接管后,用户在旧版 config.toml 指过
    /// 的自定义 catalog **不再并入** kaya 生成物(生成物只含 kaya 别名行)——
    /// 指针本身是用户配置,保留在 base config 里不动(裸跑 codex 的用户体验
    /// 归用户自己的 catalog 管)。
    #[test]
    fn codex_catalog_excludes_foreign_entries_but_keeps_user_pointer() {
        // 用户在旧版 config.toml 指过自己的 catalog(非 kaya 生成物):
        // 该指针本身留在 config.toml(不是 kaya 的生成物,不清)。
        let home = tempfile::tempdir().unwrap();
        let custom = home.path().join("my-catalog.json");
        std::fs::write(
            &custom,
            serde_json::json!({"models": [
                {"slug": "my-model", "base_instructions": "You are X", "context_window": 1000}
            ]})
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            home.path().join("config.toml"),
            format!(
                "model_provider = \"kaya\"\nmodel = \"old\"\nmodel_catalog_json = \"{}\"\n\n\
                 [model_providers.\"kaya\"]\nbase_url = \"https://old.example/v1\"\nexperimental_bearer_token = \"sk-old\"\n",
                // Windows 路径含反斜杠,TOML 基本字符串里 `\U` 会被当 unicode
                // 转义(CI windows leg 实测 parse 失败),按 TOML 规则转义;
                // 解析回来的值与原始路径一致,下方断言不受影响。
                custom.display().to_string().replace('\\', "\\\\")
            ),
        )
        .unwrap();
        let mut a = args("https://api.deepseek.com", "", "deepseek-v4-flash");
        a.catalog_models = vec![codex_row("deepseek-v4-flash", "deepseek-v4-flash", None, 0)];
        apply_config("codex", home.path(), &a).unwrap();
        // 非 kaya 生成物的指针保留在 config.toml
        let config: toml::Table =
            toml::from_str(&std::fs::read_to_string(home.path().join("config.toml")).unwrap())
                .unwrap();
        assert_eq!(
            config.get("model_catalog_json").and_then(|v| v.as_str()),
            Some(custom.to_str().unwrap())
        );
        // 合并断言依赖真实 codex 二进制(生成 catalog 才存在),只在
        // live 模式下检查;常规跑不随机器有无 codex 改变断言路径。
        if live_agent_tests_enabled() {
            let profile = read_codex_profile(home.path());
            if let Some(p) = profile.get("model_catalog_json").and_then(|v| v.as_str()) {
                let catalog: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
                let slugs: Vec<&str> = catalog["models"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|m| m["slug"].as_str())
                    .collect();
                assert!(
                    !slugs.contains(&"my-model"),
                    "严格接管:用户自定义条目不并入 kaya 生成 catalog: {slugs:?}"
                );
                assert_eq!(slugs[0], "deepseek-v4-flash");
            }
        }
    }

    // —— 2026-10-19 全量目录 Task 13:codex 全局接管(base config)——

    /// 用户接管前的 base `~/.codex/config.toml` 夹具(自有 provider + 用户键)。
    fn seed_codex_base_config(codex_home: &Path) {
        std::fs::create_dir_all(codex_home).unwrap();
        std::fs::write(
            codex_home.join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"gpt-5\"\nmodel_reasoning_effort = \"high\"\n\n\
             [model_providers.\"openai\"]\nname = \"openai\"\nbase_url = \"https://api.openai.com/v1\"\n\n\
             [desktop]\nfollowUpQueueMode = \"steer\"\n",
        )
        .unwrap();
    }

    fn read_codex_base(codex_home: &Path) -> toml::Table {
        toml::from_str(&std::fs::read_to_string(codex_home.join("config.toml")).unwrap()).unwrap()
    }

    /// 全局接管写 base:网关形态(占位 token + loopback)落 base,用户自有
    /// 键 / provider 块 / app 段一律保留;真实 key 永不落配置。
    #[test]
    fn codex_apply_base_takeover_writes_gateway_form_and_keeps_user_keys() {
        let home = tempfile::tempdir().unwrap();
        seed_codex_base_config(home.path());
        let mut a = args("http://127.0.0.1:4567", "kayagw_codex_test", "kaya/b1");
        a.codex_base_takeover = true;
        // catalog 无二进制 → profile 无指针;base 的 provider/model 照写
        codex_apply_with(home.path(), &a, None).unwrap();
        let base = read_codex_base(home.path());
        assert_eq!(base["model_provider"].as_str(), Some("kaya"));
        assert_eq!(base["model"].as_str(), Some("kaya/b1"));
        let kaya = &base["model_providers"]["kaya"];
        assert_eq!(kaya["base_url"].as_str(), Some("http://127.0.0.1:4567"));
        assert_eq!(
            kaya["experimental_bearer_token"].as_str(),
            Some("kayagw_codex_test"),
            "只写占位 token,真实 key 永不落 base 配置"
        );
        assert_eq!(kaya["wire_api"].as_str(), Some("responses"));
        assert_eq!(
            kaya["http_headers"][kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER]
                .as_str(),
            Some(kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER_VALUE)
        );
        let profile = read_codex_profile(home.path());
        assert_eq!(
            profile["model_providers"]["kaya"]["http_headers"]
                [kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER]
                .as_str(),
            Some(kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER_DISABLED_VALUE),
            "普通 --profile kaya 必须显式禁用全局接管兼容能力"
        );
        let mut effective = base.clone();
        let patch = serde_json::to_value(&profile).unwrap();
        kaya_core::agents::config::deep_merge_toml(&mut effective, patch.as_object().unwrap())
            .unwrap();
        assert_eq!(
            effective["model_providers"]["kaya"]["http_headers"]
                [kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER]
                .as_str(),
            Some(kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER_DISABLED_VALUE),
            "Codex 深合并后的普通 profile 仍不得继承 base 的启用标记"
        );
        // 用户自有内容原样保留
        assert_eq!(base["model_reasoning_effort"].as_str(), Some("high"));
        assert!(base["model_providers"]["openai"].is_table());
        assert_eq!(base["desktop"]["followUpQueueMode"].as_str(), Some("steer"));
    }

    /// 接管关(缺省)→ base 一个字节都不动(快照闸在 sync 层,apply 只看
    /// `codex_base_takeover` 布尔 —— 这是「无快照不覆盖用户配置」降级
    /// 契约在 apply 侧的落点)。
    #[test]
    fn codex_apply_leaves_base_untouched_when_takeover_off() {
        let home = tempfile::tempdir().unwrap();
        seed_codex_base_config(home.path());
        let before = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        let mut a = args("http://127.0.0.1:4567", "kayagw_codex_test", "kaya/b1");
        a.codex_base_takeover = false;
        codex_apply_with(home.path(), &a, None).unwrap();
        let after = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert_eq!(before, after, "接管关:base 逐字不变");
        assert!(
            !home.path().join("config.toml.bak").exists(),
            "零写盘无 .bak"
        );
    }

    /// 三条恢复路径共用的原语:有快照 → 摘 kaya 痕迹 + 按快照写回用户原值
    /// (顶层三键 + model_providers 表条目级合并),读回通过才删快照。
    #[test]
    fn codex_restore_base_restores_user_values_and_removes_kaya() {
        let home = tempfile::tempdir().unwrap();
        let kaya_root = home.path().join(".kaya");
        let codex_home = home.path().join(".codex");
        seed_codex_base_config(&codex_home);
        let base_path = codex_home.join("config.toml");
        // 接管前快照(core 捕获,只经 capture_if_needed —— 不手搓快照文件)
        kaya_core::agents::config_snapshot::capture_if_needed(
            &kaya_root,
            "codex-base",
            &base_path,
            false,
        )
        .unwrap();
        // 模拟接管覆写 + 进程崩溃(无退出写回):base 是 kaya 形态,快照仍在
        // (真实残留 = 接管形态写在用户原文件上,desktop / openai 块保留)。
        std::fs::write(
            &base_path,
            "model_provider = \"kaya\"\nmodel = \"kaya/b1\"\nmodel_reasoning_effort = \"high\"\n\
             model_catalog_json = \"/tmp/kaya-model-catalog.json\"\n\n\
             [model_providers.\"kaya\"]\nname = \"kaya\"\nbase_url = \"http://127.0.0.1:4567\"\n\n\
             [model_providers.\"openai\"]\nname = \"openai\"\nbase_url = \"https://api.openai.com/v1\"\n\n\
             [desktop]\nfollowUpQueueMode = \"steer\"\n",
        )
        .unwrap();
        let mut warnings = Vec::new();
        assert!(
            codex_restore_base_if_needed(&kaya_root, &codex_home, &mut warnings),
            "恢复动了配置"
        );
        let base = read_codex_base(&codex_home);
        assert_eq!(base["model_provider"].as_str(), Some("openai"));
        assert_eq!(base["model"].as_str(), Some("gpt-5"));
        assert!(
            base.get("model_catalog_json").is_none(),
            "用户原本没有 catalog 指针 → 摘除后不复活"
        );
        assert!(base["model_providers"].get("kaya").is_none());
        assert!(base["model_providers"]["openai"].is_table());
        assert_eq!(base["model_reasoning_effort"].as_str(), Some("high"));
        assert_eq!(base["desktop"]["followUpQueueMode"].as_str(), Some("steer"));
        assert!(
            kaya_core::agents::config_snapshot::load_snapshot(&kaya_root, "codex-base").is_none(),
            "恢复后快照已删"
        );
    }

    /// 存量无快照(接管发生在旧版本 / 快照丢失):恢复退化为纯摘除 ——
    /// kaya 痕迹清掉,不重建用户值(与既有 unapply 语义一致)。
    #[test]
    fn codex_restore_base_without_snapshot_strips_only() {
        let home = tempfile::tempdir().unwrap();
        let kaya_root = home.path().join(".kaya");
        let codex_home = home.path().join(".codex");
        std::fs::create_dir_all(&codex_home).unwrap();
        std::fs::write(
            codex_home.join("config.toml"),
            "model_provider = \"kaya\"\nmodel = \"kaya/b1\"\n\n\
             [model_providers.\"kaya\"]\nname = \"kaya\"\nbase_url = \"http://127.0.0.1:4567\"\n\n\
             [model_providers.\"openai\"]\nname = \"openai\"\nbase_url = \"https://api.openai.com/v1\"\n",
        )
        .unwrap();
        let mut warnings = Vec::new();
        assert!(codex_restore_base_if_needed(
            &kaya_root,
            &codex_home,
            &mut warnings
        ));
        let base = read_codex_base(&codex_home);
        assert!(base.get("model_provider").is_none());
        assert!(base.get("model").is_none());
        assert!(base["model_providers"].get("kaya").is_none());
        assert!(
            base["model_providers"]["openai"].is_table(),
            "用户 provider 保留"
        );
    }

    /// base 无 kaya 痕迹且无快照 → 零写盘(幂等,常规轮不误伤 .bak)。
    #[test]
    fn codex_restore_base_noop_when_clean() {
        let home = tempfile::tempdir().unwrap();
        let kaya_root = home.path().join(".kaya");
        let codex_home = home.path().join(".codex");
        seed_codex_base_config(&codex_home);
        let before = std::fs::read_to_string(codex_home.join("config.toml")).unwrap();
        let mut warnings = Vec::new();
        assert!(!codex_restore_base_if_needed(
            &kaya_root,
            &codex_home,
            &mut warnings
        ));
        assert_eq!(
            std::fs::read_to_string(codex_home.join("config.toml")).unwrap(),
            before,
            "逐字不变"
        );
        assert!(warnings.is_empty());
    }

    /// §18.7:catalog 必须**同时覆盖**目标 model 与全部扩列 extra slug 才
    /// 算 in sync —— 缺一个即 drift,sync 重写一次自愈(库新增条目后
    /// codex picker 下次 sync 即刷新)。
    #[test]
    fn codex_catalog_covers_requires_all_extra_slugs() {
        let home = tempfile::tempdir().unwrap();
        let catalog = home.path().join(CODEX_CATALOG_FILE);
        std::fs::write(
            &catalog,
            r#"{"models":[{"slug":"kaya/deepseek"},{"slug":"kaya/glm-4-6"}]}"#,
        )
        .unwrap();
        let pointer = toml::Value::String(catalog.display().to_string()).to_string();
        std::fs::write(
            home.path().join("kaya.config.toml"),
            format!("model_catalog_json = {pointer}\nmodel = \"kaya/deepseek\"\n"),
        )
        .unwrap();
        let extras = |slugs: &[&str]| slugs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(codex_catalog_covers_with(
            home.path(),
            "kaya/deepseek",
            &extras(&["kaya/glm-4-6"]),
            &|| true
        ));
        assert!(
            !codex_catalog_covers_with(
                home.path(),
                "kaya/deepseek",
                &extras(&["kaya/glm-4-6", "kaya/kimi-for-coding"]),
                &|| true
            ),
            "缺一个 extra slug 必须判 drift"
        );
        // extra 为空时与旧语义一致(只看目标 model)
        assert!(codex_catalog_covers_with(
            home.path(),
            "kaya/deepseek",
            &[],
            &|| true
        ));
    }

    #[test]
    fn codex_managed_catalog_rejects_removed_rows_and_restores_user_catalog() {
        let home = tempfile::tempdir().unwrap();
        let kaya_root = home.path().join(".kaya");
        let codex_home = home.path().join(".codex");
        seed_codex_base_config(&codex_home);
        let base_path = codex_home.join("config.toml");
        let custom = codex_home.join("my-catalog.json");
        let custom_rows = r#"{"models":[{"slug":"gpt-5"},{"slug":"another-user-model"}]}"#;
        std::fs::write(&custom, custom_rows).unwrap();
        let mut original = read_codex_base(&codex_home);
        original.insert(
            "model_catalog_json".into(),
            custom.display().to_string().into(),
        );
        std::fs::write(&base_path, toml::to_string(&original).unwrap()).unwrap();
        kaya_core::agents::config_snapshot::capture_if_needed(
            &kaya_root,
            "codex-base",
            &base_path,
            false,
        )
        .unwrap();

        let generated = codex_home.join(CODEX_CATALOG_FILE);
        let profile = config_path_for("codex", &codex_home).unwrap();
        let pointer = toml::Value::String(generated.display().to_string());
        std::fs::write(&profile, format!("model_catalog_json = {pointer}\n")).unwrap();
        let mut apply = args("http://127.0.0.1:4567", "kayagw_codex_test", "kaya/bound");
        apply.codex_base_takeover = true;
        apply.catalog_models = vec![
            codex_row("kaya/bound", "Bound", None, 0),
            codex_row("kaya/second", "Second", None, 1),
            codex_row("kaya/third", "Third", None, 1),
        ];
        let write_generated = |rows: &[crate::agent_model_sync::CatalogProjectionRow]| {
            let catalog =
                build_codex_model_catalog(&catalog_fixture(), "kaya/bound", rows).unwrap();
            std::fs::write(&generated, catalog.to_string()).unwrap();
        };
        write_generated(&apply.catalog_models);
        codex_apply_with(&codex_home, &apply, None).unwrap();
        assert_eq!(
            read_codex_base(&codex_home)["model"].as_str(),
            Some("kaya/bound")
        );
        std::fs::write(&profile, format!("model_catalog_json = {pointer}\n")).unwrap();

        let covers = |slugs: &[&str]| {
            let slugs = slugs
                .iter()
                .map(|slug| slug.to_string())
                .collect::<Vec<_>>();
            codex_catalog_covers_with(&codex_home, "kaya/bound", &slugs, &|| true)
        };
        assert!(covers(&["kaya/bound", "kaya/second", "kaya/third"]));
        assert!(
            !covers(&["kaya/bound", "kaya/second"]),
            "停用第三项后应刷新"
        );
        write_generated(&apply.catalog_models[..2]);
        assert!(covers(&["kaya/bound", "kaya/second"]));
        assert!(!covers(&["kaya/bound"]), "仅绑定模型模式应删除其余项");
        write_generated(&apply.catalog_models[..1]);
        assert!(covers(&["kaya/bound"]));

        let mut warnings = Vec::new();
        assert!(codex_restore_base_if_needed(
            &kaya_root,
            &codex_home,
            &mut warnings
        ));
        assert_eq!(read_codex_base(&codex_home), original);
        assert_eq!(std::fs::read_to_string(&custom).unwrap(), custom_rows);

        // 用户目录允许保留自己加入的模型。
        let custom_pointer = toml::Value::String(custom.display().to_string());
        std::fs::write(profile, format!("model_catalog_json = {custom_pointer}\n")).unwrap();
        assert!(codex_catalog_covers_with(
            &codex_home,
            "gpt-5",
            &["gpt-5".into()],
            &|| true,
        ));
    }

    /// 真机 live 测试开关(2026-09-09):置 `KAYA_LIVE_AGENT_TESTS=1` 才执行
    /// 依赖本机真实 agent CLI 的断言。未置时相关测试确定性地跳过,行为不再
    /// 随「机器上装没装 codex」漂移(此前 CI 恒走跳过分支、开发机真跑
    /// `codex debug models`,同一代码两条执行路径)。
    fn live_agent_tests_enabled() -> bool {
        std::env::var_os("KAYA_LIVE_AGENT_TESTS").is_some()
    }

    #[test]
    fn codex_apply_syncs_catalog_when_codex_binary_available() {
        if !live_agent_tests_enabled() {
            eprintln!("跳过:置 KAYA_LIVE_AGENT_TESTS=1 后本真机断言才执行");
            return;
        }
        // apply 永远成功;detect 得到 codex 时,profile 里的 catalog 键必须
        // 指向真实生成、首条目为目标模型的文件;detect 不到则不得出现悬空
        // 的 catalog 指针。
        let home = tempfile::tempdir().unwrap();
        let mut a = args("https://api.deepseek.com", "sk-1", "deepseek-v4-flash");
        a.catalog_models = vec![codex_row("deepseek-v4-flash", "deepseek-v4-flash", None, 0)];
        apply_config("codex", home.path(), &a).unwrap();
        let profile = read_codex_profile(home.path());
        match profile.get("model_catalog_json").and_then(|v| v.as_str()) {
            Some(p) => {
                let catalog: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
                assert_eq!(
                    catalog["models"][0]["slug"].as_str(),
                    Some("deepseek-v4-flash")
                );
                assert!(
                    catalog["models"][0]["base_instructions"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty()),
                    "生成条目必须携带 base_instructions"
                );
            }
            None => assert!(
                !home.path().join(CODEX_CATALOG_FILE).exists(),
                "无 catalog 指针时不应残留生成文件"
            ),
        }
        // catalog 指针只进 profile,顶层 config.toml 一律不写
        let config_path = home.path().join("config.toml");
        if config_path.exists() {
            let config: toml::Table =
                toml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
            assert!(config.get("model_catalog_json").is_none());
        }
    }

    // —— 2026-09-10:模型库 → agent 配置投影(显式清 key / un-apply / 明文 key 读取)——

    #[test]
    fn clear_api_key_removes_existing_key_for_all_agents() {
        // 库条目被清掉 key 后同步传 clear_api_key=true:配置里的明文 key 必须
        // 消失。四个 agent 的 provider 块/表都是整体重建的,旧语义(把旧 key
        // 搬回来)在这里必须失效。
        let home = tempfile::tempdir().unwrap();

        apply_config(
            "claude-code",
            home.path(),
            &args("https://a/v1", "sk-1", "m1"),
        )
        .unwrap();
        assert_eq!(
            current_api_key("claude-code", home.path()).as_deref(),
            Some("sk-1")
        );
        let cc_path = config_path_for("claude-code", home.path()).unwrap();
        // n4:用户自己另设的 `ANTHROPIC_API_KEY`(不是 kaya 的托管字段)。
        // 清 key 只摘 AUTH_TOKEN,绝不能连带删掉它 —— 认它做「kaya 的 key」
        // 会在面板判 drift 后把一把 kaya 从未写过的用户密钥删掉。
        let mut v = read_json_at(&cc_path);
        v["env"]["ANTHROPIC_API_KEY"] = serde_json::json!("user-own");
        std::fs::write(&cc_path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        apply_config(
            "claude-code",
            home.path(),
            &clear_args("https://a/v1", "m1"),
        )
        .unwrap();
        let cc = read_json_at(&cc_path);
        assert!(cc["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
        assert_eq!(
            cc["env"]["ANTHROPIC_API_KEY"], "user-own",
            "用户自己的 API_KEY 不属于 kaya 托管范围,清 key 不许动它"
        );
        // 新口径:has_api_key / current_api_key 都只看托管字段,于是
        // 「只剩用户的 API_KEY」读成「未配置密钥」(与前端 drift 的 key
        // 维度、`entry_key_present` 同口径)。
        assert!(!get_status("claude-code", home.path()).unwrap().has_api_key);
        assert!(current_api_key("claude-code", home.path()).is_none());

        apply_config(
            "kimi-code",
            home.path(),
            &args("https://b/v1", "sk-2", "m2"),
        )
        .unwrap();
        apply_config("kimi-code", home.path(), &clear_args("https://b/v1", "m2")).unwrap();
        let kimi = read_toml_at(&config_path_for("kimi-code", home.path()).unwrap());
        assert!(
            kimi["providers"]["kaya-switch"].get("api_key").is_none(),
            "重建的 kaya-switch 块不得把旧 api_key 搬回来"
        );
        assert_eq!(
            kimi["providers"]["kaya-switch"]["base_url"].as_str(),
            Some("https://b/v1")
        );
        assert!(!get_status("kimi-code", home.path()).unwrap().has_api_key);
        assert!(current_api_key("kimi-code", home.path()).is_none());

        apply_config("opencode", home.path(), &args("https://c/v1", "sk-3", "m3")).unwrap();
        apply_config("opencode", home.path(), &clear_args("https://c/v1", "m3")).unwrap();
        let oc = read_json_at(&config_path_for("opencode", home.path()).unwrap());
        assert!(oc["provider"]["kaya"]["options"].get("apiKey").is_none());
        assert_eq!(oc["provider"]["kaya"]["options"]["baseURL"], "https://c/v1");
        assert!(!get_status("opencode", home.path()).unwrap().has_api_key);
        assert!(current_api_key("opencode", home.path()).is_none());

        apply_config("codex", home.path(), &args("https://d/v1", "sk-4", "m4")).unwrap();
        apply_config("codex", home.path(), &clear_args("https://d/v1", "m4")).unwrap();
        let profile = read_codex_profile(home.path());
        let block = &profile["model_providers"]["kaya"];
        assert!(
            block.get(CODEX_BEARER_FIELD).is_none(),
            "重建的 kaya 块不得把旧 bearer 搬回来"
        );
        assert!(block.get("env_key").is_none());
        assert_eq!(block["base_url"].as_str(), Some("https://d/v1"));
        assert!(!get_status("codex", home.path()).unwrap().has_api_key);
        assert!(current_api_key("codex", home.path()).is_none());
    }

    /// 夹具:可指定「受管键面可恢复」前提的 apply 参数(2026-10-20 最终评审
    /// 缺口 4)—— 4 处直调 apply 的夹具原本硬编码放行,导致「不可恢复 ⇒
    /// 保留 + 留痕」这条契约**零覆盖**;这里让夹具可覆盖,降级路径可测。
    fn args_with_gate(
        base: &str,
        key: &str,
        model: &str,
        restorable: bool,
    ) -> ModelConfigApplyArgs {
        let mut a = args(base, key, model);
        a.managed_keys_restorable = restorable;
        a
    }

    /// 2026-10-20(最终评审缺口 4):**降级契约**的 apply 层回归 ——
    /// 受管键面不可恢复时:
    /// ① 用户的值**保留**(不得被覆写 / 不得被删);
    /// ② 留痕 `takeover_not_restorable:<agent>`(用户看得见「没接管」);
    /// ③ kaya 自有命名空间照写(kimi/opencode 的 models 仍可用)。
    #[test]
    fn degraded_takeover_keeps_user_values_and_leaves_trace() {
        // ── claude:整张 form 是受管键 → 降级时**本轮不写配置**。
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://u.example/v1",
                    "ANTHROPIC_MODEL": "u-model",
                    "ANTHROPIC_API_KEY": "user-own",
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let warnings = apply_config(
            "claude-code",
            home.path(),
            &args_with_gate("https://relay.example/v1", "sk-1", "m1", false),
        )
        .unwrap();
        let v = read_json_at(&path);
        assert_eq!(
            v["env"]["ANTHROPIC_BASE_URL"], "https://u.example/v1",
            "降级时不得覆写用户的端点: {v}"
        );
        assert_eq!(
            v["env"]["ANTHROPIC_MODEL"], "u-model",
            "降级时不得覆写用户的模型: {v}"
        );
        assert_eq!(
            v["env"]["ANTHROPIC_API_KEY"], "user-own",
            "降级时不得删用户的 key: {v}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w == "takeover_not_restorable:claude-code"),
            "降级必须留痕: {warnings:?}"
        );

        // ── kimi:default_model 是受管键 → 降级时保留用户的指针;
        //    外来条目**不删**(删除面另有快照闸);kaya 命名空间照写。
        let home2 = tempfile::tempdir().unwrap();
        let kpath = config_path_for("kimi-code", home2.path()).unwrap();
        std::fs::create_dir_all(kpath.parent().unwrap()).unwrap();
        std::fs::write(
            &kpath,
            "default_model = \"my-own-model\"\n\n[providers.user]\ntype = \"openai\"\nbase_url = \"https://u.example/v1\"\n",
        )
        .unwrap();
        let mut k = args_with_gate("https://relay.example/v1", "sk-1", "m1", false);
        k.replace_models = true;
        k.takeover_entries = Some(TakeoverEntries {
            providers: vec!["user".into()],
            models: vec![],
        });
        let warnings = apply_config("kimi-code", home2.path(), &k).unwrap();
        let table = read_toml_at(&kpath);
        assert_eq!(
            table["default_model"].as_str(),
            Some("my-own-model"),
            "降级时不得覆写用户的 default_model: {table:?}"
        );
        assert!(
            table["providers"].get("user").is_some(),
            "降级时不得删外来条目: {table:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w == "takeover_not_restorable:kimi-code"),
            "降级必须留痕: {warnings:?}"
        );

        // ── opencode:顶层 model 是受管键 → 降级时保留用户的指针。
        let home3 = tempfile::tempdir().unwrap();
        let opath = config_path_for("opencode", home3.path()).unwrap();
        std::fs::create_dir_all(opath.parent().unwrap()).unwrap();
        std::fs::write(
            &opath,
            serde_json::to_string_pretty(&serde_json::json!({"model": "user-own-model"})).unwrap(),
        )
        .unwrap();
        let warnings = apply_config(
            "opencode",
            home3.path(),
            &args_with_gate("https://relay.example/v1", "sk-1", "m1", false),
        )
        .unwrap();
        let v = read_json_at(&opath);
        assert_eq!(
            v["model"], "user-own-model",
            "降级时不得覆写用户的顶层 model: {v}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w == "takeover_not_restorable:opencode"),
            "降级必须留痕: {warnings:?}"
        );
    }

    /// 2026-10-20(最终评审 Important-1 + Minor-1):删用户自有
    /// `ANTHROPIC_API_KEY` 的闸是**值级**的 —— 只有当接管快照里**存着将被
    /// 删掉的盘上那个值**时才允许删:
    /// - 快照存着同一个值 → 删了能写回 → 删(旧行为);
    /// - 快照**没有**该键(占位快照 / v1 无 keys)→ 删了恢复不了 → 保留 +
    ///   留痕;
    /// - 快照存着**别的**值(拍摄后用户自己换了 key,`Reused` 分支)→ 删的是
    ///   新值、快照里只有旧值 → 保留 + 留痕;
    /// - 盘上根本没这个键 → 无需删,**也不报「保留了」**(Minor-1 噪音)。
    #[test]
    fn claude_user_api_key_deletion_requires_snapshot_holding_that_value() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let write_user_key = |value: &str| {
            std::fs::write(
                &path,
                serde_json::to_string_pretty(&serde_json::json!({
                    "env": {"ANTHROPIC_API_KEY": value, "ANTHROPIC_BASE_URL": "https://u/v1"}
                }))
                .unwrap(),
            )
            .unwrap();
        };
        write_user_key("user-own");

        // ① 快照里没有该键 → 保留 + 留痕。
        let mut no_snapshot = args("https://relay.example/v1", "sk-1", "m1");
        no_snapshot.claude_api_key_snapshot = None;
        let warnings = apply_config("claude-code", home.path(), &no_snapshot).unwrap();
        let v = read_json_at(&path);
        assert_eq!(
            v["env"]["ANTHROPIC_API_KEY"], "user-own",
            "快照里没有该键 → 不得删(删了恢复不了)"
        );
        assert_eq!(v["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-1");
        assert!(
            warnings
                .iter()
                .any(|w| w == "claude_user_api_key_kept:claude-code"),
            "必须留痕:保留的冲突字段要能被用户看到,warnings={warnings:?}"
        );

        // ② 快照里存着**别的**值(拍摄后用户换了 key)→ 保留 + 留痕。
        let mut stale_snapshot = args("https://relay.example/v1", "sk-2", "m1");
        stale_snapshot.claude_api_key_snapshot = Some("old-value".into());
        let warnings = apply_config("claude-code", home.path(), &stale_snapshot).unwrap();
        let v = read_json_at(&path);
        assert_eq!(
            v["env"]["ANTHROPIC_API_KEY"], "user-own",
            "快照里是别的值 → 不得删(删的是新值,快照里只有旧值)"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w == "claude_user_api_key_kept:claude-code"),
            "必须留痕,warnings={warnings:?}"
        );

        // ③ 快照里存着同一个值 → 删了能写回 → 删(旧行为)。
        let mut with_snapshot = args("https://relay.example/v1", "sk-3", "m1");
        with_snapshot.claude_api_key_snapshot = Some("user-own".into());
        let warnings = apply_config("claude-code", home.path(), &with_snapshot).unwrap();
        let v = read_json_at(&path);
        assert!(v["env"].get("ANTHROPIC_API_KEY").is_none());
        assert!(
            !warnings
                .iter()
                .any(|w| w == "claude_user_api_key_kept:claude-code"),
            "快照存着同一个值时不该有保留留痕,warnings={warnings:?}"
        );

        // ④ 盘上没这个键 → 无需删,且**不报「保留了」**(Minor-1 噪音)。
        let mut v = read_json_at(&path);
        v["env"]
            .as_object_mut()
            .unwrap()
            .remove("ANTHROPIC_API_KEY");
        std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        let mut no_key = args("https://relay.example/v1", "sk-4", "m1");
        no_key.claude_api_key_snapshot = None;
        let warnings = apply_config("claude-code", home.path(), &no_key).unwrap();
        let v = read_json_at(&path);
        assert!(v["env"].get("ANTHROPIC_API_KEY").is_none());
        assert!(
            !warnings
                .iter()
                .any(|w| w == "claude_user_api_key_kept:claude-code"),
            "盘上没有这个键就不该报「保留了」,warnings={warnings:?}"
        );
    }

    #[test]
    fn clear_api_key_flag_is_ignored_when_key_present() {
        // api_key 非空 → clear_api_key 被忽略(照常写入新 key);
        // 空 key + clear_api_key=false → 旧语义(保留现有 key);
        // 空白 key 按新语义一律视为「空」。
        let home = tempfile::tempdir().unwrap();
        apply_config(
            "claude-code",
            home.path(),
            &args("https://a/v1", "sk-old", "m1"),
        )
        .unwrap();

        let mut with_key = args("https://a/v1", "sk-new", "m1");
        with_key.clear_api_key = true;
        apply_config("claude-code", home.path(), &with_key).unwrap();
        assert_eq!(
            current_api_key("claude-code", home.path()).as_deref(),
            Some("sk-new")
        );

        apply_config("claude-code", home.path(), &args("https://a/v1", "", "m1")).unwrap();
        assert_eq!(
            current_api_key("claude-code", home.path()).as_deref(),
            Some("sk-new"),
            "空 key + clear_api_key=false 仍保留现有 key"
        );

        apply_config(
            "claude-code",
            home.path(),
            &args("https://a/v1", "   ", "m1"),
        )
        .unwrap();
        assert_eq!(
            current_api_key("claude-code", home.path()).as_deref(),
            Some("sk-new"),
            "空白 key 与空串同义:不写入也不清掉"
        );
    }

    #[test]
    fn apply_args_and_status_wire_shape_carries_the_new_fields() {
        // 旧形态(无 clear_api_key 键 —— 命令还在时前端 / 手工 apply 发出的就是
        // 这个形状)必须解析成 false = 「空 key 保留现有 key」的旧语义;
        // 显式 true 才清 key。
        let legacy: ModelConfigApplyArgs =
            serde_json::from_str(r#"{"base_url":"https://a/v1","api_key":"sk-1","model":"m1"}"#)
                .unwrap();
        assert!(!legacy.clear_api_key);
        let explicit: ModelConfigApplyArgs = serde_json::from_str(
            r#"{"base_url":"https://a/v1","api_key":"","model":"m1","clear_api_key":true}"#,
        )
        .unwrap();
        assert!(explicit.clear_api_key);
        // 2026-09-10 agent 配置归属收敛:entry_id 字段已从 apply 契约里删除
        // (它只能经 `agents_model_bind` 写)。**如实说明**:本 struct 已不跨 IPC
        // 边界(命令 `agents_model_config_apply` 已删除,只剩 Rust 内部
        // `sync_agent` 构造它),所以下面这段带 `entry_id` 的 payload **没有
        // 可达来源** —— 早先这里的理由「否则一次灰度回滚会让手工 apply 报错」
        // 随命令删除而不成立。保留断言只是为了把「serde 忽略未知字段」这一
        // 行为钉住:哪天给 struct 加上 `deny_unknown_fields`,wire 兼容性会
        // 无声变化(2026-09-10 终审 A-5)。
        let with_legacy_entry_id: ModelConfigApplyArgs = serde_json::from_str(
            r#"{"base_url":"https://a/v1","api_key":"k","model":"m1","entry_id":"m_ab12cd34"}"#,
        )
        .unwrap();
        assert_eq!(with_legacy_entry_id.model, "m1");

        // 核心 get_status 一律不填 entry_id / entry_key_present(绑定由命令层补),
        // wire 上是 snake_case 的 null —— 前端按 `status.entry_id` 读。
        let wire = serde_json::to_value(unsupported()).unwrap();
        assert!(wire.get("entry_id").is_some_and(|v| v.is_null()));
        assert!(wire.get("entry_key_present").is_some_and(|v| v.is_null()));
        assert!(wire.get("config_path").is_some_and(|v| v.is_null()));
    }

    #[test]
    fn claude_unapply_strips_managed_env_and_picker_row_only() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"permissions":{"allow":["Bash(ls*)"]},"env":{"FOO":"bar"},"modelPicker":{"replaceBuiltInOptions":true,"options":[{"model":"my-own","label":"mine"}]}}"#,
        )
        .unwrap();
        apply_config(
            "claude-code",
            home.path(),
            &args("https://relay.example/v1", "sk-1", "deepseek-v4-flash"),
        )
        .unwrap();
        let root = home.path().join(".kaya");
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, true)
            .unwrap();
        kaya_core::agents::config_snapshot::record_applied_values(
            &root,
            "claude-code",
            [(
                "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS".to_string(),
                DEFAULT_CONTEXT_WINDOW_TOKENS.to_string(),
            )]
            .into_iter()
            .collect(),
        )
        .unwrap();
        // apply 会移除「与 AUTH_TOKEN 冲突」的旧 ANTHROPIC_API_KEY(写入点
        // 行为),用户随后自己加回来 —— un-apply 必须把它当用户的东西留下。
        let mut v = read_json_at(&path);
        v["env"]["ANTHROPIC_API_KEY"] = serde_json::json!("user-own");
        std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap()).unwrap();

        assert!(unapply_config("claude-code", home.path()).unwrap());

        let v = read_json_at(&path);
        for key in CLAUDE_MANAGED_ENV_KEYS {
            assert!(v["env"].get(key).is_none(), "kaya 写入的 {key} 必须被摘掉");
        }
        assert_eq!(v["env"]["ANTHROPIC_API_KEY"], "user-own");
        assert_eq!(v["env"]["FOO"], "bar");
        assert_eq!(v["permissions"]["allow"][0], "Bash(ls*)");
        let rows: Vec<&str> = v["modelPicker"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["model"].as_str())
            .collect();
        assert_eq!(rows, vec!["my-own"], "kaya 行摘掉,用户手写行保留");
        // spec §3.1:replaceBuiltInOptions 是 kaya 托管键,un-apply 摘除;
        // 用户接管前的原值由 Phase A 快照恢复写回(不在本层,round-trip
        // 见 agent_model_sync 快照测试)。
        assert!(
            v["modelPicker"].get("replaceBuiltInOptions").is_none(),
            "kaya 托管的 replaceBuiltInOptions 必须摘除"
        );
        let s = get_status("claude-code", home.path()).unwrap();
        assert!(
            s.base_url.is_none() && s.model.is_none(),
            "托管键摘掉后状态回空"
        );
        // n4 口径:has_api_key 看的是「kaya 托管的凭据字段在不在」,不是
        // 「文件里有没有任何 key」—— 用户自己的 API_KEY 留下了,托管字段
        // AUTH_TOKEN 被摘掉了 → false。否则面板会造出假 drift 并诱使 clear
        // 分支去删这把用户密钥。
        assert!(!s.has_api_key);
        assert!(current_api_key("claude-code", home.path()).is_none());
    }

    #[test]
    fn claude_unapply_collapses_now_empty_levels() {
        // apply 只写了托管键时,un-apply 后 env / modelPicker 都是空壳,
        // 一并收掉(不留 `"env": {}` 这类噪音)。
        let home = tempfile::tempdir().unwrap();
        apply_config(
            "claude-code",
            home.path(),
            &args("https://a/v1", "sk-1", "m1"),
        )
        .unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        let root = home.path().join(".kaya");
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, true)
            .unwrap();
        kaya_core::agents::config_snapshot::record_applied_values(
            &root,
            "claude-code",
            [(
                "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS".to_string(),
                DEFAULT_CONTEXT_WINDOW_TOKENS.to_string(),
            )]
            .into_iter()
            .collect(),
        )
        .unwrap();
        assert!(unapply_config("claude-code", home.path()).unwrap());
        let v = read_json_at(&path);
        assert!(v.get("env").is_none(), "只剩托管键的 env 收掉");
        assert!(
            v.get("modelPicker").is_none(),
            "只剩 kaya 行的 modelPicker 收掉"
        );
    }

    #[test]
    fn claude_unapply_context_window_requires_ownership_evidence() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".kaya");
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_AUTH_TOKEN": "kayagw_claude-code_x",
                    "CLAUDE_CODE_MAX_CONTEXT_TOKENS": "262144"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        assert!(unapply_config("claude-code", home.path()).unwrap());
        let v = read_json_at(&path);
        assert_eq!(v["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "262144");
        assert!(v["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());

        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, false)
            .unwrap();
        kaya_core::agents::config_snapshot::record_applied_values(
            &root,
            "claude-code",
            [(
                "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS".to_string(),
                "262144".to_string(),
            )]
            .into_iter()
            .collect(),
        )
        .unwrap();
        assert!(unapply_config("claude-code", home.path()).unwrap());
        assert!(read_json_at(&path)["env"]
            .get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
            .is_none());
    }

    #[test]
    fn claude_unapply_preserves_unproven_default_context_with_valid_snapshot() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".kaya");
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {"ANTHROPIC_AUTH_TOKEN": "kayagw_claude-code_x"}
            }))
            .unwrap(),
        )
        .unwrap();
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, false)
            .unwrap();
        let mut config = read_json_at(&path);
        config["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"] =
            DEFAULT_CONTEXT_WINDOW_TOKENS.to_string().into();
        std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
        let snapshot =
            kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
        assert_eq!(
            snapshot.keys.get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
            Some(&None),
            "夹具必须是旧版接管前不存在、且无 last_applied 证据的形态"
        );

        assert!(
            !claude_context_window_is_kaya_owned(
                home.path(),
                &DEFAULT_CONTEXT_WINDOW_TOKENS.to_string()
            ),
            "有效快照无法区分旧版默认值与用户改回默认值，必须 fail-closed"
        );
        let (changed, _) =
            crate::agent_model_sync::unapply_agent("claude-code", home.path()).unwrap();
        assert!(changed);
        assert_eq!(
            read_json_at(&path)["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"],
            DEFAULT_CONTEXT_WINDOW_TOKENS.to_string(),
            "无所有权证据的默认上下文在 unapply + restore 后必须保留"
        );
    }

    /// 2026-10-24 review 阻塞修复:思考能力 / effort 四键的 Revoke 删除
    /// 必须逐键核对所有权证据 —— 旧快照(没有这些键的 `keys` 记录)恢复
    /// 不回来的值一律保留;只有「上一轮真实 apply + 读回通过」记下的
    /// `last_applied_values` 才允许摘。
    #[test]
    fn claude_unapply_keeps_thinking_keys_without_ownership_evidence() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".kaya");
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_AUTH_TOKEN": "kayagw_claude-code_x",
                    "CLAUDE_CODE_EFFORT_LEVEL": "medium",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES": "user-opus"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        // 模拟功能上线前的旧 v2 快照:capture 后摘掉思考键与证据
        // (旧版 `managed_key_paths` 没有它们)。
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, false)
            .unwrap();
        strip_thinking_snapshot_evidence(&root);

        assert!(unapply_config("claude-code", home.path()).unwrap());
        let v = read_json_at(&path);
        assert_eq!(
            v["env"]["CLAUDE_CODE_EFFORT_LEVEL"], "medium",
            "无法证明是 kaya 写的档位必须保留"
        );
        assert_eq!(
            v["env"]["ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES"], "user-opus",
            "无法证明是 kaya 写的能力声明必须保留"
        );
        assert!(
            v["env"].get("ANTHROPIC_AUTH_TOKEN").is_none(),
            "其余托管键照旧摘除"
        );

        // 补上「真实 apply + 读回通过」的 ownership 证据 → 同一份值可摘。
        kaya_core::agents::config_snapshot::record_applied_values(
            &root,
            "claude-code",
            [
                ("env.CLAUDE_CODE_EFFORT_LEVEL", "medium"),
                (
                    "env.ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
                    "user-opus",
                ),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        )
        .unwrap();
        assert!(unapply_config("claude-code", home.path()).unwrap());
        let v = read_json_at(&path);
        assert!(v["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
        assert!(v["env"]
            .get("ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES")
            .is_none());

        // ③ 完全没有快照 → 无证据 ⇒ 保留,且不算改动。
        kaya_core::agents::config_snapshot::delete_snapshot(&root, "claude-code");
        let mut v = read_json_at(&path);
        v["env"]["CLAUDE_CODE_EFFORT_LEVEL"] = serde_json::json!("medium");
        std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        assert!(
            !unapply_config("claude-code", home.path()).unwrap(),
            "无快照时没有可撤的东西"
        );
        assert_eq!(
            read_json_at(&path)["env"]["CLAUDE_CODE_EFFORT_LEVEL"],
            "medium"
        );

        // ④ 快照 `keys` 记着**同一个值** → 可删(restore 会写回同一个值,
        // 零损失;真拍快照就是这条路径)。
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, false)
            .unwrap();
        assert!(unapply_config("claude-code", home.path()).unwrap());
        assert!(read_json_at(&path)["env"]
            .get("CLAUDE_CODE_EFFORT_LEVEL")
            .is_none());
    }

    /// spec §4.4:claude-code 在 /model picker 按 Enter 会把 `kaya/...`
    /// 别名写进 settings 顶层 `model`;Revoke 摘掉 env.ANTHROPIC_MODEL 后,
    /// 死别名会让 claude 去打已关停的网关(残留也会让撤除干净度读回校验
    /// `kaya_marks_cleared` 恒 false,每轮 sync 冒 verify_failed warn)。
    /// un-apply 必须摘掉它;用户自选的顶层 model 原样保留。
    #[test]
    fn claude_unapply_removes_dead_kaya_model_alias() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        // 形态 A:kaya 托管痕迹 + picker Enter 写入的顶层死别名。
        std::fs::write(
            &path,
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"kayagw_claude-code_x","ANTHROPIC_MODEL":"kaya/m_0000d001"},"modelPicker":{"replaceBuiltInOptions":true,"options":[{"model":"kaya/m_0000d001","description":"Custom model · configured by kaya"}]},"model":"kaya/m_0000d001","permissions":{"allow":["Bash(ls*)"]}}"#,
        )
        .unwrap();
        assert!(unapply_config("claude-code", home.path()).unwrap());
        let v = read_json_at(&path);
        assert!(v.get("model").is_none(), "顶层 kaya/ 死别名必须摘除");
        assert_eq!(v["permissions"]["allow"][0], "Bash(ls*)");
        assert!(kaya_marks_cleared("claude-code", home.path()));

        // 形态 B:顶层 model 是用户自选值 → 保留,且不构成改动。
        std::fs::write(
            &path,
            r#"{"model":"claude-opus-4-1","permissions":{"allow":["Bash(ls*)"]}}"#,
        )
        .unwrap();
        assert!(!unapply_config("claude-code", home.path()).unwrap());
        let v = read_json_at(&path);
        assert_eq!(v["model"], "claude-opus-4-1");

        // 形态 C:盘上只剩历史遗留的死别名(旧版 un-apply 没清过)——
        // 仅此一项也算改动,必须写盘摘掉。
        std::fs::write(
            &path,
            r#"{"model":"kaya/m_0000d001","permissions":{"allow":["Bash(ls*)"]}}"#,
        )
        .unwrap();
        assert!(unapply_config("claude-code", home.path()).unwrap());
        let v = read_json_at(&path);
        assert!(v.get("model").is_none(), "孤立残留的死别名同样摘除");
        assert_eq!(v["permissions"]["allow"][0], "Bash(ls*)");
    }

    #[test]
    fn kimi_unapply_strips_managed_entries_only() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("kimi-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"
default_model = "kimi-code/k3"

[providers."managed:kimi-code"]
type = "kimi"
base_url = "https://api.kimi.com/coding/v1"
api_key = "user-own"

[models."kimi-code/k3"]
provider = "managed:kimi-code"
model = "k3"
max_context_size = 1048576
"#,
        )
        .unwrap();
        apply_config(
            "kimi-code",
            home.path(),
            &args("https://api.deepseek.com/v1", "sk-2", "deepseek-chat"),
        )
        .unwrap();

        assert!(unapply_config("kimi-code", home.path()).unwrap());

        let table = read_toml_at(&path);
        assert!(table
            .get("providers")
            .and_then(|p| p.get("kaya-switch"))
            .is_none());
        assert!(table
            .get("models")
            .and_then(|m| m.get("kaya-switch/main"))
            .is_none());
        assert!(
            table.get("default_model").is_none(),
            "default_model 等于 kaya 别名时删除"
        );
        assert_eq!(
            table["providers"]["managed:kimi-code"]["api_key"].as_str(),
            Some("user-own")
        );
        assert_eq!(
            table["models"]["kimi-code/k3"]["model"].as_str(),
            Some("k3")
        );
        let s = get_status("kimi-code", home.path()).unwrap();
        assert!(s.base_url.is_none() && s.model.is_none() && !s.has_api_key);
    }

    #[test]
    fn kimi_unapply_keeps_default_model_pointing_elsewhere() {
        // default_model 不指向 kaya 别名(用户 apply 之后自己改过)时保留;
        // 空的 providers / models 表收掉,用户的 provider / model 留下。
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("kimi-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"
default_model = "kimi-code/k3"

[providers."kaya-switch"]
type = "openai"
base_url = "https://old.example/v1"
api_key = "sk-old"

[models."kimi-code/k3"]
provider = "managed:kimi-code"
model = "k3"
"#,
        )
        .unwrap();

        assert!(unapply_config("kimi-code", home.path()).unwrap());

        let table = read_toml_at(&path);
        assert_eq!(
            table.get("default_model").and_then(|v| v.as_str()),
            Some("kimi-code/k3"),
            "default_model 不等于 kaya 别名时必须保留"
        );
        assert!(
            table.get("providers").is_none(),
            "只剩 kaya 的 providers 表收掉"
        );
        assert_eq!(
            table["models"]["kimi-code/k3"]["provider"].as_str(),
            Some("managed:kimi-code")
        );
    }

    // —— 2026-10-19 全量目录 Task 11:kimi 全量目录 + 删除式接管 + 合并恢复 ——

    fn count_occurrences(text: &str, needle: &str) -> usize {
        text.matches(needle).count()
    }

    /// 网关形态 kimi args fixture:loopback 端点 + 占位 token + 全量投影
    /// (`catalog` = (alias, display) 对,首行 = 绑定模型)。
    fn kimi_args(catalog: Vec<(&str, &str)>) -> ModelConfigApplyArgs {
        let default_alias = catalog
            .first()
            .map(|(a, _)| a.to_string())
            .unwrap_or_default();
        ModelConfigApplyArgs {
            base_url: "http://127.0.0.1:4567".into(),
            api_key: "kayagw_kimi-code_test".into(),
            model: default_alias.clone(),
            clear_api_key: false,
            catalog_models: catalog
                .iter()
                .map(|(alias, display)| catalog_row(alias, display, None))
                .collect(),
            default_alias,
            claude_api_key_snapshot: None,

            managed_keys_restorable: true,
            replace_models: true,
            takeover_entries: None,
            model_display: None,
            enabled_providers_supported: false,
            codex_base_takeover: false,
        }
    }

    #[test]
    fn kimi_apply_writes_every_candidate_model() {
        let home = tempfile::tempdir().unwrap();
        let args = kimi_args(vec![("b1", "Bound (b1)"), ("o1", "Other (o1)")]);
        apply_config("kimi-code", home.path(), &args).unwrap();
        let text =
            std::fs::read_to_string(config_path_for("kimi-code", home.path()).unwrap()).unwrap();
        assert!(text.contains("kaya-switch/b1"), "绑定模型条目: {text}");
        assert!(text.contains("kaya-switch/o1"), "候选模型条目: {text}");
        assert_eq!(
            count_occurrences(&text, "provider = \"kaya-switch\""),
            2,
            "每个候选一条 model 条目: {text}"
        );
        assert!(
            text.contains("default_model = \"kaya-switch/b1\""),
            "default_model 指向绑定模型: {text}"
        );
        assert!(
            text.contains("model = \"b1\"") && text.contains("model = \"o1\""),
            "wire model = 行别名: {text}"
        );
        assert!(
            text.contains("base_url = \"http://127.0.0.1:4567\"")
                && text.contains("kayagw_kimi-code_test"),
            "真实端点/key 永不落配置,只写 loopback + 占位 token: {text}"
        );
    }

    /// 2026-10-21(上下文窗口修复):投影行带 `context_window` 时,
    /// `kimi_apply` 必须把它写进 `max_context_size` —— kimi-code 官方
    /// 状态栏的 `context: N% (used/total)` 分母取这个值(此前恒 256K,
    /// 1M 模型也显示 256K)。缺省(None)仍旧回退 KIMI_DEFAULT_CONTEXT。
    #[test]
    fn kimi_apply_writes_projection_context_window() {
        let home = tempfile::tempdir().unwrap();
        let mut args = kimi_args(vec![("b1", "Bound (b1)"), ("o1", "Other (o1)")]);
        args.catalog_models = vec![
            catalog_row("b1", "Bound (b1)", Some(1_048_576)),
            catalog_row("o1", "Other (o1)", Some(32_768)),
        ];
        apply_config("kimi-code", home.path(), &args).unwrap();
        let text =
            std::fs::read_to_string(config_path_for("kimi-code", home.path()).unwrap()).unwrap();
        assert!(
            text.contains("max_context_size = 1048576"),
            "1M 模型的 max_context_size 必须写投影值: {text}"
        );
        assert!(
            text.contains("max_context_size = 32768"),
            "32K 模型的 max_context_size 必须写投影值: {text}"
        );
        assert!(
            !text.contains(&format!("max_context_size = {KIMI_DEFAULT_CONTEXT}")),
            "带窗口值时不得回落缺省常量: {text}"
        );
    }

    /// 快照合并恢复(spec §8.5)的 kimi 侧契约 —— 生产路径是壳层 generic
    /// `restore_after_unapply` → core `restore_snapshot_merged`(与本 helper
    /// 共用 `merge_section_entries` 单一语义源):只补回快照中缺失的条目,
    /// 当前已有条目一律保留,返回 kept_current 计数。
    fn kimi_restore_merged(
        table: &mut toml::Table,
        snap: &kaya_core::agents::config_snapshot::ConfigSnapshot,
    ) -> usize {
        use kaya_core::agents::config_snapshot::merge_section_entries;
        let mut kept = 0;
        for section in ["providers", "models"] {
            let Some(snapshot_val) = snap.sections.get(section).and_then(|v| v.as_ref()) else {
                continue;
            };
            match table.get(section) {
                Some(current) => {
                    let mut cur = serde_json::to_value(current).unwrap();
                    kept += merge_section_entries(&mut cur, snapshot_val);
                    table.insert(section.into(), toml::Value::try_from(cur).unwrap());
                }
                None => {
                    table.insert(
                        section.into(),
                        toml::Value::try_from(snapshot_val.clone()).unwrap(),
                    );
                }
            }
        }
        kept
    }

    fn parse_toml(text: &str) -> toml::Table {
        toml::from_str(text).unwrap()
    }

    fn snapshot_with_providers(
        providers: Vec<&str>,
    ) -> kaya_core::agents::config_snapshot::ConfigSnapshot {
        let entries: serde_json::Map<String, serde_json::Value> = providers
            .into_iter()
            .map(|p| {
                (
                    p.to_string(),
                    serde_json::json!({"type": "openai", "base_url": "https://old.example/v1"}),
                )
            })
            .collect();
        kaya_core::agents::config_snapshot::ConfigSnapshot {
            last_applied_base_url: None,
            last_applied_values: std::collections::BTreeMap::new(),
            displaced_values: std::collections::BTreeMap::new(),
            pending_values: std::collections::BTreeMap::new(),
            version: 2,
            agent_id: "kimi-code".into(),
            taken_at_unix: 1_700_000_000,
            config_path: std::path::PathBuf::from("config.toml"),
            snapshot_missing: false,
            generation: 1,
            keys: std::collections::BTreeMap::new(),
            sections: std::collections::BTreeMap::from([(
                "providers".to_string(),
                Some(serde_json::Value::Object(entries)),
            )]),
        }
    }

    #[test]
    fn kimi_restore_only_fills_missing_entries_and_keeps_user_added() {
        let mut table = parse_toml(
            r#"
[providers."user-added"]
type = "openai"
base_url = "https://user.example/v1"

[models."user-added/main"]
provider = "user-added"
model = "x"
"#,
        );
        let snap = snapshot_with_providers(vec!["old-provider"]);
        let kept = kimi_restore_merged(&mut table, &snap);
        assert_eq!(kept, 0, "无冲突条目 kept_current = 0");
        assert!(
            table["providers"].get("user-added").is_some(),
            "用户接管期间新增的条目保留"
        );
        assert!(
            table["providers"].get("old-provider").is_some(),
            "快照里当前缺失的条目补回"
        );
        assert!(
            table["models"].get("user-added/main").is_some(),
            "models 节的用户条目不受 providers 合并影响"
        );
    }

    #[test]
    fn kimi_restore_keeps_current_when_user_modified_snapshot_entry() {
        let mut table = parse_toml(
            r#"
[providers."old-provider"]
type = "openai"
base_url = "https://modified.example/v1"
"#,
        );
        let snap = snapshot_with_providers(vec!["old-provider"]);
        let kept = kimi_restore_merged(&mut table, &snap);
        assert_eq!(kept, 1, "内容不同 → 当前优先,计 kept_current");
        assert_eq!(
            table["providers"]["old-provider"]["base_url"].as_str(),
            Some("https://modified.example/v1"),
            "用户改过的内容不得被快照覆盖"
        );
    }

    #[test]
    fn kimi_apply_takeover_removes_only_snapshot_foreign_entries() {
        // spec §8.5 删除式接管:只删「接管时已存在」(= 在接管快照 sections
        // 里)的条目;接管后用户新增的保留。
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("kimi-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"
default_model = "old/main"

[providers."old"]
type = "openai"
base_url = "https://old.example/v1"

[models."old/main"]
provider = "old"
model = "m"

[providers."user-added"]
type = "openai"
base_url = "https://user.example/v1"

[models."user-added/main"]
provider = "user-added"
model = "x"
"#,
        )
        .unwrap();
        let mut args = kimi_args(vec![("b1", "Bound (b1)")]);
        args.takeover_entries = Some(TakeoverEntries {
            providers: vec!["old".into()],
            models: vec!["old/main".into()],
        });
        let warnings = apply_config("kimi-code", home.path(), &args).unwrap();
        let table = read_toml_at(&path);
        assert!(
            table["providers"].get("old").is_none(),
            "快照里有的(接管时已存在)→ 删除: {table:?}"
        );
        assert!(
            table["models"].get("old/main").is_none(),
            "models 同步删除: {table:?}"
        );
        assert!(
            table["providers"].get("user-added").is_some(),
            "快照里没有的(接管后新增)→ 保留: {table:?}"
        );
        assert!(
            table["models"].get("user-added/main").is_some(),
            "用户新增 model 保留: {table:?}"
        );
        assert!(
            table["providers"].get("kaya-switch").is_some()
                && table["models"].get("kaya-switch/b1").is_some(),
            "kaya 命名空间照常写入: {table:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w == "gateway_foreign_entries_removed:kimi-code:2"),
            "删除计数 warn(spec §8.9): {warnings:?}"
        );
    }

    #[test]
    fn kimi_apply_takeover_without_snapshot_writes_kaya_namespace_only() {
        // spec §8.6 防卡死:快照不可用(replace_models 但 takeover_entries
        // = None)→ 一律不删非 kaya 条目,只写 kaya 命名空间 + warn。
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("kimi-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"
[providers."user-own"]
type = "openai"
base_url = "https://user.example/v1"
"#,
        )
        .unwrap();
        let args = kimi_args(vec![("b1", "Bound (b1)")]);
        let warnings = apply_config("kimi-code", home.path(), &args).unwrap();
        let table = read_toml_at(&path);
        assert!(
            table["providers"].get("user-own").is_some(),
            "快照不可用时绝不删除非 kaya 条目(删了恢复不了): {table:?}"
        );
        assert!(
            table["providers"].get("kaya-switch").is_some(),
            "kaya 命名空间照常写入: {table:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w == "kimi_takeover_no_snapshot:kimi-code"),
            "降级必须留痕: {warnings:?}"
        );
    }

    #[test]
    fn kimi_unapply_strips_every_kaya_switch_entry() {
        // 全量目录接管后 models 下有多条 kaya-switch/* —— unapply 全部摘除,
        // 一个不剩(旧实现只摘固定 main 一条)。
        let home = tempfile::tempdir().unwrap();
        apply_config(
            "kimi-code",
            home.path(),
            &kimi_args(vec![("b1", "Bound (b1)"), ("o1", "Other (o1)")]),
        )
        .unwrap();
        assert!(unapply_config("kimi-code", home.path()).unwrap());
        let path = config_path_for("kimi-code", home.path()).unwrap();
        let table = read_toml_at(&path);
        let kaya_models_left = table
            .get("models")
            .and_then(|m| m.as_table())
            .map(|m| m.keys().filter(|k| k.starts_with("kaya-switch/")).count())
            .unwrap_or(0);
        assert_eq!(kaya_models_left, 0, "全部 kaya-switch/* 条目摘除");
        assert!(
            table
                .get("providers")
                .and_then(|p| p.get("kaya-switch"))
                .is_none(),
            "kaya-switch provider 摘除(空表已收掉)"
        );
        assert!(
            table.get("default_model").is_none(),
            "kaya 别名默认指针摘除"
        );
        assert!(
            kaya_marks_cleared("kimi-code", home.path()),
            "读回校验口径同步:多条目现场也算摘干净"
        );
    }

    /// 端到端组合:接管(apply 按快照删 foreign)→ 撤除(unapply 摘 kaya
    /// 命名空间)→ generic 恢复路径(core `restore_snapshot_merged`,与壳层
    /// `restore_after_unapply` 同一调用)按 §8.5 把接管前原值合并回来。
    /// 顺序即「先摘 kaya 命名空间,再合并恢复」—— 恢复的条目无被误摘风险。
    #[test]
    fn kimi_revoke_roundtrip_restores_foreign_entries() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".kaya");
        let path = config_path_for("kimi-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"
default_model = "foreign/main"

[providers."foreign"]
type = "openai"
base_url = "https://foreign.example/v1"
api_key = "sk-foreign-own"

[models."foreign/main"]
provider = "foreign"
model = "fm"
"#,
        )
        .unwrap();
        // 接管前快照(capture 由 sync 层在 apply 前调用)。
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "kimi-code", &path, false)
            .unwrap();
        // 接管:全量目录 + 删除式接管(快照里的 foreign 被删)。
        let mut args = kimi_args(vec![("b1", "Bound (b1)")]);
        args.takeover_entries = Some(TakeoverEntries {
            providers: vec!["foreign".into()],
            models: vec!["foreign/main".into()],
        });
        apply_config("kimi-code", home.path(), &args).unwrap();
        let taken = read_toml_at(&path);
        assert!(
            taken["providers"].get("foreign").is_none(),
            "接管时删除快照内条目: {taken:?}"
        );
        assert!(taken["providers"].get("kaya-switch").is_some());

        // 撤除:先摘 kaya 命名空间,再合并恢复(generic 路径)。
        assert!(unapply_config("kimi-code", home.path()).unwrap());
        let outcome =
            kaya_core::agents::config_snapshot::restore_snapshot_merged(&root, "kimi-code", &path)
                .unwrap();
        assert!(outcome.restored);
        assert!(
            outcome.kaya_removed,
            "kaya 痕迹清零: {:?}",
            outcome.warnings
        );
        assert!(
            outcome.warnings.is_empty(),
            "干净恢复零警告: {:?}",
            outcome.warnings
        );
        let restored = read_toml_at(&path);
        assert!(
            restored["providers"].get("foreign").is_some(),
            "接管前原值合并回来: {restored:?}"
        );
        assert_eq!(
            restored["providers"]["foreign"]["api_key"].as_str(),
            Some("sk-foreign-own"),
            "用户明文 key 经快照恢复(0o600 域)"
        );
        assert!(
            restored["models"].get("foreign/main").is_some(),
            "models 条目同样补回: {restored:?}"
        );
        assert_eq!(
            restored["default_model"].as_str(),
            Some("foreign/main"),
            "默认模型指针写回"
        );
        assert!(
            restored["providers"].get("kaya-switch").is_none(),
            "kaya 命名空间不得残留: {restored:?}"
        );
        assert!(
            kaya_core::agents::config_snapshot::load_snapshot(&root, "kimi-code").is_none(),
            "恢复成功删快照"
        );
    }

    // —— 2026-10-19 全量目录 Task 12:opencode 全量 models + enabled_providers 门 ——

    /// 网关形态 opencode args fixture:loopback 端点 + 占位 token + 全量投影
    /// (catalog = (slug, display) 对,首行 = 绑定模型),`enabled_providers_supported`
    /// 取真(版本门主路径);回退 / 降级场景由用例自行改字段。
    fn opencode_args(catalog: Vec<(&str, &str)>) -> ModelConfigApplyArgs {
        let default_alias = catalog
            .first()
            .map(|(s, _)| format!("{KAYA_MODEL_ALIAS_PREFIX}{s}"))
            .unwrap_or_default();
        ModelConfigApplyArgs {
            base_url: "http://127.0.0.1:4567".into(),
            api_key: "kayagw_opencode_test".into(),
            model: default_alias.clone(),
            clear_api_key: false,
            catalog_models: catalog
                .iter()
                .map(|(slug, display)| {
                    catalog_row(&format!("{KAYA_MODEL_ALIAS_PREFIX}{slug}"), display, None)
                })
                .collect(),
            default_alias,
            claude_api_key_snapshot: None,

            managed_keys_restorable: true,
            replace_models: true,
            takeover_entries: None,
            model_display: None,
            enabled_providers_supported: true,
            codex_base_takeover: false,
        }
    }

    /// 接管前快照(capture 由 sync 层在 apply 前调用;opencode 无
    /// KIMI_CODE_HOME 式覆盖,kaya root = home/.kaya)。
    fn capture_opencode(home: &Path, cfg: &Path) {
        kaya_core::agents::config_snapshot::capture_if_needed(
            &home.join(".kaya"),
            "opencode",
            cfg,
            false,
        )
        .unwrap();
    }

    #[test]
    fn opencode_apply_writes_all_models_and_enables_only_kaya() {
        let home = tempfile::tempdir().unwrap();
        let args = opencode_args(vec![("b1", "Bound (b1)"), ("o1", "Other (o1)")]);
        apply_config("opencode", home.path(), &args).unwrap();
        let cfg = read_json_at(&config_path_for("opencode", home.path()).unwrap());
        // 顶层门:原本不存在 → 直接写,Revoke 删键即恢复。
        assert_eq!(cfg["enabled_providers"], serde_json::json!(["kaya"]));
        // 全量候选:每行一个 picker 条目(id / name;无 context 元数据则无 limit)。
        let models = cfg["provider"]["kaya"]["models"].as_object().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models["b1"]["id"], "kaya/b1");
        assert_eq!(models["b1"]["name"], "Bound (b1)");
        assert!(models["b1"].get("limit").is_none());
        assert_eq!(models["o1"]["id"], "kaya/o1");
        assert_eq!(cfg["model"], "kaya/b1", "顶层 model 指向绑定模型");
        assert_eq!(
            cfg["provider"]["kaya"]["options"]["baseURL"],
            "http://127.0.0.1:4567"
        );
        assert_eq!(
            cfg["provider"]["kaya"]["options"]["apiKey"], "kayagw_opencode_test",
            "只写占位 token,真实 key 永不落配置"
        );
    }

    #[test]
    fn opencode_apply_writes_limit_metadata_when_context_known() {
        let home = tempfile::tempdir().unwrap();
        let mut args = opencode_args(vec![("b1", "Bound (b1)")]);
        args.catalog_models = vec![
            crate::agent_model_sync::CatalogProjectionRow {
                max_output_tokens: Some(65_536),
                ..catalog_row("kaya/b1", "Bound (b1)", Some(131_072))
            },
            catalog_row("kaya/o1", "Other (o1)", None),
        ];
        apply_config("opencode", home.path(), &args).unwrap();
        let cfg = read_json_at(&config_path_for("opencode", home.path()).unwrap());
        let models = cfg["provider"]["kaya"]["models"].as_object().unwrap();
        assert_eq!(
            models["b1"]["limit"],
            serde_json::json!({"context": 131_072, "output": 65_536})
        );
        assert!(
            models["o1"].get("limit").is_none(),
            "无 context 元数据的行不写 limit"
        );
    }

    #[test]
    fn opencode_uses_estimate_only_for_a_known_context_without_output_metadata() {
        let home = tempfile::tempdir().unwrap();
        let mut args = opencode_args(vec![("b1", "Bound (b1)")]);
        args.catalog_models = vec![
            catalog_row("kaya/b1", "Bound (b1)", Some(131_072)),
            catalog_row("kaya/unknown", "Unknown", None),
        ];
        apply_config("opencode", home.path(), &args).unwrap();
        let cfg = read_json_at(&config_path_for("opencode", home.path()).unwrap());
        let models = cfg["provider"]["kaya"]["models"].as_object().unwrap();
        assert_eq!(
            models["b1"]["limit"],
            serde_json::json!({
                "context": 131_072,
                "output": 8_192,
            })
        );
        assert!(models["unknown"].get("limit").is_none());
        // covers 与 apply 同口径:刚写下的配置必须判覆盖(否则自愈重写
        // 死循环)。
        assert!(
            opencode_models_covers(
                home.path(),
                "kaya/b1",
                &args.catalog_models,
                OpencodeGateCheck::MustBeKaya,
            ),
            "apply 写下的形态必须被 covers 判覆盖(共用 opencode_limit_json)"
        );
    }

    #[test]
    fn opencode_vision_metadata_drift_enables_and_disables_image_input() {
        let home = tempfile::tempdir().unwrap();
        let mut args = opencode_args(vec![("b1", "Bound (b1)")]);
        let path = config_path_for("opencode", home.path()).unwrap();
        let covers = |args: &ModelConfigApplyArgs| {
            opencode_models_covers(
                home.path(),
                &args.model,
                &args.catalog_models,
                OpencodeGateCheck::MustBeKaya,
            )
        };
        args.catalog_models[0].vision_effective = false;
        apply_config("opencode", home.path(), &args).unwrap();
        assert!(covers(&args));

        args.catalog_models[0].vision_effective = true;
        assert!(!covers(&args));
        apply_config("opencode", home.path(), &args).unwrap();
        let config = read_json_at(&path);
        let model = &config["provider"]["kaya"]["models"]["b1"];
        assert_eq!(model["attachment"], true);
        assert_eq!(
            model["modalities"]["input"],
            serde_json::json!(["text", "image"])
        );
        assert!(covers(&args));

        args.catalog_models[0].vision_effective = false;
        assert!(!covers(&args));
        apply_config("opencode", home.path(), &args).unwrap();
        let config = read_json_at(&path);
        let model = &config["provider"]["kaya"]["models"]["b1"];
        assert!(model.get("attachment").is_none());
        assert!(model.get("modalities").is_none());
        assert!(covers(&args));
    }

    #[test]
    fn opencode_keeps_known_output_when_context_is_unknown() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("opencode", home.path()).unwrap();
        let mut args = opencode_args(vec![("b1", "Bound (b1)")]);
        let covers = |args: &ModelConfigApplyArgs| {
            opencode_models_covers(
                home.path(),
                &args.model,
                &args.catalog_models,
                OpencodeGateCheck::MustBeKaya,
            )
        };
        apply_config("opencode", home.path(), &args).unwrap();
        assert!(covers(&args));
        args.catalog_models[0].max_output_tokens = Some(4096);
        assert!(!covers(&args));
        apply_config("opencode", home.path(), &args).unwrap();
        let config = read_json_at(&path);
        assert_eq!(
            config["provider"]["kaya"]["models"]["b1"]["limit"],
            serde_json::json!({"context": 0, "output": 4096})
        );
        assert!(covers(&args));
    }

    #[test]
    fn opencode_v1_variant_overrides_model_default_effort() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("opencode", home.path()).unwrap();
        let mut args = opencode_args(vec![("b1", "Bound (b1)")]);
        args.catalog_models[0].thinking_default = Some("high".into());
        args.catalog_models[0].thinking_efforts = vec!["low".into(), "high".into()];
        apply_config("opencode", home.path(), &args).unwrap();

        let mut config = read_json_at(&path);
        let model = &config["provider"]["kaya"]["models"]["b1"];
        let mut options = model["options"].as_object().unwrap().clone();
        assert_eq!(options["reasoningEffort"], "high");
        // OpenCode v1.19.5 的 LLMRequestPrep 在模型 options 上直接合并所选
        // variant。这里仅覆盖同名标量，浅合并与实际的深合并等价。
        options.extend(model["variants"]["low"].as_object().unwrap().clone());
        assert_eq!(options["reasoningEffort"], "low");

        config["provider"]["kaya"]["models"]["b1"]["variants"]["low"] =
            serde_json::json!({"settings":{"reasoningEffort":"low"}});
        std::fs::write(&path, config.to_string()).unwrap();
        assert!(!opencode_models_covers(
            home.path(),
            &args.model,
            &args.catalog_models,
            OpencodeGateCheck::MustBeKaya,
        ));
    }

    #[test]
    fn opencode_unapply_restores_enabled_providers() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("opencode", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // 原值存在:快照 → apply 覆写为门 → unapply 显式写回原值。
        std::fs::write(
            &path,
            r#"{"enabled_providers":["openai"],"model":"openrouter/qwen","provider":{"openrouter":{"options":{"baseURL":"https://openrouter.ai/api/v1"}}}}"#,
        )
        .unwrap();
        capture_opencode(home.path(), &path);
        // 生产形态:sync 在 capture 后按快照填删除集合(快照可用 = 允许
        // 覆写用户原门值,决策 3)。
        let mut args = opencode_args(vec![("b1", "Bound (b1)")]);
        args.takeover_entries = Some(TakeoverEntries::default());
        apply_config("opencode", home.path(), &args).unwrap();
        let cfg = read_json_at(&path);
        assert_eq!(cfg["enabled_providers"], serde_json::json!(["kaya"]));

        assert!(unapply_config("opencode", home.path()).unwrap());
        let cfg = read_json_at(&path);
        assert_eq!(
            cfg["enabled_providers"],
            serde_json::json!(["openai"]),
            "unapply 必须显式写回快照原值(数组节 generic 合并不逐元素补回)"
        );
        assert!(
            cfg["provider"]["openrouter"].is_object(),
            "门路径不删用户 provider,只隐藏"
        );

        // 壳层 generic 恢复随后跑(生产路径):用户顶层 model 经 keys 写回,
        // enabled_providers 当前已是原值 → 数组节整体当前优先,如实计 kept。
        let outcome = kaya_core::agents::config_snapshot::restore_snapshot_merged(
            &home.path().join(".kaya"),
            "opencode",
            &path,
        )
        .unwrap();
        assert!(outcome.restored);
        assert!(
            outcome.kaya_removed,
            "kaya 痕迹清零: {:?}",
            outcome.warnings
        );
        assert!(
            outcome
                .warnings
                .iter()
                .any(|w| w == "snapshot_merge_kept_current:opencode:1"),
            "数组节整体当前优先的如实留痕: {:?}",
            outcome.warnings
        );
        let cfg = read_json_at(&path);
        assert_eq!(cfg["enabled_providers"], serde_json::json!(["openai"]));
        assert_eq!(
            cfg["model"], "openrouter/qwen",
            "用户顶层 model 经 keys 恢复"
        );
        assert!(
            kaya_core::agents::config_snapshot::load_snapshot(
                &home.path().join(".kaya"),
                "opencode"
            )
            .is_none(),
            "恢复成功删快照"
        );
    }

    #[test]
    fn opencode_unapply_deletes_gate_when_no_original() {
        // 原值不存在:快照记 None → apply 写门 → unapply 删键。
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("opencode", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"provider":{"openrouter":{"options":{"baseURL":"https://openrouter.ai/api/v1"}}}}"#,
        )
        .unwrap();
        capture_opencode(home.path(), &path);
        apply_config(
            "opencode",
            home.path(),
            &opencode_args(vec![("b1", "Bound (b1)")]),
        )
        .unwrap();
        assert_eq!(
            read_json_at(&path)["enabled_providers"],
            serde_json::json!(["kaya"])
        );

        assert!(unapply_config("opencode", home.path()).unwrap());
        let cfg = read_json_at(&path);
        assert!(
            cfg.get("enabled_providers").is_none(),
            "接管前不存在 → Revoke 删键"
        );
        let outcome = kaya_core::agents::config_snapshot::restore_snapshot_merged(
            &home.path().join(".kaya"),
            "opencode",
            &path,
        )
        .unwrap();
        assert!(outcome.kaya_removed, "{:?}", outcome.warnings);
        assert!(
            read_json_at(&path).get("enabled_providers").is_none(),
            "快照该节为 None,generic 恢复不得补回"
        );
    }

    #[test]
    fn opencode_apply_gate_without_snapshot_keeps_user_enabled_providers() {
        // 决策 3 降级:覆写用户原 enabled_providers 必须先有可用快照 —
        // takeover_entries = None(抓取失败 / V1NoSections)→ 不覆写,只写
        // kaya 命名空间 + warn。
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("opencode", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"enabled_providers":["openai"]}"#).unwrap();
        let args = opencode_args(vec![("b1", "Bound (b1)")]);
        let warnings = apply_config("opencode", home.path(), &args).unwrap();
        let cfg = read_json_at(&path);
        assert_eq!(
            cfg["enabled_providers"],
            serde_json::json!(["openai"]),
            "无快照不得覆写用户原值(删了/改了恢复不了)"
        );
        assert!(
            cfg["provider"]["kaya"].is_object(),
            "kaya 命名空间照常写入: {cfg}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w == "opencode_takeover_no_snapshot:opencode"),
            "降级必须留痕: {warnings:?}"
        );
    }

    #[test]
    fn opencode_apply_fallback_removes_only_snapshot_foreign_providers() {
        // 版本不支持 enabled_providers 的回退(决策 8 保留):不删用户配置,
        // 快照后按删除集合移除「接管时已存在」的其它 provider 块 —— 接管后
        // 用户新增的不在集合里,保留(spec §8.5);本路径不写 enabled_providers。
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("opencode", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"provider":{"old":{"options":{"baseURL":"https://old.example/v1"}},"user-added":{"options":{"baseURL":"https://user.example/v1"}}}}"#,
        )
        .unwrap();
        capture_opencode(home.path(), &path);
        let mut args = opencode_args(vec![("b1", "Bound (b1)")]);
        args.enabled_providers_supported = false;
        args.takeover_entries = Some(TakeoverEntries {
            providers: vec!["old".into()],
            models: Vec::new(),
        });
        let warnings = apply_config("opencode", home.path(), &args).unwrap();
        let cfg = read_json_at(&path);
        assert!(
            cfg["provider"].get("old").is_none(),
            "快照里有的(接管时已存在)→ 移除: {cfg}"
        );
        assert!(
            cfg["provider"]["user-added"].is_object(),
            "快照里没有的(接管后新增)→ 保留: {cfg}"
        );
        assert!(
            cfg["provider"]["kaya"].is_object(),
            "kaya 命名空间照常写入: {cfg}"
        );
        assert!(
            cfg.get("enabled_providers").is_none(),
            "版本不支持时回退路径不写门: {cfg}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w == "gateway_foreign_entries_removed:opencode:1"),
            "移除计数 warn(spec §8.9): {warnings:?}"
        );
    }

    #[test]
    fn opencode_apply_fallback_without_snapshot_removes_nothing() {
        // 决策 3 降级:移除其它 provider 块同属「删了恢复不了」的破坏面 —
        // 快照不可用 → 一个块都不移除,只写 kaya 命名空间 + warn。
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("opencode", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"provider":{"user-own":{"options":{"baseURL":"https://user.example/v1"}}}}"#,
        )
        .unwrap();
        let mut args = opencode_args(vec![("b1", "Bound (b1)")]);
        args.enabled_providers_supported = false;
        let warnings = apply_config("opencode", home.path(), &args).unwrap();
        let cfg = read_json_at(&path);
        assert!(
            cfg["provider"]["user-own"].is_object(),
            "快照不可用时绝不移除非 kaya provider 块: {cfg}"
        );
        assert!(
            cfg["provider"]["kaya"].is_object(),
            "kaya 命名空间照常写入: {cfg}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w == "opencode_takeover_no_snapshot:opencode"),
            "降级必须留痕: {warnings:?}"
        );
    }

    /// 端到端:版本回退路径接管(按快照移除 foreign provider 块,不写门)
    /// → unapply(摘 kaya 命名空间 + 显式恢复 enabled_providers)→ generic
    /// 恢复(壳层 `restore_after_unapply` 同一 core 函数)把 foreign 块与
    /// 用户原值合并回来。
    #[test]
    fn opencode_revoke_roundtrip_restores_fallback_removed_providers() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("opencode", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"enabled_providers":["openai"],"model":"foreign/main","provider":{"foreign":{"options":{"baseURL":"https://foreign.example/v1","apiKey":"sk-foreign-own"}}}}"#,
        )
        .unwrap();
        capture_opencode(home.path(), &path);
        let mut args = opencode_args(vec![("b1", "Bound (b1)")]);
        args.enabled_providers_supported = false;
        args.takeover_entries = Some(TakeoverEntries {
            providers: vec!["foreign".into()],
            models: Vec::new(),
        });
        apply_config("opencode", home.path(), &args).unwrap();
        let taken = read_json_at(&path);
        assert!(
            taken["provider"].get("foreign").is_none(),
            "回退接管移除快照内 foreign 块: {taken}"
        );
        assert_eq!(
            taken["enabled_providers"],
            serde_json::json!(["openai"]),
            "用户原门值不被回退路径触碰(本就没写门)"
        );

        // 撤除:先摘 kaya 命名空间 + 显式恢复 enabled_providers,再合并恢复。
        assert!(unapply_config("opencode", home.path()).unwrap());
        let outcome = kaya_core::agents::config_snapshot::restore_snapshot_merged(
            &home.path().join(".kaya"),
            "opencode",
            &path,
        )
        .unwrap();
        assert!(outcome.restored);
        assert!(
            outcome.kaya_removed,
            "kaya 痕迹清零: {:?}",
            outcome.warnings
        );
        let restored = read_json_at(&path);
        assert_eq!(
            restored["enabled_providers"],
            serde_json::json!(["openai"]),
            "unapply 显式写回的门原值经合并保持"
        );
        assert!(
            restored["provider"]["foreign"].is_object(),
            "foreign 块按快照条目级补回: {restored}"
        );
        assert_eq!(
            restored["provider"]["foreign"]["options"]["apiKey"], "sk-foreign-own",
            "用户明文 key 经快照恢复(0o600 域)"
        );
        assert_eq!(restored["model"], "foreign/main", "用户顶层 model 写回");
        assert!(
            restored["provider"].get("kaya").is_none(),
            "kaya 命名空间不得残留: {restored}"
        );
        assert!(
            kaya_core::agents::config_snapshot::load_snapshot(
                &home.path().join(".kaya"),
                "opencode"
            )
            .is_none(),
            "恢复成功删快照"
        );
    }

    #[test]
    fn opencode_unapply_strips_kaya_provider_only() {
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("opencode", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"$schema":"https://opencode.ai/config.json","theme":"dark","provider":{"openrouter":{"options":{"baseURL":"https://openrouter.ai/api/v1","apiKey":"user-own"}}}}"#,
        )
        .unwrap();
        apply_config(
            "opencode",
            home.path(),
            &args("https://api.deepseek.com/v1", "sk-3", "deepseek-chat"),
        )
        .unwrap();

        assert!(unapply_config("opencode", home.path()).unwrap());

        let v = read_json_at(&path);
        assert!(v["provider"].get("kaya").is_none());
        assert_eq!(v["provider"]["openrouter"]["options"]["apiKey"], "user-own");
        assert_eq!(v["$schema"], "https://opencode.ai/config.json");
        assert_eq!(v["theme"], "dark");
        assert!(
            v.get("model").is_none(),
            "顶层 model 以 kaya/ 开头(= kaya 选的值)时删除"
        );
        assert!(!get_status("opencode", home.path()).unwrap().has_api_key);
    }

    #[test]
    fn opencode_unapply_keeps_foreign_top_level_model() {
        // 顶层 model 指向用户自己的 provider 时不得删(只有 kaya/ 前缀才是
        // kaya 写过的值);只剩 kaya 的 provider 表收掉。
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("opencode", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"model":"openrouter/qwen","provider":{"kaya":{"options":{"baseURL":"https://old.example/v1","apiKey":"sk-old"}}}}"#,
        )
        .unwrap();

        assert!(unapply_config("opencode", home.path()).unwrap());

        let v = read_json_at(&path);
        assert_eq!(v["model"], "openrouter/qwen");
        assert!(v.get("provider").is_none(), "只剩 kaya 的 provider 表收掉");
    }

    #[test]
    fn codex_unapply_removes_profile_and_catalog_only() {
        let home = tempfile::tempdir().unwrap();
        apply_config(
            "codex",
            home.path(),
            &args("https://api.deepseek.com", "sk-4", "deepseek-v4-flash"),
        )
        .unwrap();
        let profile = config_path_for("codex", home.path()).unwrap();
        assert!(profile.exists());
        // 生成物在本机无 codex 二进制时不存在,手工种一份(删除行为与来源无关)
        let catalog = home.path().join(CODEX_CATALOG_FILE);
        std::fs::write(&catalog, "{\"models\":[]}").unwrap();
        // 官方 base config.toml 是 codex CLI / ChatGPT 桌面 app 的地盘
        let base_text = "model_provider = \"openai\"\nmodel = \"gpt-6-astra\"\n\n[desktop]\nfollowUpQueueMode = \"steer\"\n";
        let base = home.path().join(CODEX_BASE_CONFIG_FILE);
        std::fs::write(&base, base_text).unwrap();

        assert!(unapply_config("codex", home.path()).unwrap());

        // 2026-10-15 round-1 F1:语义是「模型键摘除」,apply 产物只剩 kaya
        // 键 → 摘完是空壳 → 删文件(与整删的旧行为在此形态下不可区分)。
        assert!(!profile.exists(), "纯 kaya profile 摘空后必须删文件");
        assert!(!catalog.exists(), "生成的模型目录必须删掉");
        assert_eq!(
            std::fs::read_to_string(&base).unwrap(),
            base_text,
            "官方 base config.toml 不是 kaya 的托管物,不碰"
        );
        assert!(
            !unapply_config("codex", home.path()).unwrap(),
            "已删干净 → false"
        );
    }

    /// 2026-10-24 review 阻塞修复:apply 往 kaya profile 顶层写的思考档位
    /// (`model_reasoning_effort`)是 kaya 投影,Revoke 必须摘掉 —— 此前
    /// `codex_strip_legacy` 的清单漏了它,停网关 / 解绑 / 删 provider 后
    /// `codex --profile kaya` 仍会继承旧 kaya 档位并覆盖 base config 的用户
    /// 档位。摘除计入 `changed`:纯 kaya profile 必须走到删文件分支;官方
    /// base config 里的同名键是**用户的**,一个字都不动。
    #[test]
    fn codex_unapply_strips_projected_effort_and_preserves_user_base_effort() {
        let home = tempfile::tempdir().unwrap();
        // 绑定模型显式默认档 = minimal(apply 会写进 profile 顶层)。
        let rows = vec![crate::agent_model_sync::CatalogProjectionRow {
            alias: "kaya/gpt-5".into(),
            upstream_model: String::new(),
            codex_native: false,
            codex_max_context_window: None,
            display: "302ai (gpt-5)".into(),
            context_window: Some(400_000),
            max_output_tokens: None,
            vision: false,
            adapter: None,
            priority: 0,
            display_name: None,
            capabilities: vec!["tool_use".into(), "thinking".into()],
            vision_effective: false,
            thinking_efforts: vec!["minimal".into(), "low".into()],
            thinking_default: Some("minimal".into()),
        }];
        let mut a = args("http://127.0.0.1:19737", "kayagw_codex_x", "kaya/gpt-5");
        a.default_alias = "kaya/gpt-5".into();
        a.catalog_models = rows;
        apply_config("codex", home.path(), &a).unwrap();
        let profile = config_path_for("codex", home.path()).unwrap();
        assert_eq!(
            read_toml_table(&profile)
                .unwrap()
                .get(CODEX_EFFORT_KEY)
                .and_then(|v| v.as_str()),
            Some("minimal"),
            "apply 必须把绑定模型的默认档写进 profile"
        );
        // 官方 base config 里用户自己的档位(接管前就存在)。
        let base_text = "model_provider = \"openai\"\nmodel = \"gpt-6-astra\"\n\
                         model_reasoning_effort = \"high\"\n";
        let base = home.path().join(CODEX_BASE_CONFIG_FILE);
        std::fs::write(&base, base_text).unwrap();

        assert!(unapply_config("codex", home.path()).unwrap());

        assert!(
            !profile.exists(),
            "纯 kaya profile(摘掉投影档位后为空)必须删文件"
        );
        assert_eq!(
            std::fs::read_to_string(&base).unwrap(),
            base_text,
            "base config 的 model_reasoning_effort 是用户的,不得删除/改写"
        );

        // 含 tune 键的 profile:只摘投影档位,文件与 tune 键保留。
        apply_config("codex", home.path(), &a).unwrap();
        let mut table = read_toml_table(&profile).unwrap();
        table.insert(
            "model_auto_compact_token_limit".to_string(),
            toml::Value::Integer(272000),
        );
        std::fs::write(&profile, toml::to_string_pretty(&table).unwrap()).unwrap();
        assert!(unapply_config("codex", home.path()).unwrap());
        assert!(profile.exists(), "含 tune 键的 profile 不得整删");
        let after = read_toml_table(&profile).unwrap();
        assert!(
            after.get(CODEX_EFFORT_KEY).is_none(),
            "投影档位必须摘除: {after:?}"
        );
        assert_eq!(
            after
                .get("model_auto_compact_token_limit")
                .and_then(|v| v.as_integer()),
            Some(272000),
            "tune 键原样保留"
        );
        assert_eq!(
            std::fs::read_to_string(&base).unwrap(),
            base_text,
            "第二轮 Revoke 同样不碰 base config"
        );
    }

    /// review round-1 F1(2026-10-15):Agent Tune 与 sync 写同一个 codex
    /// profile(tune 写 `tui.status_line` / `notify` /
    /// `model_auto_compact_token_limit`)—— un-apply 只能做键级摘除:
    /// 模型键摘掉(含明文 key 与指向 kaya catalog 的指针)、tune 键逐字
    /// 保留、文件不删;生成的 catalog 是 sync 生成物,照删。
    #[test]
    fn codex_unapply_strips_model_keys_but_keeps_tune_keys() {
        let home = tempfile::tempdir().unwrap();
        apply_config(
            "codex",
            home.path(),
            &args("https://api.deepseek.com", "sk-4", "deepseek-v4-flash"),
        )
        .unwrap();
        let profile = config_path_for("codex", home.path()).unwrap();
        let catalog = home.path().join(CODEX_CATALOG_FILE);
        // 在 apply 产物上补:① tune 写入的同批键(与
        // agents/tune.rs::codex_tune 对应);② catalog 指针显式种上
        // (本机有无 codex 二进制决定 apply 是否写过,测试要确定地覆盖
        // 「指针被摘」这一条)。
        let mut table = read_toml_table(&profile).unwrap();
        let mut tui = toml::Table::new();
        tui.insert(
            "status_line".to_string(),
            toml::Value::Array(vec![toml::Value::String("model-with-context".into())]),
        );
        table.insert("tui".to_string(), toml::Value::Table(tui));
        table.insert(
            "notify".to_string(),
            toml::Value::Array(vec![toml::Value::String(
                "/Users/x/.kaya/agent-tune/codex-notify.sh".into(),
            )]),
        );
        table.insert(
            "model_auto_compact_token_limit".to_string(),
            toml::Value::Integer(272000),
        );
        table.insert(
            "model_catalog_json".to_string(),
            toml::Value::String(catalog.display().to_string()),
        );
        std::fs::write(&profile, toml::to_string_pretty(&table).unwrap()).unwrap();
        std::fs::write(&catalog, "{\"models\":[]}").unwrap();

        assert!(unapply_config("codex", home.path()).unwrap());

        assert!(profile.exists(), "含 tune 键的 profile 不得整删");
        let after = read_toml_table(&profile).unwrap();
        for key in [
            "model_provider",
            "model",
            "model_catalog_json",
            "model_providers",
        ] {
            assert!(
                after.get(key).is_none(),
                "kaya 模型键 {key} 必须摘除: {after:?}"
            );
        }
        // tune 三项原样保留。
        assert!(
            after
                .get("tui")
                .and_then(|t| t.get("status_line"))
                .is_some(),
            "tui.status_line 必须保留: {after:?}"
        );
        assert!(after.get("notify").is_some(), "notify 必须保留: {after:?}");
        assert_eq!(
            after
                .get("model_auto_compact_token_limit")
                .and_then(|v| v.as_integer()),
            Some(272000),
            "model_auto_compact_token_limit 必须保留: {after:?}"
        );
        let text = std::fs::read_to_string(&profile).unwrap();
        assert!(!text.contains("sk-4"), "明文 key 不得留在 profile");
        assert!(!catalog.exists(), "生成的 catalog 照删");
        // 摘除走了写回路径 → 按本文件惯例留 .bak。
        assert!(
            std::path::PathBuf::from(format!("{}.bak", profile.display())).exists(),
            "写回必须留 .bak"
        );
        // 再跑一遍:模型键已无、catalog 已删 → 零改动,profile 不动。
        assert!(
            !unapply_config("codex", home.path()).unwrap(),
            "摘干净后必须回 false(幂等)"
        );
    }

    /// round-1 F1 的另一半:tune-only profile(无 kaya 模型键)不是 sync
    /// 的托管物 —— un-apply 零改动,文件逐字不动、不制造 .bak。
    #[test]
    fn codex_unapply_leaves_tune_only_profile_untouched() {
        let home = tempfile::tempdir().unwrap();
        let profile = config_path_for("codex", home.path()).unwrap();
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        let text =
            "model_auto_compact_token_limit = 272000\n\n[tui]\nstatus_line = [\"model-with-context\"]\n";
        std::fs::write(&profile, text).unwrap();

        assert!(
            !unapply_config("codex", home.path()).unwrap(),
            "tune-only profile 无 kaya 模型键 → 零改动"
        );
        assert_eq!(
            std::fs::read_to_string(&profile).unwrap(),
            text,
            "tune-only profile 必须逐字不动"
        );
        assert!(
            !std::path::PathBuf::from(format!("{}.bak", profile.display())).exists(),
            "零改动不得写盘(不制造 .bak)"
        );
    }

    /// B2:un-apply 必须把 **旧版布局** 写在官方 base config.toml 里的 kaya
    /// 痕迹一并清掉。2026-09-09 之前的 kaya 直接把顶层 `model_provider` /
    /// `model` / `model_catalog_json` 与 `[model_providers."kaya"]`(含明文
    /// bearer)写进官方 config.toml;只删 profile 与 catalog 会让这些痕迹
    /// (外加指向已删 catalog 的悬空指针)留在用户配置里 —— ChatGPT 桌面
    /// app 与 CLI 共享这个文件,于是「删了条目,agent 还在用旧端点与明文 key」。
    /// 用户自己的键与其它 provider 段一个不动。
    #[test]
    fn codex_unapply_strips_legacy_kaya_traces_from_base_config() {
        let home = tempfile::tempdir().unwrap();
        // 旧版 kaya 写下的 base config.toml;profile 与 catalog 同时存在
        // (新版本已建 profile,但 base 里的旧痕迹还在)。
        let base = seed_legacy_codex_config(home.path());
        let profile = config_path_for("codex", home.path()).unwrap();
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(&profile, "model_provider = \"kaya\"\n").unwrap();
        let catalog = home.path().join(CODEX_CATALOG_FILE);
        std::fs::write(&catalog, "{\"models\":[]}").unwrap();

        assert!(unapply_config("codex", home.path()).unwrap());

        assert!(!profile.exists(), "kaya profile 必须删掉");
        assert!(!catalog.exists(), "生成的模型目录必须删掉");
        let text = std::fs::read_to_string(&base).unwrap();
        let config: toml::Table = toml::from_str(&text).unwrap();
        for key in ["model_provider", "model", "model_catalog_json"] {
            assert!(
                config.get(key).is_none(),
                "旧版 kaya 的顶层 {key} 必须清掉: {config:?}"
            );
        }
        assert!(
            config
                .get("model_providers")
                .and_then(|p| p.get("kaya"))
                .is_none(),
            "旧版 kaya 的 provider 块必须清掉: {config:?}"
        );
        assert!(!text.contains("sk-old"), "明文 key 不得留在 base config");
        // 用户自己的东西一个不动。
        assert_eq!(
            config["model_providers"]["openai"]["base_url"].as_str(),
            Some("https://api.openai.com/v1")
        );
        assert_eq!(config["model_reasoning_effort"].as_str(), Some("high"));
        assert_eq!(
            config["desktop"]["followUpQueueMode"].as_str(),
            Some("steer")
        );
    }

    #[test]
    fn unapply_config_is_idempotent_and_only_writes_when_changed() {
        let home = tempfile::tempdir().unwrap();
        for (agent, key) in [
            ("claude-code", "sk-1"),
            ("kimi-code", "sk-2"),
            ("opencode", "sk-3"),
        ] {
            apply_config(agent, home.path(), &args("https://a/v1", key, "m1")).unwrap();
            assert!(
                unapply_config(agent, home.path()).unwrap(),
                "{agent}: 首删有改动"
            );
            let path = config_path_for(agent, home.path()).unwrap();
            let bak = std::path::PathBuf::from(format!("{}.bak", path.display()));
            let before = std::fs::read(&path).unwrap();
            let _ = std::fs::remove_file(&bak);
            assert!(
                !unapply_config(agent, home.path()).unwrap(),
                "{agent}: 干净配置必须回 false"
            );
            assert!(!bak.exists(), "{agent}: 无改动不得写盘(不制造 .bak)");
            assert_eq!(std::fs::read(&path).unwrap(), before, "{agent}: 内容不得变");
        }
    }

    #[test]
    fn unapply_config_missing_file_is_a_noop() {
        // 文件不存在 → false 且不创建文件;不支持的 agent 与 get_status 对
        // 未知 id 的 unsupported() 同姿态,回 false 而不是报错。
        let home = tempfile::tempdir().unwrap();
        for agent in SUPPORTED_AGENT_IDS {
            assert!(
                !unapply_config(agent, home.path()).unwrap(),
                "{agent}: 应回 false"
            );
            assert!(
                !config_path_for(agent, home.path()).unwrap().exists(),
                "{agent}: 不得创建文件"
            );
        }
        assert!(!unapply_config("my-agent", home.path()).unwrap());
    }

    #[test]
    fn current_api_key_reads_plaintext_key_per_agent() {
        let home = tempfile::tempdir().unwrap();
        for (agent, key) in [
            ("claude-code", "sk-1"),
            ("kimi-code", "sk-2"),
            ("opencode", "sk-3"),
            ("codex", "sk-4"),
        ] {
            assert!(
                current_api_key(agent, home.path()).is_none(),
                "{agent}: 无配置 → None"
            );
            apply_config(agent, home.path(), &args("https://a/v1", key, "m1")).unwrap();
            assert_eq!(
                current_api_key(agent, home.path()).as_deref(),
                Some(key),
                "{agent}: 应读回明文 key"
            );
            // un-apply 后读不到
            assert!(unapply_config(agent, home.path()).unwrap());
            assert!(
                current_api_key(agent, home.path()).is_none(),
                "{agent}: un-apply 后应读不到 key"
            );
        }
        assert!(current_api_key("my-agent", home.path()).is_none());
    }

    #[test]
    fn claude_user_own_api_key_is_not_a_managed_credential() {
        // n4:claude 的托管凭据字段只有 `ANTHROPIC_AUTH_TOKEN`。用户自己手写
        // 的 `ANTHROPIC_API_KEY` 既不算「已配置密钥」也不算「当前 key」——
        // 认它的话,面板会在 `entry_key_present=false` 时判出假 drift 并放开
        // 「使用」按钮,一按就把这把 kaya 从未写过的密钥删掉。
        let home = tempfile::tempdir().unwrap();
        let path = config_path_for("claude-code", home.path()).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"env":{"ANTHROPIC_API_KEY":"user-own","ANTHROPIC_BASE_URL":"https://u/v1","ANTHROPIC_MODEL":"m"}}"#,
        )
        .unwrap();
        assert!(
            current_api_key("claude-code", home.path()).is_none(),
            "用户的 API_KEY 不是 kaya 的 key"
        );
        let s = get_status("claude-code", home.path()).unwrap();
        assert!(
            !s.has_api_key,
            "has_api_key = kaya 托管字段在不在,不是「有没有任何 key」"
        );
        // 无 marker / 快照时用户自己的连接字段同样不能被认领删除。
        assert!(!unapply_config("claude-code", home.path()).unwrap());
        assert_eq!(read_json_at(&path)["env"]["ANTHROPIC_API_KEY"], "user-own");
    }

    #[test]
    fn current_api_key_codex_covers_env_key_and_legacy_layout() {
        // env_key(官方推荐机制,值不是 key 本身但同属「已配凭据」)与旧版
        // base config.toml 布局的读取口径必须与 codex_get 一致。
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join(CODEX_BASE_CONFIG_FILE),
            "model_provider = \"kaya\"\nmodel = \"old\"\n\n[model_providers.\"kaya\"]\n\
             base_url = \"https://old.example/v1\"\nexperimental_bearer_token = \"sk-legacy\"\n",
        )
        .unwrap();
        assert_eq!(
            current_api_key("codex", home.path()).as_deref(),
            Some("sk-legacy"),
            "无 profile 时回退旧版 base config.toml"
        );

        std::fs::write(
            home.path().join("kaya.config.toml"),
            "model_provider = \"kaya\"\nmodel = \"new\"\n\n[model_providers.\"kaya\"]\n\
             base_url = \"https://new.example/v1\"\nenv_key = \"MY_PROVIDER_KEY\"\n",
        )
        .unwrap();
        assert_eq!(
            current_api_key("codex", home.path()).as_deref(),
            Some("MY_PROVIDER_KEY"),
            "profile 存在时优先,bearer 缺省回退 env_key"
        );
    }

    /// 2026-10-12 多账号:adoption 三元组专用的明文口径 —— claude / kimi /
    /// opencode 与 `current_api_key` 一致;codex 的 env_key 形态(变量名,
    /// 非 key 本体)返回 None,bearer 形态正常读出。
    #[test]
    fn current_plaintext_api_key_matches_except_codex_env_key() {
        let home = tempfile::tempdir().unwrap();
        for (agent, key) in [
            ("claude-code", "sk-1"),
            ("kimi-code", "sk-2"),
            ("opencode", "sk-3"),
            ("codex", "sk-4"),
        ] {
            assert!(current_plaintext_api_key(agent, home.path()).is_none());
            apply_config(agent, home.path(), &args("https://a/v1", key, "m1")).unwrap();
            assert_eq!(
                current_plaintext_api_key(agent, home.path()).as_deref(),
                Some(key),
                "{agent}: bearer / 明文口径应读回 key"
            );
        }
        assert!(current_plaintext_api_key("my-agent", home.path()).is_none());

        // codex env_key:同步口径算「已配置」,明文口径不可得(None)。
        let home2 = tempfile::tempdir().unwrap();
        std::fs::write(
            home2.path().join("kaya.config.toml"),
            "model_provider = \"kaya\"\nmodel = \"m\"\n\n[model_providers.\"kaya\"]\n\
             base_url = \"https://a/v1\"\nenv_key = \"MY_PROVIDER_KEY\"\n",
        )
        .unwrap();
        assert_eq!(
            current_plaintext_api_key("codex", home2.path()),
            None,
            "env_key 是变量名,参与 key 比对只会假 mismatch"
        );
        assert_eq!(
            current_api_key("codex", home2.path()).as_deref(),
            Some("MY_PROVIDER_KEY")
        );
        // bearer 与 env_key 同在时明文口径取 bearer(与 current_api_key 同优先级)。
        std::fs::write(
            home2.path().join("kaya.config.toml"),
            "model_provider = \"kaya\"\nmodel = \"m\"\n\n[model_providers.\"kaya\"]\n\
             base_url = \"https://a/v1\"\nexperimental_bearer_token = \"sk-real\"\n\
             env_key = \"MY_PROVIDER_KEY\"\n",
        )
        .unwrap();
        assert_eq!(
            current_plaintext_api_key("codex", home2.path()).as_deref(),
            Some("sk-real")
        );
    }

    /// n3 tripwire:`agent_model_sync` 的身份登记 / 收敛按 home 解析 agent 配置
    /// 路径(`kaya_core::agents::config::config_path_for`),而这里是命令层的
    /// agent 白名单 —— 两份清单分居两个 crate、各自演化,漏同步会让某个 agent
    /// 「能配但认领不到」或反之。顺序也必须一致(登记时按序遍历)。改任一侧
    /// 就会在这里红。
    #[test]
    fn supported_agent_ids_matches_core_config_agents() {
        assert_eq!(
            SUPPORTED_AGENT_IDS,
            kaya_core::agents::config::SUPPORTED_CONFIG_AGENTS
        );
    }

    #[cfg(unix)]
    #[test]
    fn codex_sync_model_catalog_removes_kaya_owned_pointer_on_donor_failure_and_preserves_user_pointer(
    ) {
        use std::os::unix::fs::PermissionsExt;

        let write_script = |dir: &Path, name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };

        let tools = tempfile::tempdir().unwrap();
        let run_failed_bin = tools.path().join("missing-codex-bin");
        let not_json_bin = write_script(tools.path(), "codex-not-json", "printf 'not json'");
        let no_donor_bin = write_script(
            tools.path(),
            "codex-no-donor",
            "printf '%s' '{\"models\":[]}'",
        );

        let a = args("https://api.deepseek.com/v1", "sk-1", "kaya/deepseek-v4");

        for (bin, expected_warn) in [
            (None, "agent_model_catalog_warning:no_binary"),
            (
                Some(run_failed_bin.as_path()),
                "agent_model_catalog_warning:run_failed",
            ),
            (
                Some(not_json_bin.as_path()),
                "agent_model_catalog_warning:not_json",
            ),
            (
                Some(no_donor_bin.as_path()),
                "agent_model_catalog_warning:no_donor",
            ),
        ] {
            // 1. kaya 自有指针（以 CODEX_CATALOG_FILE 结尾）在 donor 失败时必须从 profile 摘除。
            let home_kaya = tempfile::tempdir().unwrap();
            let profile_path = config_path_for("codex", home_kaya.path()).unwrap();
            let stale_ptr = home_kaya.path().join(CODEX_CATALOG_FILE);
            std::fs::write(
                &profile_path,
                format!(
                    "model_catalog_json = {}\n",
                    toml::Value::String(stale_ptr.display().to_string())
                ),
            )
            .unwrap();
            let warnings = codex_apply_with(home_kaya.path(), &a, bin).unwrap();
            assert_eq!(warnings, vec![expected_warn.to_string()]);
            let profile = read_codex_profile(home_kaya.path());
            assert!(
                profile.get("model_catalog_json").is_none(),
                "{expected_warn}: stale kaya-owned model_catalog_json must be removed"
            );

            // 2. 用户自有指针在 donor 失败时必须原样保留。
            let home_user = tempfile::tempdir().unwrap();
            let profile_path_user = config_path_for("codex", home_user.path()).unwrap();
            let user_ptr = home_user.path().join("custom-catalog.json");
            std::fs::write(
                &profile_path_user,
                format!(
                    "model_catalog_json = {}\n",
                    toml::Value::String(user_ptr.display().to_string())
                ),
            )
            .unwrap();
            let warnings_user = codex_apply_with(home_user.path(), &a, bin).unwrap();
            assert_eq!(warnings_user, vec![expected_warn.to_string()]);
            let profile_user = read_codex_profile(home_user.path());
            assert_eq!(
                profile_user
                    .get("model_catalog_json")
                    .and_then(|v| v.as_str()),
                Some(user_ptr.display().to_string().as_str()),
                "{expected_warn}: user-owned model_catalog_json must be preserved"
            );
        }
    }

    #[test]
    fn codex_apply_base_takeover_removes_stale_kaya_owned_pointer_when_profile_has_none() {
        // 1. base 遗留 kaya 自有指针、profile 无指针 → takeover 必须清理陈旧指针。
        let home = tempfile::tempdir().unwrap();
        seed_codex_base_config(home.path());
        let base_path = home.path().join("config.toml");
        let mut base_table = read_toml_table(&base_path).unwrap();
        let stale_kaya_ptr = home.path().join(CODEX_CATALOG_FILE);
        base_table.insert(
            "model_catalog_json".into(),
            stale_kaya_ptr.display().to_string().into(),
        );
        std::fs::write(&base_path, toml::to_string_pretty(&base_table).unwrap()).unwrap();

        let mut a = args("http://127.0.0.1:4567", "kayagw_codex_test", "kaya/b1");
        a.codex_base_takeover = true;
        let warnings = codex_apply_with(home.path(), &a, None).unwrap();
        assert_eq!(
            warnings,
            vec!["agent_model_catalog_warning:no_binary".to_string()]
        );
        let base_after = read_codex_base(home.path());
        assert!(
            base_after.get("model_catalog_json").is_none(),
            "stale kaya-owned model_catalog_json in base must be removed when profile has none"
        );

        // 2. base 带有用户自有指针、profile 无指针 → takeover 保留用户自有指针不动。
        let home_user = tempfile::tempdir().unwrap();
        seed_codex_base_config(home_user.path());
        let base_user_path = home_user.path().join("config.toml");
        let mut base_user_table = read_toml_table(&base_user_path).unwrap();
        let custom_ptr = home_user.path().join("my-custom-catalog.json");
        base_user_table.insert(
            "model_catalog_json".into(),
            custom_ptr.display().to_string().into(),
        );
        std::fs::write(
            &base_user_path,
            toml::to_string_pretty(&base_user_table).unwrap(),
        )
        .unwrap();

        let warnings_user = codex_apply_with(home_user.path(), &a, None).unwrap();
        assert_eq!(
            warnings_user,
            vec!["agent_model_catalog_warning:no_binary".to_string()]
        );
        let base_user_after = read_codex_base(home_user.path());
        assert_eq!(
            base_user_after
                .get("model_catalog_json")
                .and_then(|v| v.as_str()),
            Some(custom_ptr.display().to_string().as_str()),
            "user-owned model_catalog_json in base must remain untouched"
        );
    }
}
