//! Agent 模型绑定同步(2026-09-10 agent 绑定 spec §3.2 / §3.3 / §4.2)。
//!
//! ## 为什么存在
//!
//! 统一模型库(Agents 面板与 Settings「我的模型」的同源数据)与四个编程
//! agent 自己的配置文件之间原本是**单向、一次性快照**关系:全 app 只有
//! AgentsPanel 的「使用」按钮写一次 agent 配置文件,库侧的增 / 改 / 删
//! 从不回到 agent。用户实测的两个后果:
//!
//! - **只改 API Key 不生效** —— 「使用中」靠 (base_url, model) 值匹配判定
//!   (不比 key),改 key 后值没变 → 仍显示使用中 → 按钮 `disabled` →
//!   新 key 没有任何路径进 agent 配置文件;
//! - **删掉条目后 agent 还在用** —— 库里的条目(v2 起:provider /
//!   模型)没了,agent 配置里的 base_url / model / 明文 key 原样留着,UI
//!   却显示「没在用」。
//!
//! ## 关系的方向:库是事实源,agent 配置文件是投影
//!
//! - `bindings`(库文件顶层 map:v1 时代 `agent_id → entry_id`,2026-10-16
//!   Task 8 起 `agent_id → {provider_id, model_id}`)是「谁在用哪条」的
//!   显式记录 —— 面板的「使用中」由它判定,不再靠值猜;
//! - [`adopt_bindings`] 给升级用户做一次身份登记(spec §3.2):此前用
//!   「使用」配过但库里没有绑定记录,靠「配置文件当前端点 + 明文 key 与
//!   唯一一条可解析 (provider, model) 逐字相等」认领(2026-10-12 起同端点
//!   provider 靠 key
//!   区分,见 `match_config`;key 不可得 / 读不出时退回只比端点的旧行为);
//!   0 条(用户自己配的 / 已改)或 ≥2 条(歧义)都不认;
//! - [`sync_agents`] 在库变更后把差异收敛进 agent 配置文件(spec §3.3):
//!   逐项(端点 + key)比对,**全同一个字都不写盘**(否则每次改库都要重写
//!   四个文件、刷出一堆 .bak);有差异才 apply;绑定目标不可解析(provider
//!   被删 / 绑定模型被摘掉或停用 / 协议端点被摘掉)则 un-apply 并清掉绑定。
//!
//! ## 已记录的边界(不做)
//!
//! - **不恢复 apply 之前的用户旧值** —— 那些值在 apply 时已被 kaya 覆写,
//!   任何地方都查不到,无法还原。un-apply 的语义是「移除 kaya 托管的部分,
//!   让 agent 回到自己的默认行为」(`agent_config::unapply_config`),不是
//!   回到用户原来的第三方 provider。
//! - 启动 / 打开面板**也会**收敛(`model_library_list` 与 upsert / delete
//!   走同一条编排,spec §4.3),但收敛逐项比对(端点值 + key 存在性)、
//!   **值全同一个字都不写盘** —— 只有「绑定仍在而 agent 配置被外部改过」
//!   这类确需纠正的状态才会写 agent 配置,没有例行重写(spec §2 的「启动
//!   不改写 agent 配置文件」按这个口径成立)。
//! - **无绑定的 agent 一律不碰**:用户自己配的模型 / 自己的 provider 不受
//!   kaya 影响。
//!
//! 失败语义(2026-09-10 评审 M1 起改为**逐 agent best-effort**):单个 agent
//! 读 / 写配置或 keychain 失败 → 只记一条带 agent id 的失败结果
//! ([`SyncAction::Failed`]),**其余 agent 照常处理**,绑定也不因失败被清掉
//! (下次运行自然重试)。早先是 `?` 逐条早退:一个损坏的 claude 配置会让
//! 另外三个 agent 全部不同步,连已做的绑定清理一起丢。
//! 调用方(`model_library` 的编排层)把这批结果逐条记 app_log、不阻断命令
//! —— 与「迁移失败不阻塞」同一策略。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use kaya_core::agents::config::{config_path_for, read_json_object, read_toml_table};
use serde_json::{Map, Value};

use crate::agent_config::{
    self, current_api_key, current_plaintext_api_key, get_status, unapply_config,
    ModelConfigApplyArgs, ModelConfigStatus, TakeoverEntries, CLAUDE_PICKER_ROW_NOTE,
    CODEX_PROVIDER_ID, KIMI_PROVIDER_NAME, OPENCODE_PROVIDER_ID, SUPPORTED_AGENT_IDS,
};
#[cfg(test)]
use crate::model_library::{api_key_name, set_binding};
use crate::model_library::{
    bindings_detail_of, bindings_of, clear_binding, model_protocol_covers, provider_auth_kind,
    provider_model_alias, set_binding_v2, set_via_gateway, Binding, KeyStore, ModelProvider,
    ProviderEndpointV2, ProviderModel,
};

/// codex 的 home 语义是配置目录**本身**($CODEX_HOME 或 `~/.codex`)。
const CODEX_DIR: &str = ".codex";
/// codex 官方 base 配置文件名 —— 旧布局(2026-09-09 前 kaya 直接写顶层)的
/// kaya 标记落在这里(B1 的第二种形态)。
const CODEX_BASE_CONFIG_FILE: &str = kaya_core::agents::config::CODEX_BASE_CONFIG_FILE;
/// codex 模型 catalog 生成物文件名(marker 第三面判定用,与
/// `agent_config::CODEX_CATALOG_FILE` 同值;kaya-core 未导出,壳层各自声明)。
const CODEX_CATALOG_FILE: &str = "kaya-model-catalog.json";

// ---------------------------------------------------------------------------
// 协议 / 端点解析(§3.4,与前端 src/lib/agents.ts 一一对应)
// ---------------------------------------------------------------------------

/// agent → 协议。未知 agent 回 `None`(UI 据此禁用「使用」)。
pub fn protocol_for(agent_id: &str) -> Option<&'static str> {
    Some(match projection_protocol_for(agent_id)? {
        ProjectionProtocol::Anthropic => "anthropic",
        ProjectionProtocol::OpenAiChat | ProjectionProtocol::OpenAiResponses => "openai",
        ProjectionProtocol::BuiltinChat => return None,
    })
}

/// 协议专属端点(v2):**anthropic 只认 `provider.anthropic`,不回退** ——
/// Messages API 与 chat-completions 协议不通,拿 chat 端点去配 claude 只会
/// 404。端点不再携带 model(模型 id 从绑定取);可用性 = enabled 且
/// base_url 非空(2026-09-18 E53/E52b:停用视同缺席)。
pub fn endpoint_for<'a>(
    provider: &'a ModelProvider,
    agent_id: &str,
) -> Option<&'a ProviderEndpointV2> {
    match protocol_for(agent_id)? {
        "anthropic" => usable_v2(provider.anthropic.as_ref()),
        _ => usable_v2(provider.openai.as_ref()),
    }
}

// codex 的可绑定性自 2026-11-21(Responses→Chat)起按**精确切片可服务**
// 判定(`bound_slice_servable`,"codex" → OpenAiResponses;Chat-only 经适配
// 可服务),不再有 provider 级 wire 声明门;sync 不看绑定门(存量绑定
// 不被中断,红线测试 `sync_does_not_gate_codex_on_wire_declaration`)。

/// 实际参与同步 / 登记的端点解析结果(v2):**model 不再来自端点,来自
/// 绑定**(`Binding::model_id`)。本结果用于端点可用性判定;网关路由使用
/// `expand_catalog_rows` 的协议切片,保留对应端点、认证和适配器。
pub(crate) struct ResolvedEndpoint {
    pub base_url: String,
}

/// `endpoint_for` + **openai 协议的 chat 回退**(前端 `resolveEndpoint` 同款
/// 语义:`provider.openai` 缺失 / 停用时用 `provider.chat` —— chat 端点本身
/// 就是 OpenAI 兼容 chat-completions 语义,回退的 wire 恒为 "chat")。
/// base_url trim 后为空 → `None`。
///
/// codex 的原生 Responses 切片停用、chat 启用时仍保留绑定,实际网关
/// 路由使用 Responses→Chat 适配切片,不把 Chat 端点当原生 Responses。
pub(crate) fn resolved_endpoint(
    provider: &ModelProvider,
    agent_id: &str,
) -> Option<ResolvedEndpoint> {
    if let Some(ep) = endpoint_for(provider, agent_id) {
        return Some(ResolvedEndpoint {
            base_url: ep.base_url.clone(),
        });
    }
    if protocol_for(agent_id) != Some("openai") {
        return None;
    }
    let chat = provider
        .chat
        .as_ref()
        .filter(|c| c.enabled && !c.base_url.trim().is_empty())?;
    Some(ResolvedEndpoint {
        base_url: chat.base_url.clone(),
    })
}

/// 绑定目标解析(Task 8,v2 全链的单一入口):绑定 → (provider, model)。
/// 返回 `None` = 绑定不可收敛(调用方按各自的悬空 / 跳过语义处理):
/// - 新形状:provider 不在库、绑定的 model 不在 provider.models 里
///   (**模型级悬空**,2026-10-16 review 移交 b:upsert 摘掉绑定模型必须
///   能被认出)、模型被停用、模型 protocols 不覆盖该 agent 协议;
/// - legacy 载体(`m_` id,无 model_id):provider 按 `legacy_entry_id`
///   匹配,模型 = 该 agent 协议的唯一启用服务模型(迁移没能改写绑定的
///   残留场景;0 个 = 该协议无模型可收敛,≥2 个 = 歧义 fail-closed);
/// - 两种形状共通的最后一闸:该 agent 的协议端点可解析(含 openai 族的
///   chat 回退;停用切片视同缺席)。
pub(crate) fn resolve_binding_target<'a>(
    binding: &Binding,
    agent_id: &str,
    providers: &'a [ModelProvider],
) -> Option<(&'a ModelProvider, &'a ProviderModel)> {
    let protocol = protocol_for(agent_id)?;
    let (provider, model) = if binding.legacy {
        let provider = providers
            .iter()
            .find(|p| p.legacy_entry_id.as_deref() == Some(binding.provider_id.as_str()))?;
        let mut serving = provider
            .models
            .iter()
            .filter(|m| m.enabled && model_protocol_covers(m, protocol));
        let model = serving.next()?;
        if serving.next().is_some() {
            return None; // 歧义 fail-closed(认错比不认更糟)
        }
        (provider, model)
    } else {
        let provider = providers.iter().find(|p| p.id == binding.provider_id)?;
        let model_id = binding.model_id.as_deref()?;
        let model = provider
            .models
            .iter()
            .find(|m| m.id == model_id && m.enabled && model_protocol_covers(m, protocol))?;
        (provider, model)
    };
    resolved_endpoint(provider, agent_id)?;
    Some((provider, model))
}

/// 编程 agent 侧的模型显示名(2026-10-15;2026-10-16 Task 8 换
/// provider+model):「provider 名 (模型 id)」—— provider 名是用户面向
/// 供应商/preset 起的自由文本(如 "Deepseek"),单独上屏(claude picker 行 /
/// tier `_NAME` / codex catalog 行)会和模型字段语义混淆;补上模型 id 既
/// 保留可读名又指明实际模型。name 空 → model;model 缺或与 name 相同
/// (忽略大小写)→ 只用 name。
pub(crate) fn provider_model_display(provider: &ModelProvider, model_id: &str) -> String {
    let name = provider.name.trim();
    let model = model_id.trim();
    if name.is_empty() {
        return if model.is_empty() {
            provider.name.clone()
        } else {
            model.to_string()
        };
    }
    if model.is_empty() || model.eq_ignore_ascii_case(name) {
        return name.to_string();
    }
    format!("{name} ({model})")
}

// ---------------------------------------------------------------------------
// 全量目录投影(2026-10-19 全量模型目录 Task 8;spec §6)
// ---------------------------------------------------------------------------

/// agent 的**精确**入站协议(spec §5.2 的三切片口径):`protocol_for` 的
/// "anthropic" / "openai" 二值分不出 codex 的 Responses 入站(与
/// kimi-code / opencode 同为 "openai"),而「provider 在本协议有没有切片」
/// 必须按 Anthropic / OpenAI Chat / OpenAI Responses 三值判定 —— chat 入站
/// 的 provider 只有经 Responses→Chat 适配才能服务 codex,responses-only 的
/// provider 反过来不服务 chat 入站。切片展开的统一事实源是
/// `gateway_protocol_slice`(2026-11-21 Responses→Chat):投影与网关装配
/// 共用同一份判定,改切片规则只改它一处。
type ProjectionProtocol = kaya_core::gateway::pipeline::Protocol;

/// agent → 精确入站协议的唯一映射,供绑定、投影与网关装配共用。
pub(crate) fn projection_protocol_for(agent_id: &str) -> Option<ProjectionProtocol> {
    match agent_id {
        "claude-code" => Some(ProjectionProtocol::Anthropic),
        "codex" => Some(ProjectionProtocol::OpenAiResponses),
        "kimi-code" | "opencode" => Some(ProjectionProtocol::OpenAiChat),
        _ => None,
    }
}

/// (provider, model) 对目标协议的可服务形态。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SliceKind {
    /// 目标协议有原生切片(直达)。
    Native,
    /// 目标协议无原生切片,但有 OpenAiChat 切片可经 Responses→Chat 适配
    /// (仅 codex;`expand_catalog_rows` 的合成切片同口径)。
    Adapted,
}

/// (provider, model) 在目标协议的**实际切片**(2026-11-21 Responses→Chat:
/// 网关装配 / 绑定校验 / 实例配置复验共用的单一选路事实源)。
/// `base_url` = 该协议实际出站的端点;`adapter` = 需要的入站适配形态。
/// 只读模型启用与协议覆盖、端点可用性及目录**显式**声明的上游 flavor,
/// 零 I/O、不读凭据。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct GatewayProtocolSlice<'a> {
    pub base_url: &'a str,
    pub adapter: Option<AdapterKind>,
}

/// provider 内 Chat 端点优先级(2026-11-21 Responses→Chat):openai 切片
/// wire 非 `responses`(chat / both / 未知按 chat 归一)时优先
/// `openai.base_url`;否则回退 `provider.chat`(启用且非空)。
/// None = 无可用 Chat 切片。
pub(crate) fn gateway_chat_base_url(provider: &ModelProvider) -> Option<&str> {
    let openai = usable_v2(provider.openai.as_ref());
    if let Some(ep) = openai.filter(|ep| ep.wire.trim() != "responses") {
        return Some(ep.base_url.as_str());
    }
    provider
        .chat
        .as_ref()
        .filter(|c| c.enabled && !c.base_url.trim().is_empty())
        .map(|c| c.base_url.as_str())
}

/// 2026-11-21 Responses→Chat 行为契约(网关装配 / 绑定校验 / 实例配置
/// 复验的**唯一**选路事实源,`expand_catalog_rows` / `slice_kind` /
/// `bound_slice_servable` 全部经这里,不再存第二份口径):
///
/// ```text
/// has_native_responses = usable_openai && wire in [responses, both]
/// chat_base = usable_openai && wire != responses ? openai.base_url
///                                                  : usable_chat.base_url
/// Anthropic -> anthropic URL(ChatGPT flavor: AnthropicToResponses)
/// OpenAiChat -> chat_base(ChatGPT flavor: ChatToResponses)
/// OpenAiResponses on ChatGPT -> native(never ResponsesToChat)
/// OpenAiResponses on other providers ->
///   if responses_via_chat: chat_base + ResponsesToChat(or no slice)
///   else: native when present, otherwise chat_base + ResponsesToChat
/// Every branch is guarded by model.enabled and protocol coverage.
/// ```
///
/// 显式 `responses_via_chat=true` 只改**该模型行**的入站 Responses 切片:
/// 即使原生 Responses 端点在,也复用 Chat 切片经 ResponsesToChat 适配;
/// 无可用 Chat 切片时**没有切片**(手改库的非法组合不得偷偷回原生)。
/// ChatGPT 订阅的固定契约恒走原生 Responses(写盘漏斗已复位偏好键),
/// 本函数对未规范化的 ChatGPT fixture 也不走新方向。
pub(crate) fn gateway_protocol_slice<'a>(
    provider: &'a ModelProvider,
    model: &ProviderModel,
    protocol: ProjectionProtocol,
) -> Option<GatewayProtocolSlice<'a>> {
    if !model.enabled {
        return None;
    }
    let openai = usable_v2(provider.openai.as_ref());
    let openai_wire = openai.map(|ep| ep.wire.trim());
    let native_responses = matches!(openai_wire, Some("responses") | Some("both"));
    let chat_base = gateway_chat_base_url(provider);
    let chatgpt = crate::model_library::provider_is_chatgpt_flavor(provider);
    match protocol {
        ProjectionProtocol::Anthropic => {
            if !model_protocol_covers(model, "anthropic") {
                return None;
            }
            let ep = usable_v2(provider.anthropic.as_ref())?;
            Some(GatewayProtocolSlice {
                base_url: ep.base_url.as_str(),
                adapter: chatgpt.then_some(AdapterKind::AnthropicToResponses),
            })
        }
        ProjectionProtocol::OpenAiChat => {
            if !model_protocol_covers(model, "openai") {
                return None;
            }
            Some(GatewayProtocolSlice {
                base_url: chat_base?,
                adapter: chatgpt.then_some(AdapterKind::ChatToResponses),
            })
        }
        ProjectionProtocol::OpenAiResponses => {
            if !model_protocol_covers(model, "openai") {
                return None;
            }
            if chatgpt {
                // ChatGPT 固定契约:入站 Responses 只认原生切片,
                // **绝不** ResponsesToChat(未规范化 fixture 偏好键无效)。
                if native_responses {
                    return Some(GatewayProtocolSlice {
                        base_url: openai?.base_url.as_str(),
                        adapter: None,
                    });
                }
                return None;
            }
            if model.responses_via_chat {
                // 显式偏好:复用 Chat 切片适配;无 Chat 切片 → 没有切片
                // (不得偷偷回原生 Responses)。
                return Some(GatewayProtocolSlice {
                    base_url: chat_base?,
                    adapter: Some(AdapterKind::ResponsesToChat),
                });
            }
            if native_responses {
                return Some(GatewayProtocolSlice {
                    base_url: openai?.base_url.as_str(),
                    adapter: None,
                });
            }
            // 自动行为:无原生但有可用 Chat → 适配(缺省 / false 的既有形态)。
            Some(GatewayProtocolSlice {
                base_url: chat_base?,
                adapter: Some(AdapterKind::ResponsesToChat),
            })
        }
        ProjectionProtocol::BuiltinChat => None,
    }
}

/// (provider, model) 在目标协议的切片判定(以 [`gateway_protocol_slice`]
/// 为唯一事实源;`expand_catalog_rows` 装配同口径):`adapter =
/// ResponsesToChat` → `Adapted`,其余(原生 / ChatGPT 反向适配) →
/// `Native`。模型 protocols 不覆盖 / 切片缺席 / 模型停用 → `None`。
fn slice_kind(
    provider: &ModelProvider,
    model: &ProviderModel,
    protocol: ProjectionProtocol,
) -> Option<SliceKind> {
    let slice = gateway_protocol_slice(provider, model, protocol)?;
    match slice.adapter {
        Some(AdapterKind::ResponsesToChat) => Some(SliceKind::Adapted),
        _ => Some(SliceKind::Native),
    }
}

/// 绑定行在 agent **精确协议**下的可服务判定(2026-10-19 全量目录 Task 9;
/// review round 1 收口):`project_catalog_rows` 的候选闸 —— 停用 / 协议不覆盖
/// / 切片缺席按同一套 `slice_kind` 规则判,**单一入口**,与投影不存第二份
/// 口径。`None` = 该绑定模型不可服务(例:kimi/opencode 绑在只有 `responses`
/// wire 的 provider 上;codex 的 Chat 适配算可服务)。
///
/// 网关形态的成立前提用本判定(`expected_form`),**不是**「投影是否为空」——
/// 别的 provider 有现成候选不能救活一条不可服务的绑定(否则会写下一个
/// 网关必然 400 的死别名)。
pub(crate) fn bound_slice_servable(
    provider: &ModelProvider,
    model: &ProviderModel,
    agent_id: &str,
) -> bool {
    model.enabled
        && projection_protocol_for(agent_id)
            .and_then(|protocol| slice_kind(provider, model, protocol))
            .is_some()
}

/// 适配形态的 wire 串(单一来源 = `gateway_tauri::ADAPTER_RESPONSES_TO_CHAT`;
/// 新增适配形态时只改那一处)。
use crate::gateway_tauri::ADAPTER_RESPONSES_TO_CHAT;
use kaya_core::gateway::state::AdapterKind;

/// 全量目录投影行(spec §6):写进 agent picker / catalog 的一行。
/// context_window / max_output_tokens 按模型元数据如实透传(无元数据 =
/// None);per-agent 的缺省回退由各 agent 的写入路径自理(消费方 =
/// `ModelConfigApplyArgs.catalog_models`,Task 9 起接线)。
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct CatalogProjectionRow {
    /// `kaya/<别名段>`(模型级 slug → `legacy_entry_id` → provider_id 的
    /// 回退链,`provider_model_alias` 单源)。
    pub alias: String,
    /// 精确上游模型 ID，用于匹配用户显式指定的 Claude 快模型。
    #[serde(default)]
    pub upstream_model: String,
    /// ChatGPT 原生 Codex 切片可按精确 ID 使用本机 CLI 的模板。
    #[serde(default)]
    pub codex_native: bool,
    /// Codex 默认使用 context_window，本字段只在官方另有覆盖上限时提供。
    #[serde(default)]
    pub codex_max_context_window: Option<u64>,
    /// 「Provider (model)」显示名(`provider_model_display`)。
    pub display: String,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    /// 三态 vision 收敛成的**朴素**布尔(只有显式 "off" 算否)。**不要**拿它
    /// 判能力:agent 投影 / 网关目录 / Composer 一律走
    /// `vision_effective` / `vision_effective_with_catalog`(显式 on/off →
    /// 目录模态 → LiteLLM → false)。本字段缺省为 true(未知算支持),与
    /// 有效链的 fail-safe 相反,历史上只在旧消费方用过。
    pub vision: bool,
    /// `Some("responses_to_chat")` = 该行服务 Responses 入站但走 Chat 上游
    /// 适配(codex);原生切片 / 非 Responses 协议 → `None`。
    pub adapter: Option<String>,
    /// 0 = 绑定 provider 的候选 / 1 = 其它 provider 的同协议候选 /
    /// 2 = codex 的 Chat-only 适配候选(spec §6 的写入顺序)。
    pub priority: u8,
    /// 模型级展示名(`ProviderModel.display_name`,2026-10-20 批次一);
    /// None → 消费方回落 `display`。
    pub display_name: Option<String>,
    /// kimi-code 能力词表(2026-10-20 批次一,spec §3.1):恒含 tool_use;
    /// vision 有效 on 追加 image_in;其余 `ProviderModel.capabilities` 显式声明并入。
    /// 非 kimi 消费方忽略。
    pub capabilities: Vec<String>,
    /// vision 三态的有效布尔(auto 查目录模态 → LiteLLM;codex catalog 覆写用)。
    pub vision_effective: bool,
    /// 有效思考档位集合(2026-10-24):显式声明 → 目录蒸馏
    /// (`reasoning_options`),空表 = 未知。kimi 写 `support_efforts`,
    /// claude 按它决定 `_SUPPORTED_CAPABILITIES` 里的 xhigh/max 项。
    pub thinking_efforts: Vec<String>,
    /// 默认思考档位(用户显式声明且落在档位集合内才 Some);
    /// kimi `default_effort` / codex `model_reasoning_effort` /
    /// opencode `options.reasoningEffort` 与 variants / claude `effortLevel` 消费。
    /// claude 的 `max` 不持久投影,以免用最高优先级环境变量锁住会话选择。
    pub thinking_default: Option<String>,
}

/// kimi-code 能力词表派生(spec §3.1):恒含 tool_use(kaya/<slug> 前缀检测
/// 恒 miss,不声明即失去工具调用);vision 有效 on 追加 image_in;思考能力
/// (显式声明 ∪ 目录 reasoning 蒸馏,`model_supports_thinking` 单一推导,
/// 2026-10-22)追加 thinking;其余模型级显式声明并入(去重,词表已在 upsert
/// 校验锁死)。image_in 例外:只由有效视觉派生,显式声明可能是陈旧投影。
///
/// `catalog` = 该 provider 已解析的目录条目(2026-10-22 review S1-2:
/// 目录反查是 provider 级的重活,调用方解析一次传下来 —— 逐模型再反查
/// 会把「单次约 200-400 次 URL 解析」放大一个数量级)。
fn projection_capabilities(
    model: &ProviderModel,
    catalog: Option<&'static kaya_core::catalog::CatalogProvider>,
) -> Vec<String> {
    let mut caps = vec!["tool_use".to_string()];
    if crate::litellm_vision::vision_effective_with_catalog(
        model.vision.as_deref(),
        &model.id,
        catalog,
    ) && !caps.iter().any(|c| c == "image_in")
    {
        caps.push("image_in".to_string());
    }
    // 思考能力(2026-10-22):显式声明 ∪ 目录 reasoning 蒸馏 —— kimi 只对
    // 声明了 thinking 的模型开思考档;不写进条目,思考模型在 kimi 里永远
    // 没有 Thinking Effort 档位(状态栏也不会显示 thinking: <level>)。
    if crate::model_library::model_supports_thinking_with_catalog(model, catalog)
        && !caps.iter().any(|c| c == "thinking")
    {
        caps.push("thinking".to_string());
    }
    for c in &crate::model_library::capabilities_without_thinking(model) {
        if c != "image_in" && !caps.contains(c) {
            caps.push(c.clone());
        }
    }
    caps
}

/// 思考档位投影(2026-10-24):有效档位集合 + **落在集合内的**默认档。
///
/// 默认档取模型库的显式声明(写盘漏斗已校验它属于显式集合);有效集合
/// 可能来自目录兜底(此时显式集合为空 ⇒ 默认档必然 None),两者不一致
/// 时宁可不下发默认档,也不写一个模型不认的档位(agent 侧会报错 / 回退)。
fn projection_thinking(
    model: &ProviderModel,
    catalog: Option<&'static kaya_core::catalog::CatalogProvider>,
) -> (Vec<String>, Option<String>) {
    let efforts = crate::model_library::effective_thinking_efforts_with_catalog(model, catalog);
    let default = model
        .thinking_default
        .clone()
        .filter(|d| efforts.iter().any(|e| e == d));
    (efforts, default)
}

/// 分桶排序用的中间行(排序键 provider_name / model_id 不进对外行结构)。
struct ProjectionCandidate {
    priority: u8,
    is_bound_model: bool,
    provider_name: String,
    model_id: String,
    row: CatalogProjectionRow,
}

/// 全量候选投影(spec §6):库内**全部**满足条件的 (provider, model) 各一
/// 行,按「绑定 provider → 同协议 → 适配」分桶、绑定模型永远第一。
///
/// 候选条件(四条同时成立):`model.enabled`;模型 protocols 覆盖本 agent
/// 协议;provider 在本 agent 的**精确协议**有可用切片(codex 额外接受
/// chat 切片经适配);provider 在 [`CredentialGate::verified`] 内。凭据闸
/// 由调用方装配(网关运行时的每 provider 凭据判定 / 网关未运行时的绑定
/// provider 单点判定)—— 凭据本体绝不进本函数,本函数零 I/O。
///
/// `only_bound_model = true` → 只保留绑定模型一行(不合格则为空)。网关形态
/// 是否成立由调用方按**绑定行可服务性**判([`bound_slice_servable`]),不看
/// 本函数产物是否为空(review round 1:别的 provider 有候选救不活不可服务
/// 的绑定)。排序:
/// `(priority, 绑定模型优先, provider_name, model_id)`;绑定 provider 的
/// 候选(含经适配的)一律 priority 0,绑定模型不因适配降级。
/// 投影排除原因(2026-10-20 批次一 Task 5,spec §5.1):wire 序列化
/// snake_case。模型被某条件排除时记一条;前端 Agents 详情页「模型网关」
/// 卡警示行按 reason 聚合展示。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionExclusionReason {
    /// 凭据未就绪(provider 未在 `credential_ready` 集合中:无 key /
    /// oauth 未登录或已过期)。本批次起与 `gateway_tauri::credential_ready_of`
    /// 同源(本地端点免 key 仍视作就绪)。
    CredentialNotReady,
    /// provider 在该 agent 协议族下没有任何可用切片
    /// (`slice_kind(...) == None`,端点缺失或被停用)。
    NoProtocolSlice,
    /// provider 有可用切片,但模型 `protocols` 显式不覆盖该 agent 协议。
    ProtocolNotCovered,
    /// 模型被停用(`model.enabled == false`)。
    ModelDisabled,
}

/// 单条排除记录(provider × model × reason)。模型 id 属配置元数据,可
/// 携带(wire 上允许);零 key、零端点值。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProjectionExclusion {
    pub provider_id: String,
    pub provider_name: String,
    pub model_id: String,
    pub reason: ProjectionExclusionReason,
}

/// 全量投影的诊断汇总(2026-10-20 批次一 Task 5,spec §5.2):`included`
/// 是进入候选的行数(与 `project_catalog_rows` 返回长度一致),`excluded`
/// 是被四条件任意一条丢掉的 (provider, model) 与原因。`only_bound_model`
/// 跳过不属于「排除」(调用方主动收窄),不进 excluded。
///
/// `authoritative`(2026-10-21 批次一 final fix wave · review I1):本次
/// 诊断的**凭据判定是否权威**。false = 凭据状态**未知**(网关未运行 /
/// 快照不可用)—— 此时诊断**不做任何凭据相关断言**(不记
/// `CredentialNotReady`),`included` / `excluded` 只覆盖「真的查过」的
/// 那一部分。消费方据此**不得**把「未记排除」读成「已接入」。
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ProjectionDiag {
    pub included: usize,
    /// 实际入选模型的供应商计数;不可用全局 included 推断某一供应商接入。
    pub included_by_provider: BTreeMap<String, usize>,
    pub excluded: Vec<ProjectionExclusion>,
    /// 凭据判定是否权威(见上)。默认 false(fail-safe:不宣称真相)。
    pub authoritative: bool,
}

/// 凭据闸(2026-10-21 批次一 final fix wave · review I1):投影的凭据前提
/// 分**两个维度**,必须分开 —— 混为一谈会让 UI 在「网关没开」(默认形态)
/// 下断言「凭据未就绪」这种从未被检查过的事实。
///
/// - **准入**(`verified`):哪些 provider 的凭据**已被核验就绪**。行只
///   放行这些 provider(保守:未核验的一行不写进 agent 配置)。
/// - **权威性**(`authoritative`):该判定是否**覆盖库内全部 provider**
///   (网关在跑时成立)。false = 凭据状态**未知** —— 诊断不做凭据断言,
///   否则「没查过」会被说成「没有凭据」。
pub(crate) struct CredentialGate<'a> {
    /// 已核验「凭据就绪」的 provider id 集合(行准入白名单)。
    pub verified: &'a HashSet<String>,
    /// 判定是否权威(完整覆盖库内 provider)。
    pub authoritative: bool,
}

impl<'a> CredentialGate<'a> {
    /// 权威闸(网关在跑:集合覆盖库内全部 provider)。
    pub(crate) fn authoritative(verified: &'a HashSet<String>) -> Self {
        Self {
            verified,
            authoritative: true,
        }
    }

    /// 不可信闸(网关未运行 / 快照不可用):只放行**已核验**的 provider,
    /// 且不产出任何凭据相关断言。
    pub(crate) fn unknown(verified: &'a HashSet<String>) -> Self {
        Self {
            verified,
            authoritative: false,
        }
    }
}

/// 全量候选投影(spec §6):库内**全部**满足条件的 (provider, model) 各一
/// 行,按「绑定 provider → 同协议 → 适配」分桶、绑定模型永远第一。
///
/// 候选条件(四条同时成立):`model.enabled`;模型 protocols 覆盖本 agent
/// 协议;provider 在本 agent 的**精确协议**有可用切片(codex 额外接受
/// chat 切片经适配);provider 在 [`CredentialGate::verified`] 内。凭据闸
/// 由调用方装配(网关运行时的每 provider 凭据判定 / 网关未运行时的绑定
/// provider 单点判定)—— 凭据本体绝不进本函数,本函数零 I/O。
///
/// `only_bound_model = true` → 只保留绑定模型一行(不合格则为空)。网关形态
/// 是否成立由调用方按**绑定行可服务性**判([`bound_slice_servable`]),不看
/// 本函数产物是否为空(review round 1:别的 provider 有候选救不活不可服务
/// 的绑定)。排序:
/// `(priority, 绑定模型优先, provider_name, model_id)`;绑定 provider 的
/// 候选(含经适配的)一律 priority 0,绑定模型不因适配降级。
///
/// 仅测试用(2026-10-21 final fix wave · M8):生产路径一律走
/// [`project_catalog_rows_with_diag`] —— 徽标复算路径(`is_drift_conflict`)
/// 也要**只算一次**投影(M8:同口径双算 + 只读路径写注册表 = 陷阱)。
#[cfg(test)]
pub(crate) fn project_catalog_rows(
    providers: &[ModelProvider],
    agent_id: &str,
    bound_provider_id: &str,
    bound_model_id: &str,
    gate: &CredentialGate<'_>,
    only_bound_model: bool,
) -> Vec<CatalogProjectionRow> {
    project_catalog_rows_with_diag(
        providers,
        agent_id,
        bound_provider_id,
        bound_model_id,
        gate,
        only_bound_model,
    )
    .0
}

/// 投影 + 诊断的**单一入口**(2026-10-21 批次一 final fix wave · I1/M8):
/// sync_agent / is_drift_conflict / 测试共用同一份装配逻辑 —— 凭据闸的
/// 「准入集合」与「权威性」在此一次性分开,杜绝两处口径漂移。
///
/// `credential_ready` = 网关快照的凭据就绪集合:
/// - `Some(set)`:权威判定(网关在跑,覆盖库内全部 provider)—— 集合外的
///   provider 记 `CredentialNotReady`(真的没凭据)。
/// - `None`:凭据状态**未知**(网关未运行 / 快照不可用)—— 诊断**不记**任何
///   凭据结论,`authoritative = false`(「没查过」≠「没有凭据」)。
///
/// `has_credential`:绑定 provider 刚经 `credential_inputs` 核验的凭据
/// (无论网关跑没跑都算「已核验就绪」—— 行准入保守,诊断不据此断言别的
/// provider 的凭据)。
fn project_for_agent(
    providers: &[ModelProvider],
    agent_id: &str,
    bound_provider_id: &str,
    bound_model_id: &str,
    credential_ready: &Option<HashSet<String>>,
    has_credential: bool,
    only_bound_model: bool,
) -> (Vec<CatalogProjectionRow>, ProjectionDiag) {
    let mut verified: HashSet<String> = credential_ready.clone().unwrap_or_default();
    if has_credential {
        verified.insert(bound_provider_id.to_string());
    }
    let authoritative = credential_ready.is_some();
    let gate = if authoritative {
        CredentialGate::authoritative(&verified)
    } else {
        CredentialGate::unknown(&verified)
    };
    project_catalog_rows_with_diag(
        providers,
        agent_id,
        bound_provider_id,
        bound_model_id,
        &gate,
        only_bound_model,
    )
}

/// 带诊断的投影(2026-10-20 批次一 Task 5,spec §5.1):与
/// [`project_catalog_rows`] 同一遍历产出(零额外 I/O),同步产出每条
/// (provider, model) 被排除的原因。四 reason 与四条件一一对应:
/// - `CredentialNotReady` ↔ `!gate.verified.contains(provider.id)` **且**
///   `gate.authoritative`(凭据状态未知时**不记** —— 见下)
/// - `ModelDisabled` ↔ `!model.enabled`
/// - `ProtocolNotCovered` ↔ 模型 `protocols` 不覆盖该 agent 协议
/// - `NoProtocolSlice` ↔ 模型 `protocols` 覆盖但 `slice_kind == None`
///   (provider 在该 agent 协议下没有任何可用切片)
/// `only_bound_model` 跳过不属于「排除」(调用方主动收窄),不进 excluded。
///
/// **凭据未就绪的断言纪律**(2026-10-21 final fix wave · review I1):
/// `gate.authoritative == false`(网关未运行 / 快照不可用)时凭据状态
/// **从未被检查** —— 此时既不记 `CredentialNotReady`,也不把这些
/// provider 的模型算进任何断言;诊断带 `authoritative: false` 上屏,
/// 消费方不得把「没记排除」读成「已接入」。
pub(crate) fn project_catalog_rows_with_diag(
    providers: &[ModelProvider],
    agent_id: &str,
    bound_provider_id: &str,
    bound_model_id: &str,
    gate: &CredentialGate<'_>,
    only_bound_model: bool,
) -> (Vec<CatalogProjectionRow>, ProjectionDiag) {
    let Some(protocol) = projection_protocol_for(agent_id) else {
        return (Vec::new(), ProjectionDiag::default());
    };
    let mut candidates: Vec<ProjectionCandidate> = Vec::new();
    let mut diag = ProjectionDiag {
        authoritative: gate.authoritative,
        ..ProjectionDiag::default()
    };
    for provider in providers {
        if !gate.verified.contains(&provider.id) {
            // 全 provider 的模型统一记为 CredentialNotReady(spec §5.1):
            // 凭据是 provider 级前提,任一模型都属于该 provider,逐模型
            // 重复登记只让 excluded 列表膨胀而无新信息。
            //
            // 但**只在凭据判定权威时**才记(review I1):网关未运行时凭据
            // 状态未知,记「凭据未就绪」等于断言一个从未被检查过的事实 ——
            // 用户会看到「MiniMax(凭据未就绪)」而他的 key 明明在库里。
            if gate.authoritative {
                for model in &provider.models {
                    diag.excluded.push(ProjectionExclusion {
                        provider_id: provider.id.clone(),
                        provider_name: provider.name.clone(),
                        model_id: model.id.clone(),
                        reason: ProjectionExclusionReason::CredentialNotReady,
                    });
                }
            }
            continue;
        }
        // 2026-10-21 上下文窗口修复:库值优先,库里没填(None)的模型,
        // 投影时按目录回填窗口值(mergeMissing,仅内存,不回写库文件)——
        // **存量安装**(上版就配好的 provider)无需手动刷新即可让 agent
        // 配置(`max_context_size` 等)拿到正确窗口,经 `kimi_models_covers`
        // 五维比对一次性自愈重写。每个 provider 只反查一次目录条目。
        // max_output_tokens 同口径回填。旧盘的 0 与缺字段都表示未知。
        let catalog_entry = crate::model_discovery::catalog_provider_for(provider);
        for model in &provider.models {
            if !model.enabled {
                diag.excluded.push(ProjectionExclusion {
                    provider_id: provider.id.clone(),
                    provider_name: provider.name.clone(),
                    model_id: model.id.clone(),
                    reason: ProjectionExclusionReason::ModelDisabled,
                });
                continue;
            }
            let Some(kind) = slice_kind(provider, model, protocol) else {
                // 模型 protocols 与 slice_kind 的相对关系分两档:模型
                // protocols 未覆盖 → ProtocolNotCovered;已覆盖但
                // provider 在该协议下没切片 → NoProtocolSlice(spec §5.1)。
                if !model_protocol_covers(model, protocol_key(protocol)) {
                    diag.excluded.push(ProjectionExclusion {
                        provider_id: provider.id.clone(),
                        provider_name: provider.name.clone(),
                        model_id: model.id.clone(),
                        reason: ProjectionExclusionReason::ProtocolNotCovered,
                    });
                } else {
                    diag.excluded.push(ProjectionExclusion {
                        provider_id: provider.id.clone(),
                        provider_name: provider.name.clone(),
                        model_id: model.id.clone(),
                        reason: ProjectionExclusionReason::NoProtocolSlice,
                    });
                }
                continue;
            };
            let is_bound_model = provider.id == bound_provider_id && model.id == bound_model_id;
            if only_bound_model && !is_bound_model {
                // only_bound_model 是调用方主动收窄,不是「被排除」——
                // spec §5.1:不进 diag,避免 UI 把「想隐藏」误读为「失败」。
                continue;
            }
            let priority = if provider.id == bound_provider_id {
                0
            } else if kind == SliceKind::Native {
                1
            } else {
                2
            };
            *diag
                .included_by_provider
                .entry(provider.id.clone())
                .or_default() += 1;
            candidates.push(ProjectionCandidate {
                priority,
                is_bound_model,
                provider_name: provider.name.clone(),
                model_id: model.id.clone(),
                row: {
                    let (thinking_efforts, thinking_default) =
                        projection_thinking(model, catalog_entry);
                    let (context_window, max_output_tokens) =
                        crate::model_library::effective_token_limits(model, catalog_entry);
                    let codex_native = protocol == ProjectionProtocol::OpenAiResponses
                        && crate::model_library::provider_is_chatgpt_flavor(provider);
                    // Codex 官方分别公布 6.2 Astra / Sol 的默认窗口与 1M 覆盖上限。
                    let codex_max_context_window = (codex_native
                        && matches!(model.id.as_str(), "gpt-6.2-astra" | "gpt-6.2-sol"))
                    .then_some(1_000_000)
                    .map(|max| max.max(context_window.unwrap_or_default()));
                    CatalogProjectionRow {
                        alias: provider_model_alias(provider, model),
                        upstream_model: model.id.clone(),
                        codex_native,
                        codex_max_context_window,
                        display: provider_model_display(provider, &model.id),
                        context_window,
                        max_output_tokens,
                        vision: model.vision.as_deref() != Some("off"),
                        adapter: (kind == SliceKind::Adapted)
                            .then(|| ADAPTER_RESPONSES_TO_CHAT.to_string()),
                        priority,
                        display_name: model.display_name.clone(),
                        capabilities: projection_capabilities(model, catalog_entry),
                        vision_effective: crate::litellm_vision::vision_effective_with_catalog(
                            model.vision.as_deref(),
                            &model.id,
                            catalog_entry,
                        ),
                        thinking_efforts,
                        thinking_default,
                    }
                },
            });
        }
    }
    candidates.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| b.is_bound_model.cmp(&a.is_bound_model))
            .then_with(|| a.provider_name.cmp(&b.provider_name))
            .then_with(|| a.model_id.cmp(&b.model_id))
    });
    diag.included = candidates.len();
    (candidates.into_iter().map(|c| c.row).collect(), diag)
}

/// `ProjectionProtocol` ↔ `model_protocol_covers` 用的协议键(anthropic /
/// openai 二值;ProjectionProtocol::OpenAiChat 与 OpenAiResponses 在模型
/// 协议层都归 "openai"—— 与既有 `slice_kind` 同口径)。
fn protocol_key(protocol: ProjectionProtocol) -> &'static str {
    match protocol {
        ProjectionProtocol::Anthropic => "anthropic",
        ProjectionProtocol::OpenAiChat | ProjectionProtocol::OpenAiResponses => "openai",
        ProjectionProtocol::BuiltinChat => "builtin",
    }
}

// ---------------------------------------------------------------------------
// watcher 状态行模型兜底(2026-09-20)
// ---------------------------------------------------------------------------

/// AgentsSidebar 卡片状态行的模型段兜底:屏幕状态行解析不到模型时
/// (claude-code 默认不上屏;opencode 屏幕可解析,仅在状态行未渲染 /
/// 解析落空时受益),取该 agent **绑定模型的 id**(v2:绑定即
/// provider+model,`resolve_binding_target` 同口径:provider 在库、模型
/// 启用且覆盖协议、协议端点可解析 —— anthropic 不回退,openai 缺省回退
/// chat,停用切片视同缺席;legacy 载体按 `legacy_entry_id` 找 provider、
/// 取该协议唯一服务模型)。无绑定 / 读盘失败 / 绑定不可解析
/// → None(卡片不显示模型段,不报错 —— 展示层兜底语义)。
/// 调用侧(v2.3.5 review MAJOR-2):事件层与快照都在 parse 整体 None 时
/// 也走 finalize(见 interaction_watch_tauri 的 finalize_ui_status 调用
/// 约定),claude-code(无 ⏵⏵ 行)等屏幕解析不到的兜底不再被 parse 门
/// 挡住。
///
/// mtime 缓存:watcher 2s tick 的事件出口与 agent_status_snapshot 都会
/// 调,库文件未变不重复读盘解析;「使用」/ upsert / delete 改动库文件
/// 即失效重算。缓存键含路径:测试注入 tempdir HOME 时互不污染。
pub fn bound_model_display(agent_id: &str) -> Option<String> {
    let path = crate::model_library::store_path().ok()?;
    let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
    {
        let cache = BOUND_MODEL_CACHE.lock();
        if let Some((cpath, cmtime, map)) = &*cache {
            if *cpath == path && *cmtime == mtime {
                return map.get(agent_id).cloned().flatten();
            }
        }
    }
    let map = compute_bound_models(&path);
    let hit = map.get(agent_id).cloned().flatten();
    *BOUND_MODEL_CACHE.lock() = Some((path, mtime, map));
    hit
}

/// 全量重算 agent_id → 绑定模型显示名(读盘失败 / 库损坏 → 空表,
/// 与「读不到就不显示」的兜底语义一致,绝不把读错误上抛进 watcher 热路径)。
fn compute_bound_models(path: &Path) -> std::collections::HashMap<String, Option<String>> {
    let Ok(store) = crate::model_library::load_library(path) else {
        return std::collections::HashMap::new();
    };
    let providers = crate::model_library::providers_of(&store).unwrap_or_default();
    bindings_detail_of(&store)
        .into_iter()
        .map(|(agent, binding)| {
            let model =
                resolve_binding_target(&binding, &agent, &providers).map(|(_, m)| m.id.clone());
            (agent, model)
        })
        .collect()
}

pub fn coordination_model_catalog() -> kaya_core::coordination::capabilities::ModelCapabilityCatalog
{
    let Some(path) = crate::model_library::store_path().ok() else {
        return kaya_core::coordination::capabilities::ModelCapabilityCatalog::default();
    };
    coordination_model_catalog_from(&path)
}

pub(crate) fn coordination_model_catalog_from(
    path: &Path,
) -> kaya_core::coordination::capabilities::ModelCapabilityCatalog {
    let Ok(store) = crate::model_library::load_library(path) else {
        return Default::default();
    };
    coordination_model_catalog_from_store(&store).unwrap_or_default()
}

/// 正式能力许可固定使用引擎原HOME的真实库；读/格式/控制锁错误均不回退内存目录。
pub(crate) fn coordination_model_catalog_snapshot(
    engine: &kaya_core::coordination::engine::CoordinationEngine,
) -> Result<kaya_core::coordination::scheduling::ModelCatalogSnapshot, String> {
    let home = engine
        .configured_home()
        .ok_or_else(|| "model_catalog_unavailable".to_owned())?;
    let path = home.join(".kaya").join("model-library.json");
    crate::model_library::with_library_control_read(&path, |epoch, control| {
        let store = crate::model_library::load_library(&path)?;
        crate::model_library::providers_of_strict(&store)?;
        let catalog = coordination_model_catalog_from_store(&store)?;
        let ticket = epoch
            .ticket_shared(control)
            .map_err(|_| "model_catalog_unavailable".to_owned())?;
        Ok(kaya_core::coordination::scheduling::ModelCatalogSnapshot::new(catalog, ticket))
    })
}

fn coordination_model_catalog_from_store(
    store: &serde_json::Map<String, serde_json::Value>,
) -> Result<kaya_core::coordination::capabilities::ModelCapabilityCatalog, String> {
    let mut catalog = kaya_core::coordination::capabilities::ModelCapabilityCatalog::default();
    let providers = crate::model_library::providers_of(store)?;
    let clean = |value: &str| {
        let value =
            kaya_core::llm::scrub::scrub_text(value, kaya_core::llm::scrub::ScrubLevel::Strict)
                .text;
        (!value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control))
            .then_some(value)
    };
    for provider in &providers {
        for model in provider.models.iter().filter(|model| model.enabled) {
            let declared = model
                .capabilities
                .iter()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>();
            // 未声明的能力保持 unknown，不从“模型能绑给 coding agent”反推
            // tool_use；vision 只有显式 on/off 才是确定值。
            let tool_use = declared.contains("tool_use").then_some(true);
            let image_in = match model
                .vision
                .as_deref()
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("on") => Some(true),
                Some("off") => Some(false),
                _ if declared.contains("image_in") => Some(true),
                _ => None,
            };
            let thinking = match model.thinking {
                Some(value) => Some(value),
                None if declared.contains("thinking") || declared.contains("always_thinking") => {
                    Some(true)
                }
                None if !model.thinking_efforts.is_empty() => Some(true),
                None => None,
            };
            let mut aliases = std::collections::BTreeSet::new();
            for alias in [
                Some(model.id.clone()),
                Some(crate::model_library::provider_model_alias(provider, model)),
                Some(provider_model_display(provider, &model.id)),
                model.display_name.clone(),
                Some(format!("{}/{}", provider.name, model.id)),
                provider
                    .preset_id
                    .as_ref()
                    .map(|preset| format!("{preset}/{}", model.id)),
            ]
            .into_iter()
            .flatten()
            .filter_map(|alias| clean(&alias))
            {
                aliases.insert(alias);
            }
            catalog
                .models
                .push(kaya_core::coordination::capabilities::ModelCapability {
                    canonical_id: format!("{}:{}", provider.id, model.id),
                    aliases,
                    tool_use,
                    image_in,
                    thinking,
                });
        }
    }
    catalog
        .models
        .sort_by(|left, right| left.canonical_id.cmp(&right.canonical_id));
    Ok(catalog)
}

pub fn refresh_coordination_model_catalog(
    engine: &kaya_core::coordination::engine::CoordinationEngine,
) {
    engine.replace_model_catalog(coordination_model_catalog());
}

/// (路径, mtime, agent_id → model)缓存条目;mtime 取不到(文件缺失等)
/// 按 None 参与比较 —— 与「文件始终缺失」的连续调用兼容,不会每轮重读。
type BoundModelCacheEntry = (
    PathBuf,
    Option<std::time::SystemTime>,
    std::collections::HashMap<String, Option<String>>,
);
static BOUND_MODEL_CACHE: parking_lot::Mutex<Option<BoundModelCacheEntry>> =
    parking_lot::Mutex::new(None);

/// 库文件哨兵(2026-09-24,发版评审 I-1):watcher 主循环每轮据此检测
/// 模型库变更(bind / unbind / upsert / delete 都会改写库文件),变化时
/// 对注册表内「模型段来自绑定兜底」的条目重新 finalize 并重发
/// status_update 自愈。返回 (路径, mtime) 与 BOUND_MODEL_CACHE 同口径
/// (mtime 取不到按 None);store_path 解析失败返回 None —— 与
/// bound_model_display 的「读不到就当没有」同款边界,绝不上抛进 watcher
/// 热路径。注意:keychain 里 key 的增删不改库文件 mtime(既有边界)。
pub fn library_file_stamp() -> Option<(PathBuf, Option<std::time::SystemTime>)> {
    let path = crate::model_library::store_path().ok()?;
    let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
    Some((path, mtime))
}

/// 2026-09-18(E53/E52b):停用(`enabled == false`)视同缺席 —— 保留字段值
/// 只为「重新启用时原样恢复」,可用性判定一律当它不存在。
/// (v1 端点形态的 `usable` / `endpoint_for_v1` / `resolved_endpoint_v1`
/// 已随 Task 9 网关路由快照 v2 化退役删除。)
pub(crate) fn usable_v2(ep: Option<&ProviderEndpointV2>) -> Option<&ProviderEndpointV2> {
    ep.filter(|e| e.enabled && !e.base_url.trim().is_empty())
}

// ---------------------------------------------------------------------------
// agent 配置目录解析
// ---------------------------------------------------------------------------

/// agent 配置目录。
///
/// 环境覆盖的语义实现分两处:kimi-code / codex 的 KIMI_CODE_HOME /
/// CODEX_HOME 在 `kaya_core::agents::config::agent_home`(本函数只在
/// **没有覆盖**时用调用方注入的 `base` 拼默认配置目录:kimi-code →
/// `base/.kimi-code`(配置目录本体,与 agent_home 的 env 分支同源)、
/// codex → `base/.codex`);claude-code 的 CLAUDE_CONFIG_DIR 与
/// opencode 的 XDG_CONFIG_HOME 在 `config_path_for` 里解析(它们指向
/// 配置目录本体或 XDG 根,语义上不属于这里的目录解析):
///
/// - 生产传 agent 配置命令层同一个 home 解析结果($HOME / %USERPROFILE%);
/// - 测试注入 tempdir —— 同步要真的读写 agent 配置文件,只能靠注入隔离
///   (改进程级 $HOME 会污染同进程并行的其它测试,项目里私有 HOME 的测试
///   必须走全局 HOME_LOCK 正是这个原因)。
fn config_home(agent_id: &str, base: &Path) -> PathBuf {
    let overridden = match agent_id {
        "kimi-code" => std::env::var_os("KIMI_CODE_HOME").is_some(),
        "codex" => std::env::var_os("CODEX_HOME").is_some(),
        _ => false,
    };
    if overridden {
        if let Ok(home) = kaya_core::agents::config::agent_home(agent_id) {
            return home;
        }
    }
    match agent_id {
        "codex" => base.join(CODEX_DIR),
        // kimi-code 的 home 语义是配置目录本体(agent_home 解析
        // KIMI_CODE_HOME 或 ~/.kimi-code);这里在注入 base 下拼同款默认。
        "kimi-code" => base.join(".kimi-code"),
        _ => base.to_path_buf(),
    }
}

/// 比较口径:两端 trim 后逐字相等。库里的端点写入时已 trim
/// (`model_library::upsert_entry`),配置文件可能被手工加了空格 —— 不 trim
/// 会把「同一个值」判成不一致,每次改库都重写、每次读都报 drift。
fn same_value(a: &str, b: &str) -> bool {
    a.trim() == b.trim()
}

// ---------------------------------------------------------------------------
// 网关期望形态(模型网关 §14.1 / §15.2 / §16-E2)
// ---------------------------------------------------------------------------

/// 网关运行时快照(sync 的两个运行时输入 + 路由标识 token 表,§15.3)。
/// 壳层读取启用状态、实际端口、claude_direct 和各 Agent 占位 token。
/// 供应商凭据快照仍在 STORE_LOCK 外装配；[`expected_form`] 在网关形态下缺 token 即报错。
/// None(未启用 / 被异 variant 持有)= 全部按 Revoke 收敛(2026-10-14
/// 严格边界:直连期望态已彻底消除,见 [`ExpectedForm`])。
#[derive(Debug, Clone, Default)]
pub struct GatewaySnapshot {
    pub enabled: bool,
    pub port: u16,
    pub claude_direct: bool,
    /// agent_id → 入站占位 token(`kayagw_<agent_id>_<rand>`,§15.2:
    /// token 升格为路由标识,同时承担本机防滥用语义)。
    pub tokens: std::collections::HashMap<String, String>,
    /// 凭据就绪的 provider id 集合(2026-10-19 全量目录 Task 9):网关注
    /// 在跑时由壳层从**内存路由快照的目录行**归并(`gateway_tauri::
    /// credential_ready_provider_ids`,只回 id,零 key),作为全量候选投影
    /// 的凭据前提 —— 同步期不再对每个 provider 重复读 keychain。
    ///
    /// `None` = **凭据状态未知**(2026-10-21 final fix wave · review I1):
    /// 网关未在本进程运行(或尚未推快照)—— 此刻凭据**从未被检查**,投影
    /// 诊断不得断言「凭据未就绪」(那会把「没查过」说成「没有」);此时
    /// sync 只对**绑定 provider** 做一次 `credential_inputs` 判定,其余
    /// provider 保守跳过(不写无法担保的行)。
    /// `Some(set)` = 权威判定(覆盖库内全部 provider):集合外即真的没凭据。
    pub credential_ready: Option<std::collections::HashSet<String>>,
}

/// 网关 sync 三态(§14.5,T10 review 收口):「不参与写配置」的正确语义
/// 是**跳过 sync**,不是写配置 —— 二值 Option 时代 blocked → None 会以
/// 直连期望态跑全量收敛,把 owner 写出的网关形态配置重写为直连,agent
/// 流量静默绕过隐私网关,且与 owner 侧互搏刷写。
#[derive(Debug, Clone, Default)]
pub enum GatewaySyncMode {
    /// 未启用 → 按 Revoke 期望态收敛(2026-10-14 严格边界:撤除 kaya
    /// 托管配置,真实 base_url / key 永不落 agent 配置;不再是写直连)。
    #[default]
    Disabled,
    /// 本 variant 可持有 → 按快照的网关期望态收敛(via=true 的绑定写
    /// 网关形态,其余绑定同样落 Revoke)。
    Active(GatewaySnapshot),
    /// 活异 variant 持有 owner(§14.5)→ **整个收敛循环跳过**:全 Skipped、
    /// 零配置写、零 sync 侧绑定变更;配置形态归 owner 的收敛循环管。
    ForeignOwned,
}

impl GatewaySyncMode {
    /// Active 的快照(其余两态 → None):sync 逐 agent 期望态的输入;
    /// §17.5 status 只读路径(冲突徽标复算)也走这里。
    pub(crate) fn active(&self) -> Option<&GatewaySnapshot> {
        match self {
            GatewaySyncMode::Active(snapshot) => Some(snapshot),
            _ => None,
        }
    }
}

/// 配置期望态(2026-10-14 严格边界:模型库 ↔ 编程 Agent)。**真实
/// base_url / 真实 key 永不落 agent 配置文件** —— 直连期望态已彻底消除,
/// 期望态只剩两种:
///
/// - **网关形态**:前提全满足(网关启用 && `via_gateway == Some(true)` &&
///   非 claude 排除 && 绑定 provider 有 key,§17.3)时,配置写 loopback +
///   `kaya/<slug>` 别名(model 级 slug;缺失回退 `kaya/<legacy_entry_id>`
///   legacy 形态,全新 provider 再回退 `kaya/<provider_id>`)
///   + 占位 token(真实 key 由网关注入,§7.1);
/// - **Revoke(无 kaya 配置)**:其余一切情况(网关未启用 / via=false /
///   None / provider 无 key / claude 被 claude_direct 排除)→ `unapply_config`
///   撤除 kaya 标记键(幂等,**不动用户自有配置**);kaya 痕迹全无时落
///   `SyncAction::Skipped`(沿用「不把配置加回去」语义)。
///
/// `claude_direct` 的语义同步改义(2026-10-14):从「claude 写直连」改为
/// 「claude-code 不由 kaya 托管(排除)」—— 期望态 = Revoke;路由投影的
/// 跳过逻辑(build_route_snapshot)不变。
pub enum ExpectedForm {
    /// 网关形态:apply 这套 args(loopback + 别名 + 占位 token)。
    Gateway(ModelConfigApplyArgs),
    /// Revoke:撤除 kaya 托管痕迹(`unapply_config`,幂等)。
    Revoke,
}

/// 配置期望态纯函数(§14.1 + 2026-10-14 严格边界;2026-10-16 Task 8 换
/// provider+model):某个 agent 绑定某 (provider, model) 时,它的配置文件
/// **应该**长什么样。sync 的目标态、values_in_sync 的比对基准、面板 drift
/// 的判定基准全部以本函数产物为准(单一来源,不允许第二处拼装期望形态)。
///
/// 两个分支(对应 [`ExpectedForm`] 文档):
/// - **网关形态**(前提全满足:`enabled && via_gateway == Some(true) && 非
///   claude_direct 排除 && **有可用凭据**`,§17.3):`base_url=http://127.0.0.1:{port}`、
///   `model=provider_model_alias(provider, model)`(model 级 slug 形态别名,
///   slug 缺失回退 `kaya/<legacy_entry_id>`  legacy 形态,全新 provider 再回退
///   `kaya/<provider_id>`;自描述别名,adoption 自愈的锚点,§15.2)、
///   `api_key=占位 token`。token 缺失 → `gateway_token_missing:<agent>`
///   sentinel Err(防御分支:命令层在装配快照时已对每个受支持 agent 惰性
///   签发,正常路径不会走到);
/// - **Revoke**:其余一切 —— 网关未启用(快照 None / enabled=false)、
///   `via_gateway != Some(true)`(§17.3:缺省 None 按 false,fail-closed
///   到「不打扰用户既有形态」)、`claude_direct && agent=="claude-code"`
///   (§16-E2 改义:排除 = 不由 kaya 托管)、绑定 provider **无可用凭据**
///   (网关没有可注入凭据,写占位 token 只会顶掉 agent 自身的 auth 回落;
///   路由仍投影进快照,build_route_snapshot 不摘出)。
///
/// 凭据口径(Phase 3 Task 6;2026-10-18 review 收紧):api_key provider =
/// 非空 api_key;oauth provider = **未标 expired + 全部启用端点过目录白名单
/// + (AuthRuntime 内存缓存优先 → keychain)token 包非空**(本地读、零网络;
/// 不校验 expires_at,临期刷新归请求期)。三条消费方(网关装配 / 远程选路 /
/// 本函数)同源,由 [`credential_inputs`] 生产、`oauth_token_present` 参数
/// 注入(纯函数可测)。
///
/// 2026-10-19(全量目录 Task 9):新增 `catalog_models` 入参(全量候选
/// 投影,由调用方经 [`project_catalog_rows`] 计算)。网关形态的**最后一闸**
/// 是**绑定行在精确协议下可服务**([`bound_slice_servable`],与投影同一套
/// `slice_kind` 规则)—— 不可服务(例:kimi/opencode 绑在只有 `responses`
/// wire 的 provider 上)即落 Revoke 并配 `agent_gateway_no_models:<agent>`
/// (spec §12),**与投影里有没有别的 provider 候选无关**:别的 provider 有
/// 现成候选救活不了这条绑定,写下去只会得到网关必然 400 的死别名。
#[allow(clippy::too_many_arguments)] // 形态拼装的输入本来就是「目标 + 凭据 + 运行态 + 候选」
pub fn expected_form(
    agent_id: &str,
    provider: &ModelProvider,
    model: &ProviderModel,
    real_key: Option<String>,
    oauth_token_present: bool,
    gw: Option<&GatewaySnapshot>,
    via_gateway: Option<bool>,
    catalog_models: Vec<CatalogProjectionRow>,
) -> Result<ExpectedForm, String> {
    let has_credential = has_usable_credential(provider, real_key.as_deref(), oauth_token_present);
    let gateway = gw.filter(|g| {
        gateway_form_applies(agent_id, g, has_credential, via_gateway)
            && bound_slice_servable(provider, model, agent_id)
    });
    match gateway {
        Some(g) => {
            let token = g
                .tokens
                .get(agent_id)
                .cloned()
                .ok_or_else(|| format!("gateway_token_missing:{agent_id}"))?;
            let alias = provider_model_alias(provider, model);
            Ok(ExpectedForm::Gateway(ModelConfigApplyArgs {
                base_url: format!("http://127.0.0.1:{}", g.port),
                api_key: token,
                model: alias.clone(),
                clear_api_key: false,
                // 全量投影与 §19 显示名由 sync_agent 在返回后按形态
                // 填充(本函数拿不到绑定上下文之外的模型清单,保持纯形态拼装)。
                catalog_models,
                default_alias: alias,
                // 快照可恢复性由 sync_agent 在 capture 后按结果填(见下);
                // 这里先按「无快照」保守取值 —— 未 capture 的 apply 不得删除
                // 用户自有字段。
                claude_api_key_snapshot: None,

                managed_keys_restorable: false,
                // 网关形态 = 模型面完全由 kaya 投影(严格接管:接管时已存在
                // 的外来条目由快照机制清除 / 恢复,接管后新增的按 spec §8.5
                // 保留 —— 消费方是 Task 10-13 的 apply)。
                replace_models: true,
                takeover_entries: None, // sync_agent 在 capture 后按快照填
                model_display: None,
                enabled_providers_supported: false, // opencode 由 sync_agent 探测后填
                codex_base_takeover: false,         // codex 由 sync_agent 拍 base 快照后填
            }))
        }
        None => Ok(ExpectedForm::Revoke),
    }
}

/// 可用凭据判定(单一来源,Phase 3 Task 6):oauth provider 只看
/// `credential_inputs` 已完成 gated 的 access token 可用性(未过期、端点
/// 过白名单且非空;**ChatGPT 订阅另需账号身份非空** —— 账号身份是凭据的
/// 一部分,缺了就发不出可用请求,判据在 `credential_present`);
/// 不读 api_key —— 用户从 api_key 切到 oauth 后残留的旧 key 不得生效);
/// api_key provider 看非空 api_key(空白按没有处理,与 has_api_key 口径一致)。
fn has_usable_credential(
    provider: &ModelProvider,
    real_key: Option<&str>,
    oauth_token_present: bool,
) -> bool {
    if provider_auth_kind(provider) == "oauth" {
        oauth_token_present
    } else {
        real_key.is_some_and(|k| !k.trim().is_empty())
    }
}

/// 读 provider 的凭据输入(同步、零网络;调用方必须在 spawn_blocking 内):
/// oauth → expired / 白名单前置闸 + (内存缓存优先 → keychain)token 包非空;
/// **ChatGPT 订阅另需账号身份非空**(见 [`credential_present`]);
/// api_key → keychain key 值。返回 `(real_key, oauth_token_present)`,与
/// [`expected_form`] 参数同序。
fn credential_inputs(
    provider: &ModelProvider,
    keys: &dyn KeyStore,
) -> Result<(Option<String>, bool), String> {
    if provider_auth_kind(provider) == "oauth" {
        // review Minor:与网关装配 / remote 选路同口径 —— 刷新被拒后
        // AuthRuntime 置了 expired 标记,此时 token 包仍在 keychain 但
        // **不可用**。只看包存在会让 agent 停在一条 Passthrough 死网关上
        // (每请求 401),而期望态本应 Revoke(让 agent 回落自有配置)。
        // 端点不在目录白名单时同理不可用(真实 token 不会被发出,agent
        // 也不该被钉在网关上)。
        // 包存在性来源必须与网关装配 / `oauth_bundle_available` 同口径
        // (review round-4 M-3):内存缓存优先、keychain 兜底。刷新成功但
        // keychain 持久化失败的降级态下,只看 keychain 会判「无凭据」→ 把
        // agent 从**本可服务**的网关上摘下来。
        // review round-5 M-2:两处对齐 —— ① 先判 expired / 白名单再碰
        // keychain(与另两处一样零 I/O 短路,keychain 故障不会把「已撤销」
        // 误判成 Failed);② 缓存里有包就以它为准(空白缓存包不再回落读
        // keychain,否则 sync 判「有凭据」而上游路由是 Passthrough)。
        let runtime = crate::provider_auth::auth_runtime();
        let present = !runtime.is_expired(&provider.id)
            && crate::provider_auth::oauth_endpoints_allowlisted(provider)
            && match runtime.cached_bundle(&provider.id) {
                Some(bundle) => {
                    credential_present(provider, &bundle.access_token, bundle.account_id.as_deref())
                }
                // 2026-10-27(OpenAI ChatGPT 订阅):ChatGPT 路径要读**凭据
                // 材料**(token + 账号身份)—— 账号身份是凭据的一部分(上游
                // 强制要求 `chatgpt-account-id`),缺了就发不出可用请求。
                // 一次读出,零网络(复用 `KeyStore::oauth_credential`)。
                None if crate::model_library::provider_is_chatgpt_flavor(provider) => {
                    match keys.oauth_credential(&provider.id)? {
                        Some(credential) => credential_present(
                            provider,
                            &credential.token,
                            credential.account_id.as_deref(),
                        ),
                        None => false,
                    }
                }
                None => keys.oauth_token_present(&provider.id)?,
            };
        Ok((None, present))
    } else {
        Ok((keys.get_for_provider_locked(provider)?, false))
    }
}

/// 凭据「存在且可用」判定(单一来源,`credential_inputs` 两条路径共用):
/// - access token 必须非空(trim 后);
/// - **ChatGPT 订阅**(目录**显式**声明的上游形态)另需**账号身份非空** ——
///   上游强制要求 `chatgpt-account-id`,缺了就发不出可用请求。此时 agent 的
///   期望态必须是 Revoke(撤除 kaya 托管痕迹),而不是把配置写成一条注定
///   401 的网关形态;
/// - 其余 oauth provider(Kimi 等)**只看 access token** —— 它们没有账号
///   身份概念,不得被这条判据误伤。
fn credential_present(
    provider: &ModelProvider,
    access_token: &str,
    account_id: Option<&str>,
) -> bool {
    if access_token.trim().is_empty() {
        return false;
    }
    if crate::model_library::provider_is_chatgpt_flavor(provider) {
        return account_id.map(str::trim).is_some_and(|id| !id.is_empty());
    }
    true
}

/// 网关形态适用判定(§14.1 分支的单一来源,2026-10-14 复审 Important-5
/// 收口抽出;§17.3 加 per-agent 开关前提):enabled + **`via_gateway ==
/// Some(true)`** + 非 claude_direct 排除 + **绑定 provider 有可用凭据**
/// (api_key 非空 / oauth 未过期 + 端点过白名单 + token 包非空;Task 6,
/// 口径由 [`credential_inputs`] 生产)。
/// sync_agent 的 warn 判定与本函数共用同一判定,防止两处漂移。
/// `via_gateway` 为 None(未经回填的直通调用)按 false 处理 —— fail-closed
/// 到「不打扰」。判定不通过 ≠ 写直连:2026-10-14 严格边界起一律落
/// Revoke(claude_direct 排除位保留,排除结果同样从直连变 Revoke)。
fn gateway_form_applies(
    agent_id: &str,
    g: &GatewaySnapshot,
    has_credential: bool,
    via_gateway: Option<bool>,
) -> bool {
    g.enabled
        && via_gateway == Some(true)
        && !(g.claude_direct && agent_id == "claude-code")
        && has_credential
}

/// 复审 Important-5 的 warn 判定(2026-10-14 严格边界改义):网关启用、
/// 该 agent 已接入(via_gateway=true)、不在 claude_direct 排除里、却因
/// provider 无 key 落 **Revoke** —— 返回 true 由调用方在撤除发生的那轮携带
/// `gateway_no_key_revoked:<agent>` warn(该 agent 不经网关,auth 靠 agent
/// 自身回落)。via_gateway != true 时 Revoke 是用户选定形态,不告警(§17.3);
/// claude_direct 排除下的 Revoke 同理不告警。
fn gateway_revoked_for_missing_key(
    agent_id: &str,
    gw: Option<&GatewaySnapshot>,
    has_credential: bool,
    via_gateway: Option<bool>,
) -> bool {
    match gw {
        Some(g) => {
            g.enabled
                && via_gateway == Some(true)
                && !(g.claude_direct && agent_id == "claude-code")
                && !has_credential
        }
        None => false,
    }
}

/// §17.2 via_gateway 回填(2026-10-14,`mutate_library` migrate 同段的
/// 一次性迁移):遍历 `via_gateway` 仍为 `None` 的老 binding(裸字符串 /
/// 对象缺字段)，回填值取旧版外部访问开关 `gateway/config.json` 的 `enabled`
/// 或该 agent 磁盘上的网关形态（外部访问启用 → true；crash 残留网关形态 →
/// true 保参与者语义;其余 → false),并落 `Some(...)`(回填后字段不再是
/// None)。返回逐 agent 的 (agent_id, 回填值),空 = 无需回填(幂等:
/// 调用方据此决定要不要落盘 / 记日志)。
///
/// 读盘容错:磁盘形态读不出来(文件损坏 / 权限)→ 按「非网关形态」处理,
/// 回填值退化为只看 enabled —— 与「读不到就当没有」的兜底语义一致,绝不
/// 把读错误上抛阻断编排。只写库文件,不碰 agent 配置。
pub(crate) fn backfill_via_gateway(
    home: &Path,
    store: &mut Map<String, Value>,
) -> Vec<(String, bool)> {
    let pending: Vec<String> = bindings_detail_of(store)
        .into_iter()
        .filter(|(_, b)| b.via_gateway.is_none())
        .map(|(agent, _)| agent)
        .collect();
    if pending.is_empty() {
        return Vec::new();
    }
    let enabled = kaya_core::gateway::config::load_config(home).enabled;
    let mut filled = Vec::with_capacity(pending.len());
    for agent_id in pending {
        let disk_gateway_form = get_status(&agent_id, &config_home(&agent_id, home))
            .map(|s| s.form.as_deref() == Some("gateway"))
            .unwrap_or(false);
        let via = enabled || disk_gateway_form;
        set_via_gateway(store, &agent_id, via);
        filled.push((agent_id, via));
    }
    filled
}

// ---------------------------------------------------------------------------
// §3.2 身份登记(adoption)
// ---------------------------------------------------------------------------

/// 该 agent 的配置里有没有 **kaya 写过的标记**(2026-09-10 评审 B1)。
///
/// 为什么必须查标记:登记原本只按 (base_url, model) 值比对,于是用户**自己
/// 手写**的配置(自带 base_url / model / 明文 key / permissions)只要与库里
/// 某条条目端点逐字相同就会被认领成绑定;此后删掉那条条目 → 收敛走 un-apply
/// → 用户自己的 base_url / model / 明文 key 被静默删光。真实升级用户必然带
/// 标记(v2.2.0 的「使用」按钮写的就是这些),所以加标记前置条件不误伤任何
/// 正常升级路径,只是把手配用户保护起来。
///
/// 标记清单(与各 agent 的 apply 写入点一一对应,常量从 `agent_config`
/// 复用,不复制字面量):
/// - claude-code → `modelPicker.options[]` 有 description 含 `configured by kaya` 的行;
/// - kimi-code   → `providers."kaya-switch"` 存在;
/// - opencode    → `provider.kaya` 存在;
/// - codex       → profile 文件 `$CODEX_HOME/kaya.config.toml` 存在且含顶层
///   `model_provider` 键(kaya 写入形态;2026-10-15 review round-1 F2:
///   Agent Tune 也写这个文件 —— `tui.status_line` / `notify` /
///   `model_auto_compact_token_limit`,tune-only profile 不算模型标记),
///   **或**官方 base `config.toml` 的 `model_provider == "kaya"`
///   (2026-09-09 前的旧布局 —— 那些用户还没重新 apply 过,没有 profile
///   文件也得认)。
///
/// 读不出来(文件损坏 / 权限)按 **Err** 上抛:调用方按「这个 agent 本轮登记
/// 失败」处理(best-effort),绝不当成「没有标记」静默放行 —— 把损坏配置认领
/// 成绑定才会真的破坏用户数据。
pub(crate) fn has_kaya_marker(agent_id: &str, home: &Path) -> Result<bool, String> {
    let agent_home = config_home(agent_id, home);
    let path = |id: &str| {
        config_path_for(id, &agent_home).ok_or_else(|| format!("no config path for {id}"))
    };
    match agent_id {
        "claude-code" => {
            let obj = read_json_object(&path(agent_id)?)?;
            let has_row = obj
                .get("modelPicker")
                .and_then(|v| v.get("options"))
                .and_then(|v| v.as_array())
                .is_some_and(|rows| {
                    rows.iter().any(|row| {
                        row.get("description")
                            .and_then(|d| d.as_str())
                            .is_some_and(|d| d.contains(CLAUDE_PICKER_ROW_NOTE))
                    })
                });
            Ok(has_row)
        }
        "kimi-code" => {
            let table = read_toml_table(&path(agent_id)?)?;
            Ok(table
                .get("providers")
                .and_then(|p| p.get(KIMI_PROVIDER_NAME))
                .is_some())
        }
        "opencode" => {
            let obj = read_json_object(&path(agent_id)?)?;
            Ok(obj
                .get("provider")
                .and_then(|p| p.get(OPENCODE_PROVIDER_ID))
                .is_some())
        }
        "codex" => {
            let profile = path(agent_id)?;
            if profile.exists() {
                // 2026-10-15 round-1 F2 + round-2 收紧:文件存在不再是充分
                // 条件 —— Agent Tune 也写这个文件(tune-only profile 无模型
                // 键)。marker 判定与 `codex_strip_legacy` 的摘除清单同三面:
                // 顶层 `model_provider` / `[model_providers."kaya"]` 块 /
                // 指向 kaya catalog 的指针,任一命中即算(用户手删
                // `model_provider` 单行不至于让剩余 kaya 痕迹失明)。读失败
                // 按 Err 上抛(不当无标记放行)。
                let table = read_toml_table(&profile)?;
                let hit = table.contains_key("model_provider")
                    || table
                        .get("model_providers")
                        .and_then(|p| p.get(CODEX_PROVIDER_ID))
                        .is_some()
                    || table
                        .get("model_catalog_json")
                        .and_then(|v| v.as_str())
                        .is_some_and(|p| p.ends_with(CODEX_CATALOG_FILE));
                if hit {
                    return Ok(true);
                }
                // profile 无 kaya 痕迹(tune-only 等)→ 继续查 base 旧布局,
                // 不提前回 false(round-2:profile 早退曾遮蔽 base 标记)。
            }
            let base = read_toml_table(&agent_home.join(CODEX_BASE_CONFIG_FILE))?;
            Ok(base.get("model_provider").and_then(|v| v.as_str()) == Some(CODEX_PROVIDER_ID))
        }
        _ => Ok(false),
    }
}

/// 盘上是否还有**可撤的 kaya 痕迹**,即「调用 `unapply_config` 是不是真的
/// 在撤 kaya,而不是在删用户配置」。**所有 `unapply_config` 调用点都必须
/// 先问它**(2026-10-24 第三轮 review B1)。
///
/// 背景:第一轮 Revoke 会把用户自己的 `base_url` / `model` / token 从快照
/// **写回 kaya 的托管键位**(`managed_key_paths` 就是那批键),随后快照被删。
/// 此时任何一次无条件的 `unapply_config`(删 provider / 解绑 / 绑定目标悬空)
/// 都会把恢复出来的用户配置永久删掉 —— claude 的 `env.ANTHROPIC_BASE_URL`
/// / `env.ANTHROPIC_AUTH_TOKEN` 是**无条件 remove**,首当其冲。
///
/// 判据三选一,与撤除读回校验同一口径:
/// ① 有 kaya 标记(`has_kaya_marker`);
/// ② 盘上仍有 kaya 形状残留(`!kaya_marks_cleared`:占位 token / `kaya/`
///    别名 / kaya picker 行 / kaya provider 块 / `replaceBuiltInOptions`);
/// ③ 接管快照还在(删了恢复得回)。
/// 三样都没有 = 没有可撤的东西,调用方只做收尾(清绑定 / `kaya_managed`
/// 落 false),**不写 agent 配置**。
///
/// `home` 是 kaya 数据根所在的基础 home(`~/.kaya` 的父级);`agent_home` 是
/// `config_home(agent_id, home)` 的结果(claude 两者相同,codex 是 `~/.codex`)。
fn kaya_trace_present(agent_id: &str, home: &Path, agent_home: &Path) -> Result<bool, String> {
    Ok(has_kaya_marker(agent_id, home)?
        || !agent_config::kaya_marks_cleared(agent_id, agent_home)
        || kaya_core::agents::config_snapshot::load_snapshot(&home.join(".kaya"), agent_id)
            .is_some())
}

/// 复位 **kaya 自有**、与用户配置无关的产物,返回是否真的写过盘。
///
/// 目前只有 claude 的 `--settings` 启动隔离文件(`~/.kaya/agents/claude/
/// settings.json`,内容镜像 user settings 的 env / picker):它可能残留已
/// 撤除网关的 base_url / 占位 token,让 kaya 启动的 claude 连一个死端口。
///
/// **它不能算进 [`kaya_trace_present`]**:那会让 `unapply_config` 在「user
/// settings 已是用户自己的配置」时也被放行,从而删掉用户的 `base_url` /
/// token(2026-10-24 第四轮 review 的两条要求在这里是有张力的)。所以每个
/// 调用点都是「先判 user settings 痕迹决定要不要 unapply,再无条件复位自家
/// 文件」。
fn reset_kaya_owned_artifacts(agent_id: &str, agent_home: &Path) -> Result<bool, String> {
    if agent_id == "claude-code" {
        agent_config::reset_claude_launch_settings(agent_home)
    } else {
        Ok(false)
    }
}

/// 为四个受支持 agent 做一次身份登记(或 `only = Some(id)` 只跑一个),
/// 返回 (逐 agent 结果, bindings 是否有改动 —— 调用方据此决定要不要落盘)。
///
/// 已有绑定的 agent 直接跳过(不读配置文件)。**逐 agent best-effort**(M1):
/// 某个 agent 读配置失败只产出一条 [`SyncAction::Failed`],不影响其它 agent
/// —— 一个损坏的 claude 配置不该让 kimi / opencode / codex 的登记一起丢掉。
///
/// 与 spec §4.2 的差异(评审 M1 允许):返回结构化结果而非 `Err`,并多一个
/// `only` 参数(命令层单 agent 读路径复用同一个实现,不再旁路一份)。
/// 2026-10-16(Task 8):入参从 v1 entries 换 v2 providers;认领写出的绑定
/// 是新形状 `{provider_id, model_id}`(`set_binding_v2`)。
pub fn adopt_bindings(
    home: &Path,
    only: Option<&str>,
    providers: &[ModelProvider],
    store: &mut Map<String, Value>,
    keys: &dyn KeyStore,
) -> (Vec<AgentSyncOutcome>, bool) {
    let agents: Vec<&str> = match only {
        Some(agent_id) => vec![agent_id],
        None => SUPPORTED_AGENT_IDS.to_vec(),
    };
    let mut outcomes = Vec::with_capacity(agents.len());
    let mut changed = false;
    for agent_id in agents {
        let action = match adopt_agent(agent_id, home, providers, store, keys) {
            Ok(true) => {
                changed = true;
                SyncAction::Applied
            }
            Ok(false) => SyncAction::Skipped,
            Err(e) => SyncAction::Failed(e),
        };
        outcomes.push(AgentSyncOutcome {
            agent_id: agent_id.to_string(),
            action,
            warnings: Vec::new(),
            notes: Vec::new(),
        });
    }
    (outcomes, changed)
}

/// 配置文件当前 (base_url, model) 与库 (provider, model) 的匹配结论。
enum CfgMatch<'a> {
    /// 唯一命中(可登记 / 说明这份配置是它写出来的)。
    Unique(&'a ModelProvider, &'a ProviderModel),
    /// 配置里没有端点值(没配过 / 已被 un-apply 干净)。
    NoValues,
    /// 有端点值但库里没有任何 (provider, model) 匹配(provider 已删 /
    /// 用户改过)。
    NoMatch,
    /// ≥2 条命中,分不清是哪条(歧义)。
    Ambiguous,
}

/// 配置自描述的网关形态(§14.1 / §15.2):loopback base_url + model 是
/// `kaya/<别名>` + key 是占位 token 形态,三要素齐备 → 返回别名后缀段
/// (legacy `kaya/<m_id>` / `kaya/<p_id>` / slug 形态都有可能,归一成
/// (provider, model) 由调用方经 [`resolve_alias_segment_v2`] 完成)。
/// 缺任一要素(如 key 被手改成真实 key)按普通配置处理,loopback 端点
/// 自然比对不中任何条目。
fn gateway_form_segment<'s>(
    status: &'s ModelConfigStatus,
    config_key: Option<&str>,
) -> Option<&'s str> {
    let base_url = status.base_url.as_deref()?;
    let model = status.model.as_deref()?;
    let segment = agent_config::gateway_alias_entry_id(base_url, model)?;
    let key = config_key?.trim();
    kaya_core::gateway::config::is_placeholder(key).then_some(segment)
}

/// 别名后缀段 → (provider, model) 归一(2026-10-16 Task 8,v2 认领侧;
/// spec §3.3 双查的 v2 平移):
/// - `kaya/<m_id>` legacy 形态 / `kaya/<p_id>` 回退形态:provider 按
///   `legacy_entry_id` / `id` 精确命中后,取该 agent 协议的**唯一启用服务
///   模型**(0 个 = 不可认领,≥2 个 = 歧义 fail-closed);
/// - `kaya/<slug>`:slug 是模型级、全库唯一,命中即 (provider, model);
///   多命中(不应存在,防御)与模型不服务该 agent 协议 → fail-closed None。
/// 未知 / 空段一律 None —— 认领侧认错比不认更糟(与 adopt 的「≥2 条候选
/// 不登记」同口径);跨族同名 slug 的精确路由归网关侧(Task 9)负责。
fn resolve_alias_segment_v2<'a>(
    segment: &str,
    providers: &'a [ModelProvider],
    agent_id: &str,
) -> Option<(&'a ModelProvider, &'a ProviderModel)> {
    let protocol = protocol_for(agent_id)?;
    let seg = segment.trim();
    if seg.is_empty() {
        return None;
    }
    // id 精确命中优先(legacy `kaya/<m_id>` 永久有效;`kaya/<p_id>` 回退形态)。
    if let Some(p) = providers
        .iter()
        .find(|p| p.legacy_entry_id.as_deref() == Some(seg) || p.id == seg)
    {
        let mut serving = p
            .models
            .iter()
            .filter(|m| m.enabled && model_protocol_covers(m, protocol));
        let model = serving.next()?;
        if serving.next().is_some() {
            return None; // 歧义 fail-closed(认错比不认更糟)
        }
        return Some((p, model));
    }
    let mut hits = providers
        .iter()
        .flat_map(|p| p.models.iter().map(move |m| (p, m)))
        .filter(|(_, m)| m.slug.as_deref() == Some(seg));
    let (p, m) = hits.next()?;
    if hits.next().is_some() {
        return None; // 多命中 = 歧义,fail-closed
    }
    (m.enabled && model_protocol_covers(m, protocol)).then_some((p, m))
}

/// 单 agent 的「配置文件当前端点 ↔ 库 (provider, model)」判定,登记与陈旧
/// 检测共用一份口径(2026-09-10 复审 n7:此前这段 filter 内联在
/// `adopt_agent` 里;2026-10-16 Task 8 换 provider+model)。
///
/// **第一分支是网关形态**(§15.2 adoption 自愈):配置自描述(loopback +
/// `kaya/<别名>` + 占位 token)→ 端点比对无意义(provider 的真实 base_url
/// 永远不等于 127.0.0.1),按别名认领(`resolve_alias_segment_v2`)。
/// key 维度跳过(占位 token 本就不是 keychain key,§7.1 不变)。别名指向
/// 的 provider / 模型已删 → `NoMatch`(残迹判定沿用 warn-only 语义,§14.1)。
///
/// 直连分支候选:「该 agent 协议端点 base_url 与配置一致(含 openai 族
/// chat 回退)」且「provider 里存在 id 与配置 model 相等、启用、protocols
/// 覆盖该协议的模型」的 (provider, model) 对。
/// 2026-10-12 多账号三元组化:端点之外再比 **key**(`config_key` = 配置文件
/// 里的明文 key,候选 provider 的 key 在 keychain —— v2 起 key 是 provider
/// 级,`api_key_name(provider.id)`)——同供应商同端点的多账号 provider 靠它
/// 区分,不再一律 Ambiguous。兜底语义(**不得比二元组旧版更差**):
/// 配置 key 不可得(codex env_key 形态 / 用户手改掉了托管字段等)或任一候选
/// 的 keychain key 读不出时,整体退回「只比端点」的旧行为 —— 单候选仍
/// Unique、多候选仍 Ambiguous。
fn match_config<'a>(
    agent_id: &str,
    status: &ModelConfigStatus,
    providers: &'a [ModelProvider],
    config_key: Option<&str>,
    keys: &dyn KeyStore,
) -> CfgMatch<'a> {
    if let Some(segment) = gateway_form_segment(status, config_key) {
        return match resolve_alias_segment_v2(segment, providers, agent_id) {
            Some((p, m)) => CfgMatch::Unique(p, m),
            None => CfgMatch::NoMatch,
        };
    }
    let (Some(base_url), Some(model)) = (status.base_url.as_deref(), status.model.as_deref())
    else {
        return CfgMatch::NoValues;
    };
    let Some(protocol) = protocol_for(agent_id) else {
        return CfgMatch::NoMatch;
    };
    let candidates: Vec<(&ModelProvider, &ProviderModel)> = providers
        .iter()
        .filter(|p| !p.id.trim().is_empty())
        .filter_map(|p| {
            let ep = resolved_endpoint(p, agent_id)?;
            if !same_value(&ep.base_url, base_url) {
                return None;
            }
            let m = p.models.iter().find(|m| {
                m.enabled && same_value(&m.id, model) && model_protocol_covers(m, protocol)
            })?;
            Some((p, m))
        })
        .collect();
    if candidates.is_empty() {
        return CfgMatch::NoMatch;
    }
    /// 二元组旧行为(三元组引入前的逐字节语义)。
    fn binary<'a>(candidates: &[(&'a ModelProvider, &'a ProviderModel)]) -> CfgMatch<'a> {
        match candidates {
            [only] => CfgMatch::Unique(only.0, only.1),
            _ => CfgMatch::Ambiguous,
        }
    }
    let Some(cfg_key) = config_key.map(str::trim).filter(|k| !k.is_empty()) else {
        return binary(&candidates);
    };
    let mut hits: Vec<(&ModelProvider, &ProviderModel)> = Vec::new();
    for candidate in &candidates {
        match keys.get_for_provider_locked(candidate.0) {
            Ok(stored) => {
                if stored
                    .as_deref()
                    .is_some_and(|k| !k.trim().is_empty() && same_value(k, cfg_key))
                {
                    hits.push(*candidate);
                }
            }
            // 读不出就无法证明区别:整体退回旧行为,而不是猜。
            Err(_) => return binary(&candidates),
        }
    }
    match hits.as_slice() {
        [] => CfgMatch::NoMatch,
        [only] => CfgMatch::Unique(only.0, only.1),
        _ => CfgMatch::Ambiguous,
    }
}

/// 单 agent 登记(`agents_model_config_get` 只关心自己那一个)。返回是否登记。
///
/// 判定(§3.2):无绑定 + **配置带 kaya 标记**(B1)+ 配置文件当前
/// (base_url, model) **恰好等于唯一一对**对该 agent 协议可解析的
/// (provider, model) → 登记。0 条(用户自己配的 / 已经改过)与 ≥2 条(歧义)
/// 都不登记 —— 认错比不认更糟:绑定错了会让下一次库变更把用户自己的配置
/// 覆写成另一条 provider。2026-10-12 起同端点 provider 靠 key 区分(见
/// `match_config`):配置里的明文 key 与唯一一条候选的 keychain key 相等才
/// 算 Unique。
pub(crate) fn adopt_agent(
    agent_id: &str,
    home: &Path,
    providers: &[ModelProvider],
    store: &mut Map<String, Value>,
    keys: &dyn KeyStore,
) -> Result<bool, String> {
    if !SUPPORTED_AGENT_IDS.contains(&agent_id) {
        return Ok(false);
    }
    if bindings_of(store).contains_key(agent_id) {
        return Ok(false);
    }
    if !has_kaya_marker(agent_id, home).map_err(|e| format!("adopt {agent_id}: {e}"))? {
        return Ok(false);
    }
    let agent_home = config_home(agent_id, home);
    let status = get_status(agent_id, &agent_home).map_err(|e| format!("adopt {agent_id}: {e}"))?;
    let config_key = current_plaintext_api_key(agent_id, &agent_home);
    match match_config(agent_id, &status, providers, config_key.as_deref(), keys) {
        // §17.2:认领重建的绑定按磁盘形态写 via_gateway —— 网关形态配置
        // (loopback + kaya/<别名>,legacy / slug / provider_id 形态都认)认领回
        // true(配置本来就在走网关,保参与者语义);直连形态认领回 false
        // (新绑定默认不走网关的同口径)。2026-10-16(Task 8):认领写出的
        // 绑定是新形状 `{provider_id, model_id}`(`set_binding_v2`)。
        CfgMatch::Unique(p, m) => Ok(set_binding_v2(
            store,
            agent_id,
            &p.id,
            &m.id,
            status.form.as_deref() == Some("gateway"),
        )),
        _ => Ok(false),
    }
}

/// 该 agent 的配置文件里留着 kaya 写过的东西,却**已经没有任何条目与之对应,
/// 也没有绑定记录** —— 升级前(v2.2.0 及更早)删掉的条目留下的存量残迹,本轮
/// 编排里没有任何一步会碰它(登记认不到、悬空收敛只认绑定)。
///
/// 2026-09-10 复审 MAJOR-1:这类残迹**不会被自动清理**(没有绑定就没有「这是
/// kaya 写的、该由 kaya 收回去」的证据,自动 un-apply 会误删用户自己的配置)。
/// 这里只做**可排查**:调用方记一条 app_log,让「删过条目但配置还在用旧端点」
/// 这件事在日志里有据可查,用户点一次「使用」即可重新收敛。
///
/// 判定要求 5 个条件同时成立(任何一条不成立都返回 false,宁漏报不误报):
/// 受支持 agent、无绑定、有 kaya 标记、读得出当前端点值、且**没有任何
/// (provider, model) 匹配**(`NoMatch`)。`NoValues`(配置里已无端点,如已
/// un-apply)与 `Ambiguous`(≥2 条兼容,分不清)都不报 —— 前者是正常终态,
/// 后者说明库本身对得上,不是残迹。2026-10-12 起匹配口径含 key
/// (`match_config`):配置明文 key 与所有候选都不同也判 `NoMatch`(凭据
/// 不属于任何 provider,同样「点一次使用即可收敛」)。
pub(crate) fn stale_kaya_config(
    agent_id: &str,
    home: &Path,
    providers: &[ModelProvider],
    store: &Map<String, Value>,
    keys: &dyn KeyStore,
) -> bool {
    if !SUPPORTED_AGENT_IDS.contains(&agent_id) {
        return false;
    }
    if bindings_of(store).contains_key(agent_id) {
        return false;
    }
    if !matches!(has_kaya_marker(agent_id, home), Ok(true)) {
        return false;
    }
    let agent_home = config_home(agent_id, home);
    let Ok(status) = get_status(agent_id, &agent_home) else {
        return false;
    };
    let config_key = current_plaintext_api_key(agent_id, &agent_home);
    matches!(
        match_config(agent_id, &status, providers, config_key.as_deref(), keys),
        CfgMatch::NoMatch
    )
}

/// spec §4.3(2026-10-15 review fix):任何 un-apply 路径真正改动过配置后,
/// 把接管快照里的用户原值无损写回 —— 四个调用点共用(sync_agent 的
/// Revoke 分支与条目删除分支、`reconcile_dangling_binding`、`unapply_agent`),
/// 即使配置未改动，只要仍有快照也继续恢复（displaced 直接恢复与失败重试）。
///
/// `config_path_for` 现算传入,接线层保证路径正确;无快照 = 存量用户的
/// 纯摘除语义,不算错误;占位快照恢复退化为纯摘除 + `snapshot_missing`
/// sentinel。恢复失败不阻断撤除本身,只留 `snapshot_restore_failed:<agent>`
/// sentinel(零内容口径:错误细节不进 warnings)。`managed_key_paths`
/// 为空的 agent(codex)没有可恢复的 profile 键 —— codex profile 是 kaya
/// 自有布局,摘完删文件,恢复无对象;codex 要恢复的是**全局接管的 base
/// 配置**(`codex-base` 快照,2026-10-19 全量目录 Task 13),走 agent 侧
/// 统一原语 `agent_config::codex_restore_base_if_needed` —— 与停网关 /
/// 退出写回 / boot 崩溃对账三条路径同一实现。
///
/// spec §5.2(2026-10-15 review fix):快照记录的 config_path 与当前
/// 解析结果不一致 = 用户在接管期间搬了配置目录(如改了 CLAUDE_CONFIG_DIR)。
/// 恢复仍写到**当前**解析路径(agent 现在实际读的就是那边),但推
/// `snapshot_path_moved:<agent>` sentinel 让调用方记 app_log 留痕;
/// 旧路径上的文件不创建、不改动。
fn restore_after_unapply(
    agent_id: &str,
    agent_home: &Path,
    kaya_root: &Path,
    warnings: &mut Vec<String>,
) {
    if agent_id == "codex" {
        agent_config::codex_restore_base_if_needed(kaya_root, agent_home, warnings);
        return;
    }
    if kaya_core::agents::config_snapshot::managed_key_paths(agent_id).is_empty() {
        return;
    }
    let Some(cfg) = kaya_core::agents::config::config_path_for(agent_id, agent_home) else {
        return;
    };
    // spec §5.2:路径搬移检测(语义见函数头)。
    if let Some(snap) = kaya_core::agents::config_snapshot::load_snapshot(kaya_root, agent_id) {
        if snap.config_path != cfg {
            warnings.push(format!("snapshot_path_moved:{agent_id}"));
        }
    }
    match kaya_core::agents::config_snapshot::restore_snapshot_merged(kaya_root, agent_id, &cfg) {
        // v2 恢复带条目级合并留痕(kept_current / mismatch);v1 恢复带
        // snapshot_v1_no_sections;占位恢复带 snapshot_missing —— 全部
        // 零内容 sentinel,随 warnings 上冒由调用方记 app_log。
        Ok(outcome) => warnings.extend(outcome.warnings),
        Err(_) => warnings.push(format!("snapshot_restore_failed:{agent_id}")),
    }
}

/// 接管快照 sections → 删除式接管的删除集合(spec §8.5):「接管时已存在」
/// 的非 kaya provider/model 条目名,来自接管快照 `sections`(capture 时已
/// 剥离 kaya 命名空间条目,清单里不会出现 kaya-switch / kaya,误删无门)。
/// kimi-code 取 `providers` / `models` 两节(Task 11);opencode 取
/// `provider` 节(Task 12 版本回退删除消费;门路径只写不删,不消费集合;
/// `enabled_providers` 原值经 unapply 显式恢复,不经删除集合)。节缺失 /
/// 非对象 → 空清单(该节无可删条目)。
fn takeover_entries_of(
    snap: &kaya_core::agents::config_snapshot::ConfigSnapshot,
) -> TakeoverEntries {
    let names = |section: &str| -> Vec<String> {
        snap.sections
            .get(section)
            .and_then(|v| v.as_ref())
            .and_then(|v| v.as_object())
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default()
    };
    match snap.agent_id.as_str() {
        "opencode" => TakeoverEntries {
            providers: names("provider"),
            models: Vec::new(),
        },
        _ => TakeoverEntries {
            providers: names("providers"),
            models: names("models"),
        },
    }
}

/// opencode 顶层 `enabled_providers` 白名单的版本阈值(spec §7.3,Task 12):
/// 官方文档快照(2026-10-18,docs/agents/opencode/config.md)已收录该键,但
/// **引入版本未经真机核验**(2026-10-19 预检裁决,保留回退分支)—— 取
/// 本仓库最早实证版本(1.18.x,2026-09-23 状态行实测,见
/// catalog_builtin.toml)作保守下限:探到 ≥ 阈值的 `opencode --version`
/// 才写门;探不到 / 更旧(含全部 0.x)一律视为「不可假定支持」→ apply 走
/// 快照后移除其它 provider 块的回退。真机核验后只需调整本常量。
const OPENCODE_ENABLED_PROVIDERS_MIN_VERSION: (u64, u64, u64) = (1, 18, 0);

/// `opencode --version` 输出 → 是否可假定支持 `enabled_providers`(纯函数,
/// 不经子进程,测试确定性)。输出缺失 / 无可解析 semver / 低于阈值 → false。
fn opencode_version_supports_enabled_providers(version_out: Option<&str>) -> bool {
    let Some(v) = version_out.and_then(first_semver) else {
        return false;
    };
    v >= OPENCODE_ENABLED_PROVIDERS_MIN_VERSION
}

/// 本机 opencode 的版本门前提探测:经 catalog 条目的 detect 声明找 bin、
/// 跑 `--version`(与 detect.rs 同一 `run_version`,有界超时,GUI app 的
/// launchd PATH 由 augmented_path 补全)。探不到(未装 / 超时 / 输出不可
/// 解析)= 「不可假定支持」→ false。
///
/// 进程内记忆(2026-10-20 最终评审 triage 2 的副作用控制 + Minor-3 修正):
/// 写前判定在「门缺失」时也要问一次版本 —— 老版本 opencode 永远不写门,
/// 于是每轮 sync 都会问 = 每轮一次子进程。
///
/// **只记「装了但版本不支持」这一稳定结论**(版本在一次运行期内不会变);
/// **探不到 / 输出不可解析不记**(未装、PATH 未就绪、超时、输出异常都是
/// 可能随后好转的瞬态 —— 早前的粘性负值会让「用户中途装好 opencode」
/// 在本会话内永远走删除式回退)。用户中途**升级** opencode 到支持版同样
/// 需要重启 kaya 才生效(版本升级是罕见动作)。
static OPENCODE_ENABLED_PROVIDERS_MEMO: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

#[cfg(test)]
thread_local! {
    /// 测试专用:钉住 opencode 版本门前提的探测结果 —— 否则「本机装没装
    /// opencode / 什么版本」会决定用例走**门路径**还是**删除式回退**,
    /// 同一条用例在开发机与 CI 上形态不同(2026-10-20 Minor-6)。
    /// **线程局部**:并行跑的其它用例读不到本线程的钉值。
    static OPENCODE_PROBE_OVERRIDE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

fn opencode_enabled_providers_supported() -> bool {
    #[cfg(test)]
    if let Some(v) = OPENCODE_PROBE_OVERRIDE.with(|c| c.get()) {
        return v;
    }
    if let Some(v) = OPENCODE_ENABLED_PROVIDERS_MEMO.get() {
        return *v;
    }
    let catalog = kaya_core::agents::catalog::load_catalog();
    let Some(entry) = catalog.agents.iter().find(|e| e.id == "opencode") else {
        return false;
    };
    let Some(bin) = kaya_core::agents::detect::find_agent_bin(entry) else {
        return false; // 未装 —— 瞬态,不记
    };
    let out = kaya_core::agents::detect::run_version(
        &bin,
        &entry.detect.version_args,
        std::time::Duration::from_secs(5),
    );
    // 输出里能解析出 semver = 版本已知(稳定结论)→ 低于阈值才记。
    let parsed = out.as_deref().and_then(first_semver);
    let supported = opencode_version_supports_enabled_providers(out.as_deref());
    if parsed.is_some() && !supported {
        // 版本已知且低于阈值 = 稳定结论(老版本永远不写门)→ 记下来,免得
        // 每轮 sync 重探一次。
        let _ = OPENCODE_ENABLED_PROVIDERS_MEMO.set(false);
    }
    supported
}

/// 文本里第一个 `主.次.修` 三元组(手工状态机扫描,语义 = catalog 的
/// `(\d+\.\d+\.\d+)` version_regex —— opencode 条目唯一声明的模式;
/// src-tauri 不引 regex,regex 仅 kaya-core 依赖)。`1.2.x` / `1.2` 这类
/// 残缺组不匹配(与正则语义一致)。
fn first_semver(text: &str) -> Option<(u64, u64, u64)> {
    let b = text.as_bytes();
    for start in 0..b.len() {
        if !b[start].is_ascii_digit() {
            continue;
        }
        let mut j = start;
        let mut nums = [0u64; 3];
        let mut ok = true;
        for (g, slot) in nums.iter_mut().enumerate() {
            let digits_start = j;
            while j < b.len() && b[j].is_ascii_digit() {
                *slot = (*slot)
                    .saturating_mul(10)
                    .saturating_add((b[j] - b'0') as u64);
                j += 1;
            }
            if j == digits_start {
                ok = false; // 该组无数字(如 1.2.x / 1.2 的第三组)
                break;
            }
            if g < 2 {
                if j >= b.len() || b[j] != b'.' {
                    ok = false; // 组间必须是点
                    break;
                }
                j += 1;
            }
        }
        if ok {
            return Some((nums[0], nums[1], nums[2]));
        }
    }
    None
}

/// spec §8.4 崩溃对账(boot):不能只依赖正常退出恢复 —— 进程被杀 / 掉电
/// 会把「已接管、快照在、配置带 kaya 标记」的孤儿现场留到下次启动。本
/// 函数在网关 boot 对账之后跑(同一 setup 尾部 spawn,见 lib.rs):
/// 枚举 `~/.kaya/agent-config-snapshots/*.json`(排除 `.bak` / `.lock`,
/// 不写死 agent 列表 —— ledger R9:Task 13 的 codex-base 由下方专段经
/// 同一 agent 侧原语处理),对**未被网关接管**的孤儿快照按同一恢复函数
/// 幂等恢复;接管中(网关启用且该 agent 绑定 via_gateway=true)的快照
/// 保持不动。
///
/// 与网关 boot 对账(full sync)的关系:sync 覆盖**有绑定**的 agent,
/// 本函数兜住 sync 够不到的 —— 无绑定 / via=false 的残留快照、codex-base
/// 这类无绑定快照、以及 crash 窗口内 sync 未完成的现场。两边对同一快照
/// 的并发恢复由 per-agent 文件锁串行化,恢复本身幂等,重复执行无害。
///
/// 恢复校验不通过 → 快照保留 + `verify_failed:<agent>` 留痕,下一 boot
/// 继续(§8.4)。全部日志零内容:只有事件名 / agent / 计数。
pub(crate) fn spawn_snapshot_boot_reconcile(app: &tauri::AppHandle) {
    // home 走单点 get_home_dir(与 setup 里 LLMState / GatewayTauriState
    // 同一来源);app 句柄仅为调用点与 spawn_gateway_boot 对称,后续若
    // 需要读 GatewayTauriState(变体互斥等)再接。
    let _ = app;
    tauri::async_runtime::spawn(async move {
        let home = match kaya_core::pty::env::get_home_dir() {
            Some(h) => h,
            None => return,
        };
        let notes = match tokio::task::spawn_blocking(move || snapshot_boot_reconcile(&home)).await
        {
            Ok(notes) => notes,
            Err(e) => vec![crate::model_library::LogNote::failure(
                "snapshot_boot_reconcile_failed",
                format!("join: {e}"),
            )],
        };
        crate::model_library::log_notes(notes).await;
    });
}

/// [`spawn_snapshot_boot_reconcile`] 的同步核心(测试直接调它,注入 home)。
/// 返回待落盘的 app_log notes(调用方负责 async 落盘)。
pub(crate) fn snapshot_boot_reconcile(home: &Path) -> Vec<crate::model_library::LogNote> {
    use kaya_core::agents::config_snapshot::OrphanRestoreReport;
    let kaya_root = home.join(".kaya");
    // 「接管中」判定(§8.4):网关期望态启用 && 该 agent 绑定 via_gateway=
    // true → 保持接管。用持久化的 enabled 旗标而非瞬态 serve 状态 —— 与
    // 网关 boot 对账同一输入源,boot 期间无竞态;ForeignOwned 变体下该
    // 旗标同样为 true,接管中的快照归活着的 owner 的收敛循环管,跳过正确。
    let gateway_enabled = kaya_core::gateway::config::load_config(home).enabled;
    // 绑定只读视图:直接读注入 home 下的库文件(read_store 不做 version
    // 守卫,损坏 / 未来版本按空绑定处理 —— 对账退化 conservative:全部
    // 按未接管恢复,绝不因库读不出而跳过恢复)。
    let bindings: std::collections::BTreeMap<String, crate::model_library::Binding> =
        gateway_enabled
            .then(|| {
                crate::model_library::read_store(&home.join(".kaya").join("model-library.json"))
                    .ok()
            })
            .flatten()
            .map(|store| crate::model_library::bindings_detail_of(&store))
            .unwrap_or_default();
    let via_true: std::collections::HashSet<String> = bindings
        .iter()
        .filter(|(_, b)| b.via_gateway == Some(true))
        .map(|(agent, _)| agent.clone())
        .collect();
    // codex-base(全局接管 base 配置,2026-10-19 全量目录 Task 13)经
    // agent 侧统一原语恢复 —— 通用枚举的裸 `restore_snapshot_merged`
    // 不含 kaya 痕迹摘除,读回必然 mismatch。接管仍活跃(网关启用 +
    // codex 绑定 via=true + 全局接管开)→ 保持不动,交给 sync 收敛。
    let codex_takeover_active = gateway_enabled
        && via_true.contains("codex")
        && bindings.get("codex").is_some_and(|b| b.global_takeover);
    let mut codex_base_warnings: Vec<String> = Vec::new();
    if !codex_takeover_active {
        let codex_home = config_home("codex", home);
        agent_config::codex_restore_base_if_needed(
            &kaya_root,
            &codex_home,
            &mut codex_base_warnings,
        );
    }
    let keep_managed = |agent_id: &str| {
        (gateway_enabled && via_true.contains(agent_id))
            // codex-base 完全由上方专段负责:接管活跃 → 保持(归 sync 收敛);
            // 不活跃 → 专段刚恢复过(或快照缺失无可恢复),通用枚举再跑一遍
            // 只会重复留痕。两种情况都跳过,避免两条恢复路径同抢一张快照。
            || agent_id == "codex-base"
    };
    // 壳层解析器:注入 home 的 per-agent 配置目录;未知 agent(如
    // codex-base)返回 None → core 回退快照自身记录的 config_path(R14)。
    let config_path_for_agent = |agent_id: &str| {
        kaya_core::agents::config::config_path_for(agent_id, &config_home(agent_id, home))
    };
    let reports: Vec<OrphanRestoreReport> =
        kaya_core::agents::config_snapshot::restore_orphaned_snapshots(
            &kaya_root,
            &keep_managed,
            &config_path_for_agent,
        );
    let warn_count: usize =
        reports.iter().map(|r| r.warnings.len()).sum::<usize>() + codex_base_warnings.len();
    let mut notes = vec![crate::model_library::LogNote::info(serde_json::json!({
        "event": "snapshot_boot_reconcile",
        "agents_scanned": reports.len(),
        "warnings": warn_count,
    }))];
    for warning in codex_base_warnings {
        notes.push(crate::model_library::LogNote::warn(serde_json::json!({
            "event": "snapshot_boot_reconcile_warning",
            "agent_id": "codex-base",
            "message": warning,
        })));
    }
    for report in reports {
        for warning in report.warnings {
            notes.push(crate::model_library::LogNote::warn(serde_json::json!({
                "event": "snapshot_boot_reconcile_warning",
                "agent_id": report.agent_id,
                "message": warning,
            })));
        }
    }
    notes
}

/// 悬空绑定的清理(2026-09-10 评审 M3;2026-10-16 Task 8 换 v2 口径):
/// 绑定目标已不可收敛(provider 不在库 / 绑定的模型被摘掉或停用 /
/// 协议不再覆盖 / legacy 载体无唯一服务模型 —— 进程被杀 / 掉电 / 早先
/// 非原子的编排留下的残渣,或一次摘掉绑定模型的 upsert)→ 该 agent 已经
/// 不是任何 (provider, model) 的投影,于是对它跑一次 un-apply 并清掉绑定;
/// 返回 (bindings 是否有改动, 快照恢复 sentinel 警告)。
///
/// 为什么不能让读路径「只清绑定、不 un-apply」:那样面板显示「没在用」而
/// agent 实际还在用已删 provider 的端点与 key —— 正是 spec §1 要消除的
/// 状态。为什么放在读路径:`agents_model_config_get` 与 `model_library_list`
/// 是用户唯一会主动触发的读;**健康用户永远不会走到这里**(绑定存在 ⟹
/// 目标存在,由写入路径在同一临界区内保证),所以「读不改写配置」的边界
/// 不受影响。
///
/// 调用方前置责任(corrupt 守卫):「provider 在库但 JSON 读不出」不属于
/// 这里的悬空 —— 调用方(`adopt_locked`)先用 `corrupt_provider_ids` 拦下
/// 指向坏 provider 的绑定,本函数只见「目标确实不在 / 确实不可收敛」。
///
/// un-apply 失败 → 保留绑定(下次再试),错误带 agent id 上抛由调用方记
/// app_log。2026-10-15(spec §4.3):un-apply 改动过配置时经
/// [`restore_after_unapply`] 把接管快照的用户原值写回,sentinel 随返回
/// 由调用方记 app_log。
pub fn reconcile_dangling_binding(
    agent_id: &str,
    home: &Path,
    providers: &[ModelProvider],
    store: &mut Map<String, Value>,
) -> Result<(bool, Vec<String>), String> {
    let Some(binding) = bindings_detail_of(store).get(agent_id).cloned() else {
        return Ok((false, Vec::new()));
    };
    if resolve_binding_target(&binding, agent_id, providers).is_some() {
        return Ok((false, Vec::new()));
    }
    let agent_home = config_home(agent_id, home);
    // 2026-10-24 review B1:悬空绑定**不等于**盘上还有 kaya 配置 —— 上一轮
    // Revoke 恢复出来的用户值就写在托管键位上。没有可撤的痕迹就不调
    // unapply(只清绑定),否则删 provider 会连带删掉用户自己的端点 / token。
    let mut changed = if kaya_trace_present(agent_id, home, &agent_home)? {
        unapply_config(agent_id, &agent_home).map_err(|e| format!("reconcile {agent_id}: {e}"))?
    } else {
        false
    };
    // kaya 自有产物(启动隔离文件)与用户配置无关,任何时候都复位。
    changed |= reset_kaya_owned_artifacts(agent_id, &agent_home)?;
    let mut warnings = Vec::new();
    if changed
        || kaya_core::agents::config_snapshot::load_snapshot(&home.join(".kaya"), agent_id)
            .is_some()
    {
        restore_after_unapply(agent_id, &agent_home, &home.join(".kaya"), &mut warnings);
    }
    // 2026-10-21 review Important-2(a):绑定在**读路径**被清后 sync_agent
    // 再也不会为该 agent 跑,陈旧诊断随绑定一并摘除。
    clear_projection_diag(agent_id);
    Ok((clear_binding(store, agent_id), warnings))
}

/// 显式解绑的 un-apply 步骤:移除某个 agent 配置里 kaya 托管的部分
/// (`unapply_config` 幂等),不动绑定与库 —— 绑定由调用方在成功后清除,
/// 失败保留绑定待下次重试。返回 (是否真的改动过配置, 快照恢复 sentinel
/// 警告)—— 2026-10-15(spec §4.3):改动过配置时经
/// [`restore_after_unapply`] 把接管快照的用户原值写回。
pub fn unapply_agent(agent_id: &str, home: &Path) -> Result<(bool, Vec<String>), String> {
    let agent_home = config_home(agent_id, home);
    // 2026-10-24 review B1:同 `reconcile_dangling_binding` —— 显式解绑只清
    // 绑定,盘上没有 kaya 形状痕迹(上一轮 Revoke 已把用户值写回)时不动配置。
    let mut changed = if kaya_trace_present(agent_id, home, &agent_home)? {
        unapply_config(agent_id, &agent_home).map_err(|e| format!("unbind {agent_id}: {e}"))?
    } else {
        false
    };
    // kaya 自有产物(启动隔离文件)与用户配置无关,任何时候都复位。
    changed |= reset_kaya_owned_artifacts(agent_id, &agent_home)?;
    let mut warnings = Vec::new();
    if changed
        || kaya_core::agents::config_snapshot::load_snapshot(&home.join(".kaya"), agent_id)
            .is_some()
    {
        restore_after_unapply(agent_id, &agent_home, &home.join(".kaya"), &mut warnings);
    }
    Ok((changed, warnings))
}

// ---------------------------------------------------------------------------
// §3.3 收敛(sync)
// ---------------------------------------------------------------------------

/// 一次收敛对单个 agent 做了什么(`Unchanged` = 已经是目标状态,一个字都
/// 没写;`Skipped` = 无绑定(或 §17.4 的「kaya 痕迹不在」落点),完全不碰;
/// `Conflict` = §17.4 漂移裁决的冲突待裁决态:配置被外部部分改动,不覆盖、
/// 不改回,只留痕;`Failed` = 这个 agent 单独失败,其余 agent 照常处理 ——
/// 见模块头 M1)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncAction {
    Applied,
    Unapplied,
    Unchanged,
    Skipped,
    /// §17.4:网关形态配置仍带 kaya 标记但值被外部改动 —— 冲突待裁决,
    /// 等用户显式「重新接入」。配置零写盘、绑定不动。
    Conflict,
    /// 读 / 写该 agent 的配置或 keychain 失败,消息已带 agent id 前缀。
    /// 携带消息而不是只留一个标记:调用方(命令层)直接拿它记 app_log,
    /// 不必再去别处找失败原因。
    Failed(String),
}

impl SyncAction {
    /// app_log 里的稳定取值(不要改 —— 排查脚本按它 grep)。
    pub fn label(&self) -> &'static str {
        match self {
            SyncAction::Applied => "applied",
            SyncAction::Unapplied => "unapplied",
            SyncAction::Unchanged => "unchanged",
            SyncAction::Skipped => "skipped",
            SyncAction::Conflict => "conflict",
            SyncAction::Failed(_) => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentSyncOutcome {
    pub agent_id: String,
    pub action: SyncAction,
    /// 写入成功但**不致命**的警告(2026-09-12:codex 的模型 catalog 生成
    /// 被跳过等)—— 命令层把每条写成 warn 级 app_log(tag models),不再让
    /// 「面板显示使用中、模型却找不到」没有任何排查信号。
    pub warnings: Vec<String>,
    /// sync 过程中产出的结构化 app_log notes(2026-10-21 review 阻塞修复:
    /// `gateway_projection_excluded` 等)—— 由 `sync_locked` 抽干并入既有
    /// LogNote 管道落盘。此前该 note 在 `sync_agent` 里裸构造后丢弃,永远
    /// 不落盘。(`Eq` 因 `serde_json::Value` 载荷不可 derive 而摘除;无
    /// 整值比较调用点,字段级比较不受影响。)
    pub(crate) notes: Vec<crate::model_library::LogNote>,
}

impl AgentSyncOutcome {
    /// 失败消息(非 Failed → None)。
    pub fn error(&self) -> Option<&str> {
        match &self.action {
            SyncAction::Failed(message) => Some(message),
            _ => None,
        }
    }
}

/// 把库的当前状态收敛到四个 agent 的配置文件,返回 (逐 agent 结果,
/// bindings 是否有改动 —— provider 被删 / 绑定模型被摘掉时会清绑定,调用方
/// 据此落盘)。
///
/// 逐 agent 判定(§3.3 + 2026-10-14 严格边界;2026-10-16 Task 8 换
/// provider+model):
///
/// - 无绑定 → `Skipped`,不读不写这个 agent 的任何文件;
/// - 绑定目标可解析([`resolve_binding_target`]:provider 在库 + 绑定模型
///   启用且覆盖协议 + 该协议端点可解析)→ 期望态由 [`expected_form`]
///   给出(**网关形态 | Revoke**,§14.1;直连期望态已消除,真实 base_url /
///   key 永不落 agent 配置):
///   - 网关形态:与配置文件当前值(get_status 的 base_url / model +
///     `current_api_key` 的明文 key)逐项比对,全同 → `Unchanged`(**一个字
///     都不写盘**,不制造 .bak);有差异 → `apply_config` → `Applied`;
///   - Revoke:`unapply_config` 撤除 kaya 标记键(幂等,不动用户自有
///     配置),有改动 → `Unapplied`,零改动 → `Unchanged`;kaya 痕迹全无
///     且非 force → `Skipped`(不把配置加回去);
/// - 绑定目标不可解析(provider 已删 / 绑定模型被摘掉或**停用** /
///   模型 protocols 不再覆盖 / 该协议端点已被摘掉或停用 —— `enabled ==
///   false` 视同摘掉,2026-09-18 E53/E52b;模型级悬空 = 2026-10-16
///   review 移交 b)→ `unapply_config`(返回是否真的改动过 →
///   `Unapplied` / `Unchanged`),并清掉绑定。
/// - 单个 agent 出错 → `Failed(msg)`;绑定**保留**(下次运行重试),其余
///   agent 照常处理(M1)。
///
/// `mode`:网关 sync 三态(§15.3,壳层在 STORE_LOCK 外装配):
/// `Disabled` = Revoke 期望态收敛(网关关停 / 退出写回 / boot 对账的
/// 「撤除 kaya 托管配置」就是同一函数在 Disabled 下的自然产物);
/// `Active` = 网关期望态(via=true 的绑定写网关形态,其余落 Revoke);
/// `ForeignOwned` = **整个收敛循环跳过**(§14.5:活异 variant 持有时
/// 本进程不参与写 agent 配置 —— 全 Skipped、零配置写、零 sync 侧绑定
/// 变更;库文件的 CRUD / bindings 落盘不受影响,互斥归 STORE_LOCK)。
///
/// `force_apply`(§17.4):显式用户动作(Bind / 重新接入)的目标 agent ——
/// 绕过「kaya 痕迹不在 → Skipped」落点与漂移三态裁决,直接按期望形态
/// 写配置;其余触发点(List / Upsert / Delete / 启停翻转 / boot 对账)
/// 一律 None。
pub fn sync_agents(
    home: &Path,
    providers: &[ModelProvider],
    store: &mut Map<String, Value>,
    keys: &mut dyn KeyStore,
    mode: &GatewaySyncMode,
    force_apply: Option<&str>,
) -> (Vec<AgentSyncOutcome>, bool) {
    sync_agents_with(
        home,
        providers,
        store,
        keys,
        agent_config::codex_catalog_covers,
        agent_config::codex_catalog_metadata_covers,
        mode,
        force_apply,
    )
}

/// [`sync_agents`] 的可注入变体(2026-10-06):codex catalog 健康判定现在
/// 会 detect codex 二进制(「先绑模型、后装 codex」自愈),测试结果不能
/// 随机器装没装 codex 漂移,测试经 `catalog_covers` / `metadata_covers` 分别注入固定判定。
/// §18.7(2026-10-14)起第三参带期望的扩列 alias slug 清单:catalog 必须
/// 同时覆盖目标 model 与全部 extra slug 才算 in sync。
pub(crate) fn sync_agents_with(
    home: &Path,
    providers: &[ModelProvider],
    store: &mut Map<String, Value>,
    keys: &mut dyn KeyStore,
    catalog_covers: fn(&Path, &str, &[String]) -> bool,
    metadata_covers: fn(&Path, &[CatalogProjectionRow]) -> bool,
    mode: &GatewaySyncMode,
    force_apply: Option<&str>,
) -> (Vec<AgentSyncOutcome>, bool) {
    // §14.5(T10 review 收口):活异 variant 持有 → 跳过整个逐 agent 收敛
    // 循环,等效全 Skipped。outcomes 仍按全量四家产出(形状与正常路径一致,
    // 全 Skipped 不产出任何 note;Bind 目标 agent 的错误上冒路径找不到
    // Failed  outcome 时保持 Ok —— 该 agent 的收敛由 owner 的循环负责)。
    if matches!(mode, GatewaySyncMode::ForeignOwned) {
        return (
            SUPPORTED_AGENT_IDS
                .iter()
                .map(|agent_id| AgentSyncOutcome {
                    agent_id: agent_id.to_string(),
                    action: SyncAction::Skipped,
                    warnings: Vec::new(),
                    notes: Vec::new(),
                })
                .collect(),
            false,
        );
    }
    let gateway = mode.active();
    // 2026-10-19(全量目录 Task 9):全量候选投影的凭据前提。网关在跑时
    // 用快照的每 provider 判定(壳层从内存路由快照归并,零额外 keychain);
    // 网关未运行时为 `None`(= **凭据状态未知**,2026-10-21 final fix wave
    // · review I1)—— sync_agent 内部只对**绑定 provider** 做一次
    // `credential_inputs`,其余 provider 保守跳过(不写无法担保的行),且
    // 诊断**不记** `CredentialNotReady`(凭据从未被检查过)。
    let credential_ready: Option<HashSet<String>> =
        gateway.and_then(|g| g.credential_ready.clone());
    let bindings: BTreeMap<String, Binding> = bindings_detail_of(store);
    // 2026-10-07 发版 review R1(2026-10-16 Task 8 v2 平移 + review 移交 a
    // 补强):绑定指向**坏 provider**(读不进 ModelProvider 的原始 JSON,被
    // providers_of 跳过)时,下方 sync_agent 的 None 分支会把「provider 在但
    // 读不出」误当「provider 不在库」un-apply + 清绑定 —— 用户修好 JSON 后
    // provider 回来了,绑定与 kaya 托管配置却没了。与 adopt_locked 的
    // reconcile 守卫同口径:跳过不动(绑定保留、配置不碰),留痕由编排层
    // adopt 阶段的 warn note 负责。`corrupt_provider_ids` 同时收坏 provider
    // 的 `id` 与 `legacy_entry_id`,legacy 载体绑定(装 `m_` id)同样被护住。
    let corrupt_ids = crate::model_library::corrupt_provider_ids(store);
    let mut outcomes = Vec::with_capacity(SUPPORTED_AGENT_IDS.len());
    let mut bindings_changed = false;

    for agent_id in SUPPORTED_AGENT_IDS {
        let Some(binding) = bindings.get(agent_id).cloned() else {
            outcomes.push(AgentSyncOutcome {
                agent_id: agent_id.to_string(),
                action: SyncAction::Skipped,
                warnings: Vec::new(),
                notes: Vec::new(),
            });
            continue;
        };
        if corrupt_ids.contains(&binding.provider_id) {
            outcomes.push(AgentSyncOutcome {
                agent_id: agent_id.to_string(),
                action: SyncAction::Skipped,
                warnings: Vec::new(),
                notes: Vec::new(),
            });
            continue;
        }
        // 2026-10-21:sync_agent 的结构化 notes(如 gateway_projection_excluded)
        // 挂进 outcome,随 sync_locked 的 LogNote 管道落盘;Err 路径同样带
        // 出已产出的 notes(不得因单 agent 失败丢掉已发生的留痕)。
        let mut agent_notes = Vec::new();
        let (action, warnings) = match sync_agent(
            agent_id,
            home,
            providers,
            &credential_ready,
            &binding,
            keys,
            catalog_covers,
            metadata_covers,
            gateway,
            force_apply == Some(agent_id),
            &mut agent_notes,
        ) {
            Ok((action, warnings, cleared, via_update, managed_update)) => {
                if cleared {
                    bindings_changed |= clear_binding(store, agent_id);
                }
                // §17.4 主动取消:漂移裁决把 via_gateway 落 false(配置零
                // 写盘,只改库文件),调用方据 bindings_changed 落盘。
                if let Some(via) = via_update {
                    bindings_changed |= set_via_gateway(store, agent_id, via);
                }
                // 2026-10-15 round-3:apply / 撤除 / 主动取消的托管标志
                // 回写(语义见 Binding::kaya_managed)。
                if let Some(managed) = managed_update {
                    bindings_changed |=
                        crate::model_library::set_kaya_managed(store, agent_id, managed);
                }
                (action, warnings)
            }
            Err(e) => (SyncAction::Failed(e), Vec::new()),
        };
        outcomes.push(AgentSyncOutcome {
            agent_id: agent_id.to_string(),
            action,
            warnings,
            notes: agent_notes,
        });
    }
    (outcomes, bindings_changed)
}

/// 配置当前值(status 的 base_url / model + 明文 key)与一份期望 args 是否
/// 逐项全等(trim 后逐字比较;`clear_api_key` 时期望「无凭据」)。sync 的
/// Unchanged 判定与 §17.4「kaya 托管直连形态」判定共用这一份口径。
fn values_match(
    status: &ModelConfigStatus,
    current_key: Option<&str>,
    args: &ModelConfigApplyArgs,
) -> bool {
    let expected_key = if args.clear_api_key {
        None
    } else {
        Some(args.api_key.as_str())
    };
    status
        .base_url
        .as_deref()
        .is_some_and(|v| same_value(v, &args.base_url))
        && status
            .model
            .as_deref()
            .is_some_and(|v| same_value(v, &args.model))
        && match (current_key, expected_key) {
            (Some(cur), Some(exp)) => same_value(cur, exp),
            (None, None) => true,
            _ => false,
        }
}

/// spec §5.1(G3):apply 写后的读回校验。status 与明文 key 都重新读盘
/// (与 sync_agent pre-check 同源:`get_status` + `current_api_key`),先过
/// [`values_match`],再过第二维 catalog / 显示面覆盖判定(与 sync_agent 的
/// `catalog_in_sync` 同一 match 口径,codex 经注入的 slug 与 metadata covers,
/// claude-code 走 `claude_picker_covers`)。
/// `current_key` 是调用方 apply 前读到的 key,仅在写后重读拿不到时作兜底
/// —— 动机是容忍写后读盘的瞬时失败:该调用路径恒有 placeholder key,
/// 一次读盘抖动不该把成功的 apply 误判成 verify_failed。status 读不出 →
/// false(无法证实一致,交给重试 / Failed 路径裁决)。
/// `codex_sync_model_catalog` 显式约定：找不到二进制 / 执行失败 / 输出非 JSON /
/// 缺 donor 条目属于非致命增强警告（`kaya.config.toml` 主配置本身可用）。磁盘写盘或
/// 序列化失败仍走读回重试与 `verify_failed`。
fn codex_catalog_donor_unavailable(warnings: &[String]) -> bool {
    warnings.iter().any(|w| {
        matches!(
            w.as_str(),
            "agent_model_catalog_warning:no_binary"
                | "agent_model_catalog_warning:run_failed"
                | "agent_model_catalog_warning:not_json"
                | "agent_model_catalog_warning:no_donor"
        )
    })
}

#[cfg(test)]
fn readback_ok(
    agent_id: &str,
    agent_home: &Path,
    args: &ModelConfigApplyArgs,
    current_key: Option<&str>,
    catalog_covers: fn(&Path, &str, &[String]) -> bool,
    metadata_covers: fn(&Path, &[CatalogProjectionRow]) -> bool,
) -> bool {
    readback_ok_with_catalog_degraded(
        agent_id,
        agent_home,
        args,
        current_key,
        catalog_covers,
        metadata_covers,
        false,
    )
}

fn readback_ok_with_catalog_degraded(
    agent_id: &str,
    agent_home: &Path,
    args: &ModelConfigApplyArgs,
    current_key: Option<&str>,
    catalog_covers: fn(&Path, &str, &[String]) -> bool,
    metadata_covers: fn(&Path, &[CatalogProjectionRow]) -> bool,
    allow_missing_codex_catalog: bool,
) -> bool {
    let Ok(status) = get_status(agent_id, agent_home) else {
        return false;
    };
    let fresh_key = current_api_key(agent_id, agent_home);
    if !values_match(&status, fresh_key.as_deref().or(current_key), args) {
        return false;
    }
    match agent_id {
        "codex" => {
            // 全量投影口径(Task 13):catalog 必须覆盖全部投影行 alias;
            // 全局接管写 base 的轮次,base 也必须是 kaya 形态(apply 声称
            // 写成了而 base 没写进去 → 读回不一致 → 重试 / verify_failed)。
            // 若本轮 apply 明确报告 codex CLI donor 不可用（非致命增强警告），
            // 仍须通过主配置值、reasoning effort、disabled header 与 base 接管校验，
            // 仅豁免 catalog 文件本身未生成/未刷新。
            let slugs: Vec<String> = args
                .catalog_models
                .iter()
                .map(|row| row.alias.clone())
                .collect();
            let profile_path = config_path_for("codex", agent_home);
            let base_path = agent_home.join(CODEX_BASE_CONFIG_FILE);
            let catalog_ok = catalog_covers(agent_home, &args.model, &slugs)
                && metadata_covers(agent_home, &args.catalog_models);
            let catalog_satisfied = catalog_ok
                || (allow_missing_codex_catalog
                    && agent_config::codex_profile_effort_covers(agent_home, &args.catalog_models)
                    && profile_path
                        .as_deref()
                        .is_some_and(agent_config::codex_kaya_catalog_pointer_absent)
                    && (!args.codex_base_takeover
                        || agent_config::codex_kaya_catalog_pointer_absent(&base_path)));
            catalog_satisfied
                && (agent_config::gateway_alias_entry_id(&args.base_url, &args.model).is_none()
                    || agent_config::codex_profile_takeover_disabled_header_covers(agent_home))
                && (!args.codex_base_takeover
                    || (agent_config::codex_base_has_kaya_marks(
                        &agent_home.join(kaya_core::agents::config::CODEX_BASE_CONFIG_FILE),
                    ) && agent_config::codex_base_takeover_header_covers(
                        &agent_home.join(kaya_core::agents::config::CODEX_BASE_CONFIG_FILE),
                    )))
        }
        // 2026-10-19(全量目录 Task 10):claude 的读回校验按全量投影做
        // 精确集合判定(catalog_extra 不再参与 claude)。
        "claude-code" => agent_config::claude_picker_covers(
            agent_home,
            &args.model,
            args.model_display.as_deref(),
            &args.catalog_models,
        ),
        // 2026-10-20(最终评审 triage 2):kimi / opencode 补第二维读回 ——
        // 与 claude / codex 同构。此前 `_ => true` 让这两家只校验端点值,
        // 用户删掉 / 改坏 picker 里的条目(残留死别名 → 网关 400)不会被发现,
        // 也不会自愈重写。
        "kimi-code" => agent_config::kimi_models_covers(
            agent_home,
            &args.model,
            &args.default_alias,
            &args.catalog_models,
        ),
        "opencode" => agent_config::opencode_models_covers(
            agent_home,
            &args.model,
            &args.catalog_models,
            // 写后读回:本轮确实接管(快照可用)时门必须恰好是 ["kaya"];
            // 未接管(降级)时门可能是用户自有值 → 不参与判定。
            if !args.enabled_providers_supported {
                agent_config::OpencodeGateCheck::NotApplicable
            } else if args.takeover_entries.is_some() {
                agent_config::OpencodeGateCheck::MustBeKaya
            } else {
                agent_config::OpencodeGateCheck::NotApplicable
            },
        ),
        _ => true,
    }
}

/// §17.4 漂移裁决的分类(sync_agent 写路径与 `is_drift_conflict` 只读路径
/// 共用同一份判定,防两处漂移)。调用前提:网关期望态 + 值与期望不一致
/// (values_in_sync == false)。
enum GatewayDrift {
    /// 网关形态形状(loopback + `kaya/<别名>` + 占位 token,自描述;别名
    /// 后缀段 entry_id / slug 两种形态都算,这里只看形状不做条目归一)
    /// 或 kaya 托管直连形态(标记在 + 端点值与绑定 (provider, model)
    /// 的解析一致)→ 静默收敛。
    Managed,
    /// kaya 标记完整移除 → 主动取消(spec §17.4 钉死口径;标记还在就永远
    /// 到不了这里)。用户删 kaya 托管块后配回自己供应商(端点值都在)同样
    /// 是主动取消 —— Revoked 分支本就零写盘,用户自建配置不会被碰
    /// (review R1 Important-2 收窄)。
    Revoked,
    /// 其余(标记还在、值被外部改动;含标记残缺)→ 冲突待裁决。
    Conflict,
}

/// **受管键面「删了能恢复」判定**(2026-10-20 最终评审 I-1 的同款契约,
/// 覆盖 claude `env.ANTHROPIC_API_KEY` 之外的受管标量键:claude 的
/// `env.ANTHROPIC_BASE_URL` / `env.ANTHROPIC_MODEL` / `model`、kimi 的
/// `default_model`、opencode 的 `model` —— 这些键被接管**覆写**成网关形态,
/// 若原值无法写回,就是不可恢复的数据损失(§8.6「删了恢复不了就不删」的
/// 覆写版;复核方的同型问题:base_url 与 default_model 同样要纳入)。
///
/// 每个将覆写的键必须在原快照中有同值,或属于可证明的 kaya 写入值。
/// 模型别名按 kaya 命名空间识别;端点只认本轮网关 URL 或快照记录的
/// last_applied_base_url。旧直连兼容须同时匹配真实标记、端点和模型。
/// 任一键无法恢复时整面降级,只写 kaya 命名空间并留痕。

fn managed_keys_restorable(
    agent_id: &str,
    home: &Path,
    expected_base_url: &str,
    expected_model: &str,
    gateway_base_url: &str,
) -> bool {
    let agent_home = config_home(agent_id, home);
    let Some(cfg) = kaya_core::agents::config::config_path_for(agent_id, &agent_home) else {
        return false;
    };
    let legacy_direct = has_kaya_marker(agent_id, home).unwrap_or(false)
        && get_status(agent_id, &agent_home).is_ok_and(|s| {
            s.base_url
                .as_deref()
                .is_some_and(|v| same_value(v, expected_base_url))
                && s.model
                    .as_deref()
                    .is_some_and(|v| same_value(v, expected_model))
        });
    let evidence = kaya_core::agents::config_snapshot::load_snapshot(&home.join(".kaya"), agent_id);
    let last_applied_base_url = evidence
        .as_ref()
        .and_then(|snapshot| snapshot.last_applied_base_url.as_deref());
    let last_applied_values = evidence
        .as_ref()
        .map(|snapshot| snapshot.last_applied_values.clone())
        .unwrap_or_default();
    managed_key_overwrite_ok(
        agent_id,
        &cfg,
        &home.join(".kaya"),
        |path, v| {
            if path.ends_with("BASE_URL") {
                let current = v.as_str();
                current == Some(gateway_base_url)
                    || last_applied_base_url.is_some_and(|old| current == Some(old))
            } else if last_applied_values
                .get(path)
                .is_some_and(|old| v.as_str() == Some(old.as_str()))
            {
                // 思考能力 / effort 等没有形状可识别的受管值:只认上一轮
                // 明确写入并读回通过的同一值。
                true
            } else {
                agent_config::managed_value_is_kaya_owned(path, v)
            }
        },
        |path, v| {
            (!path.ends_with("BASE_URL") || legacy_direct)
                && agent_config::managed_value_is_library_expected(
                    path,
                    v,
                    expected_base_url,
                    expected_model,
                )
        },
    )
    .values()
    .all(|ok| *ok)
}

/// 逐键「可恢复性」判定(2026-10-20 最终评审缺口 1)—— 接上 core 的
/// [`overwritten_managed_key_paths`](kaya_core::agents::config_snapshot):
/// 对**每个将被覆写的受管键**(端点 / 模型指针类)判定:
/// - 盘上无该键 → 允许(没有值可丢);
/// - 快照里存着**同一个值** → 允许(覆写后能写回);
/// - 当前值是可证明的 kaya 写入值(端点精确记录 / kaya 别名)→ 允许(那不是用户值,
///   见 `agent_config::managed_value_is_kaya_owned`);
/// - 其余(快照里没有该原值:capture 失败 / 占位快照 / **用户在此后新增或
///   修改**了该键)→ **不允许**:覆写了写不回来 = 不可恢复的数据损失
///   (与 Revoke 写回同口径 —— 快照里没原值,Revoke 也写不回来)。
///
/// **面级聚合语义**(调用方 `managed_keys_restorable` 用 `.values().all()`
/// 收敛成 agent 级一个 bool):一键不可恢复 ⇒ 整个 agent 降级(不覆写
/// 任何受管键 + 留痕)。这是**有意的保守**选择:半覆写(端点换了、模型
/// 指针没换)会让 agent 指着一个它不认识的端点。代价:一个无关键不可
/// 恢复会连累同 agent 的其它键一起不写(留痕会告诉用户为什么)。
///
/// `cfg_path` 显式传入而非由 `config_path_for(agent_id)` 派生:codex 的
/// base 面(`~/.codex/config.toml`)不是 profile 文件,`config_path_for`
/// 解析不出来 —— base 面走同一个函数、传自己的路径。
fn managed_key_overwrite_ok(
    agent_id: &str,
    cfg_path: &Path,
    kaya_root: &Path,
    is_kaya_owned: impl Fn(&str, &serde_json::Value) -> bool,
    is_library_expected: impl Fn(&str, &serde_json::Value) -> bool,
) -> std::collections::BTreeMap<String, bool> {
    let mut out = std::collections::BTreeMap::new();
    let paths = kaya_core::agents::config_snapshot::overwritten_managed_key_paths(agent_id);
    if paths.is_empty() {
        return out;
    }
    let snap_keys = kaya_core::agents::config_snapshot::load_snapshot(kaya_root, agent_id)
        .map(|s| s.keys)
        .unwrap_or_default();
    let Ok(current) = kaya_core::agents::config_snapshot::extract_keys(agent_id, cfg_path) else {
        return out;
    };
    for path in paths {
        let value = current.get(path).cloned().flatten();
        let ok = match value {
            None => true,
            Some(v) => {
                snap_keys.get(path) == Some(&Some(v.clone()))
                    || is_kaya_owned(path, &v)
                    || is_library_expected(path, &v)
            }
        };
        out.insert(path.to_string(), ok);
    }
    out
}

fn classify_gateway_drift(
    agent_id: &str,
    home: &Path,
    status: &ModelConfigStatus,
    current_key: Option<&str>,
    resolved: &agent_config::ResolvedEndpointLike,
    kaya_managed: bool,
) -> Result<GatewayDrift, String> {
    let marker = has_kaya_marker(agent_id, home)?;
    let gateway_shaped = gateway_form_segment(status, current_key).is_some();
    // kaya 托管的 legacy 直连形态(严格边界前的接入 / 写回往返残留):标记在
    // + 端点值与绑定 (provider, model) 一致。2026-10-14 严格边界后 kaya
    // 不再新写直连配置,
    // 但盘上的存量直连配置在**网关期望态**下仍属内部漂移 —— 判 Managed
    // 静默迁网关(不算外部改动);在非网关期望态(Revoke)下它走 un-apply
    // 撤除,根本到不了本分类器。key 维度不看:legacy 直连形态下 key 轮换 /
    // 后补本就由 sync 例行收敛(既有「打回」语义),不构成外部改动的证据。
    let kaya_direct_form = marker
        && status
            .base_url
            .as_deref()
            .is_some_and(|v| same_value(v, &resolved.base_url))
        && status
            .model
            .as_deref()
            .is_some_and(|v| same_value(v, &resolved.model));
    if gateway_shaped || kaya_direct_form {
        return Ok(GatewayDrift::Managed);
    }
    // §17.4 钉死:标记完整移除 = 主动取消(不再要求端点值 / 凭据也缺席
    // —— 用户删掉 kaya 块 + 配回自己供应商正是最典型的取消形态)。
    // 2026-10-15 发版 review round-3(严重):前提收窄为「kaya 认为自己
    // 在管」(`Binding::kaya_managed`)—— kaya 自己的撤除(停网关 / 退出
    // 写回 / 无 key Revoke)在文件层面同样是「无标记」,没有 flag 时会被
    // 误判成用户取消,重启 / 关开往返后 via 被打成 false、agent 静默断连。
    // flag false(含存量 None)→ kaya 未在管 → Managed 接回自愈。
    if !marker {
        return Ok(if kaya_managed {
            GatewayDrift::Revoked
        } else {
            GatewayDrift::Managed
        });
    }
    Ok(GatewayDrift::Conflict)
}

/// §17.5(2026-10-14):面板「外部已修改」徽标的数据源 —— **只读**复算
/// 裁决(零写盘、零库变更),当前是否冲突态。与 sync_agent 的冲突分支同一
/// 判定口径(classify_gateway_drift)。无绑定路径不调用本函数;非网关期望态
/// (via != true / 网关未启用 / 无可用凭据 / claude_direct 排除 → Revoke)/
/// 读盘失败 / 值全同 → false(徽标只在冲突时亮,读不出来不亮)。
///
/// 2026-10-21(final fix wave · M8):本函数**只读** —— 不写投影诊断注册表
/// (诊断由 sync_agent 独占登记),投影也只算一次(与 sync_agent 同口径)。
pub(crate) fn is_drift_conflict(
    agent_id: &str,
    home: &Path,
    binding: &Binding,
    providers: &[ModelProvider],
    keys: &mut dyn KeyStore,
    gateway: Option<&GatewaySnapshot>,
) -> bool {
    let via_gateway = binding.via_gateway;
    let kaya_managed = binding.kaya_managed == Some(true);
    (|| {
        let gateway = gateway?;
        let (provider, model) = resolve_binding_target(binding, agent_id, providers)?;
        let ep = resolved_endpoint(provider, agent_id)?;
        let resolved = agent_config::ResolvedEndpointLike {
            base_url: ep.base_url,
            model: model.id.clone(),
        };
        let (real_key, oauth_token_present) = credential_inputs(provider, keys).ok()?;
        let has_credential =
            has_usable_credential(provider, real_key.as_deref(), oauth_token_present);
        if !gateway_form_applies(agent_id, gateway, has_credential, via_gateway) {
            return None;
        }
        // 2026-10-19(Task 9):与 sync_agent 同一份全量候选投影(徽标只看
        // 「网关形态是否成立」;绑定行不可服务 → expected_form 落 Revoke →
        // 不亮)。
        //
        // 2026-10-21(final fix wave · M8):投影**只算一次** —— 徽标路径
        // 与 sync_agent 同口径(同一入口 `project_for_agent`),但本函数是
        // **只读**复算(spec §17.5):不再写投影诊断注册表(读路径带写副作用
        // 是陷阱:注册表会随只读调用漂移,且与 sync 的登记互相覆盖)。
        // 诊断由 sync_agent 独占登记。
        let (catalog_models, _diag) = project_for_agent(
            providers,
            agent_id,
            &provider.id,
            &model.id,
            &gateway.credential_ready,
            has_credential,
            binding.only_bound_model,
        );
        // 已过 gateway_form_applies → 必为网关形态(token 缺失的防御 Err
        // 同样落 None = 不亮徽标)。
        let args = match expected_form(
            agent_id,
            provider,
            model,
            real_key,
            oauth_token_present,
            Some(gateway),
            via_gateway,
            catalog_models,
        )
        .ok()?
        {
            ExpectedForm::Gateway(args) => args,
            ExpectedForm::Revoke => return None,
        };
        let agent_home = config_home(agent_id, home);
        let status = get_status(agent_id, &agent_home).ok()?;
        let current_key = current_api_key(agent_id, &agent_home);
        if values_match(&status, current_key.as_deref(), &args) {
            return Some(false);
        }
        Some(matches!(
            classify_gateway_drift(
                agent_id,
                home,
                &status,
                current_key.as_deref(),
                &resolved,
                kaya_managed,
            ),
            Ok(GatewayDrift::Conflict)
        ))
    })()
    .unwrap_or(false)
}

/// §17.4 冲突 warn 的迁移闸(review R1 Important-1;对齐 no-key warn 的
/// 「只在状态迁移时携带」纪律 —— agent-52 复审 Minor-1 同款):冲突是
/// 稳定态,存续期间每次 `mutate_library`(含只读 List)都追加 warn 会
/// 日志膨胀。latch 记录「当前处于冲突态」的 (agent, home)——只在非冲突
/// → 冲突的那一轮携带 `drift_conflict` 警告;迁出(收敛 / 取消 / 解绑 /
/// 条目不可解析)即清。进程重启后首轮回迁再记一次(可接受,与 boot
/// reconcile 日志同级)。纯内存态,不落盘;`is_drift_conflict` 只读路径
/// 不碰它(不记日志)。
static CONFLICT_LATCH: std::sync::Mutex<std::collections::BTreeSet<(String, PathBuf)>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// 进入冲突态:返回 true = 本轮是「非冲突 → 冲突」的迁移(调用方只在这时
/// 携带 `drift_conflict` 警告);已在冲突态 → false(稳定态不再重复记)。
fn conflict_latch_enter(agent_id: &str, home: &Path) -> bool {
    CONFLICT_LATCH
        .lock()
        .unwrap()
        .insert((agent_id.to_string(), home.to_path_buf()))
}

/// 迁出冲突态(任何非冲突归宿都清:Unchanged / 收敛 / 主动取消 /
/// un-apply)。幂等。
fn conflict_latch_exit(agent_id: &str, home: &Path) {
    CONFLICT_LATCH
        .lock()
        .unwrap()
        .remove(&(agent_id.to_string(), home.to_path_buf()));
}

// ---------------------------------------------------------------------------
// 投影诊断注册表(2026-10-20 批次一 Task 5,spec §5.2)
// ---------------------------------------------------------------------------

/// 投影诊断注册表(agent_id → 最近一次 sync 计算的 [`ProjectionDiag`]):
/// sync 期望态计算处登记 → `gateway_get_status` 全量读出 → 前端
/// `Agents` 详情页与 `SettingsModels` 详情页按 agent 过滤渲染。纯内存,
/// 随进程生命周期;不落盘(诊断是瞬时态,重启后首轮 sync 重算即可)。
static PROJECTION_DIAGS: std::sync::OnceLock<
    parking_lot::RwLock<std::collections::BTreeMap<String, ProjectionDiag>>,
> = std::sync::OnceLock::new();

fn projection_diags_cell(
) -> &'static parking_lot::RwLock<std::collections::BTreeMap<String, ProjectionDiag>> {
    PROJECTION_DIAGS.get_or_init(Default::default)
}

/// sync 消费点(`sync_agent`)登记一次投影诊断。
/// 返回 `true` = 相对上次该 agent 的诊断发生了变化(调用方据此发 app_log
/// `gateway_projection_excluded` info,**只记计数与 reason 分布**,不记
/// 模型 id 清单 —— 与审计零内容口径一致)。
///
/// 2026-10-21(final fix wave · M8):**只有 sync_agent 登记** —— 只读
/// 复算路径(`is_drift_conflict`)不再写本注册表(读路径带写副作用是
/// 陷阱:注册表会被只读调用改写,诊断就不再代表「最近一次 sync」)。
pub(crate) fn record_projection_diag(agent_id: &str, diag: ProjectionDiag) -> bool {
    let cell = projection_diags_cell();
    let mut guard = cell.write();
    let changed = match guard.get(agent_id) {
        Some(prev) => !projection_diag_equal(prev, &diag),
        None => true,
    };
    if changed {
        guard.insert(agent_id.to_string(), diag);
    }
    changed
}

/// `gateway_get_status` 的全量读口(克隆出去,不持锁出 fn)。
pub(crate) fn all_projection_diags() -> std::collections::BTreeMap<String, ProjectionDiag> {
    projection_diags_cell().read().clone()
}

/// 摘除某 agent 的诊断条目(2026-10-21 review Important-2):注册表原先
/// 只有写入没有移除,两条路径会让**陈旧诊断**挂到进程结束 ——
/// (a) agent 解绑 / 绑定被清(`LibraryOp::Unbind` / 悬空收敛)后
/// `sync_agent` 再也不会为它跑,旧诊断留在注册表里;
/// (b) 绑定目标不可解析时 `sync_agent` 在 `record_projection_diag`
/// **之前**早退,描述已删 provider 的旧诊断同样留着。
/// 凡「该 agent 的绑定不再存在 / 不再可解析」的归宿都要调本函数。幂等。
pub(crate) fn clear_projection_diag(agent_id: &str) {
    projection_diags_cell().write().remove(agent_id);
}

/// 诊断相等比较(含展示名,忽略 ProjectionExclusion 顺序):
/// provider 改名后也要刷新 UI,不能一直保留旧诊断对象。
/// 四类迁移都被 app_log 捕捉。
fn projection_diag_equal(a: &ProjectionDiag, b: &ProjectionDiag) -> bool {
    if a.included != b.included
        || a.included_by_provider != b.included_by_provider
        || a.excluded.len() != b.excluded.len()
        || a.authoritative != b.authoritative
    {
        return false;
    }
    // ProjectionExclusionReason 没有派生 Ord,自己用 reason 的 wire 字符串
    // 做排序键。
    let mut a_sorted: Vec<(&str, &str, &str, &str)> = a
        .excluded
        .iter()
        .map(|e| {
            (
                e.provider_id.as_str(),
                e.provider_name.as_str(),
                e.model_id.as_str(),
                exclusion_reason_str(e.reason),
            )
        })
        .collect();
    let mut b_sorted: Vec<(&str, &str, &str, &str)> = b
        .excluded
        .iter()
        .map(|e| {
            (
                e.provider_id.as_str(),
                e.provider_name.as_str(),
                e.model_id.as_str(),
                exclusion_reason_str(e.reason),
            )
        })
        .collect();
    a_sorted.sort();
    b_sorted.sort();
    a_sorted == b_sorted
}

/// `ProjectionExclusionReason` → 与 `serde(rename_all = "snake_case")` 同
/// 形态的稳定字符串(注册表比较用,不进 IPC)。
fn exclusion_reason_str(reason: ProjectionExclusionReason) -> &'static str {
    match reason {
        ProjectionExclusionReason::CredentialNotReady => "credential_not_ready",
        ProjectionExclusionReason::NoProtocolSlice => "no_protocol_slice",
        ProjectionExclusionReason::ProtocolNotCovered => "protocol_not_covered",
        ProjectionExclusionReason::ModelDisabled => "model_disabled",
    }
}

/// 单个 agent 的收敛。返回 (动作, 非致命警告, 是否要清掉绑定,
/// via_gateway 落盘更新(§17.4 主动取消 → Some(false),其余 → None))。
/// 失败带 agent id 前缀上抛,由 [`sync_agents`] 归集成 `Failed`(M1);
/// 警告来自 `apply_config`(如 codex catalog 跳过)与 §17.4 裁决,随结果
/// 带回命令层记日志。
///
/// 期望态(2026-10-14 严格边界,[`ExpectedForm`] 单一来源)只剩两种:
/// **网关形态** 与 **Revoke**;真实 base_url / key 永不落 agent 配置。
///
/// §17.4 漂移裁决(2026-10-14,仅网关期望态 + 非 force + 值不一致):
/// - 值不一致但配置仍是**网关形态形状**(loopback + `kaya/<别名>` +
///   占位 token;别名后缀段 entry_id / slug 两种形态都算)→ kaya 内部
///   漂移(端口顺延 / token 轮换 / 别名滞后),
///   落 apply 路径静默收敛,不算外部改动;
/// - kaya 标记**完整移除**(`has_kaya_marker` 清单判无;review R1
///   Important-2 收窄:不再要求端点值 / 凭据也缺席 —— 用户删掉 kaya 托管块
///   并配回自己供应商正是最典型的取消形态)→ 主动取消:配置零写盘,
///   `via_gateway` 落 false,警告带 `gateway_via_revoked:<agent>`(命令层
///   记 info);
/// - 其余(标记还在、值被外部改动;含标记残缺 —— 误删 / 写坏落安全侧)→
///   `Conflict`:不覆盖、不改回,警告带 `drift_conflict:<agent>`(命令层
///   记 warn + 面板「外部已修改」徽标),等用户显式「重新接入」。
///   盘上 legacy kaya 直连配置(标记 + 端点值与绑定目标一致)在网关期望态下
///   仍判 Managed —— 静默迁网关,不算外部改动。
///
/// Revoke 期望态(非网关前提的一切情况:网关未启用 / via != true / 无
/// key / claude_direct 排除)→ `unapply_config` 撤除 kaya 标记键(幂等,
/// 不动用户自有配置),有改动 → `Unapplied`,零改动 → `Unchanged`;盘上
/// **没有任何 kaya 形状的痕迹**(无标记 + `kaya_marks_cleared` 为真 +
/// 无接管快照)→ `Skipped`(沿用 §17.4「不把配置加回去」落点,2026-10-24
/// 起**force 也受此闸**:显式用户动作只绕过漂移裁决与 `kaya_managed`
/// 标志,「没什么可撤」在任何路径下都不写盘 —— 否则连续两次强制 Revoke
/// 会把上一轮恢复出来的用户配置删干净)。
///
/// 无 key warn(2026-10-14 改义 `gateway_no_key_revoked:<agent>`):只在
/// 形态迁移(Unapplied)那轮携带,Unchanged / Skipped 不带 —— 长期无 key
/// 的绑定不能在每次 library op / boot reconcile / toggle sync 都重复追加
/// 同一条 app_log。
///
/// 2026-10-19(全量目录 Task 9):网关形态下把**全量候选投影**
/// ([`project_catalog_rows`])填进 `ModelConfigApplyArgs.catalog_models`;
/// **绑定行在精确协议下不可服务**(含 kimi/opencode 绑在 responses-only
/// provider 上)时网关形态不成立 → 走 Revoke 路径(投影一并置空,别的
/// provider 的现成候选也不落盘),并在形态迁移那轮 / 显式用户动作携带
/// `agent_gateway_no_models:<agent>`(与无 key warn 同一 warn 纪律)。
/// 判据是绑定行本身([`bound_slice_servable`]),不是「投影是否为空」。
#[allow(clippy::too_many_arguments)]
fn sync_agent(
    agent_id: &str,
    home: &Path,
    providers: &[ModelProvider],
    credential_ready: &Option<HashSet<String>>,
    binding: &Binding,
    keys: &mut dyn KeyStore,
    catalog_covers: fn(&Path, &str, &[String]) -> bool,
    metadata_covers: fn(&Path, &[CatalogProjectionRow]) -> bool,
    gateway: Option<&GatewaySnapshot>,
    force: bool,
    // 结构化 app_log notes 出参(2026-10-21 review 阻塞修复):sync 内部
    // 产出的 LogNote(如 `gateway_projection_excluded`)推进这里,由
    // `sync_agents_with` 挂到 outcome 上,命令层回 async 上下文落盘。
    notes: &mut Vec<crate::model_library::LogNote>,
) -> Result<(SyncAction, Vec<String>, bool, Option<bool>, Option<bool>), String> {
    let agent_home = config_home(agent_id, home);
    let via_gateway = binding.via_gateway;
    let kaya_managed = binding.kaya_managed == Some(true);
    let target = resolve_binding_target(binding, agent_id, providers);

    let Some((provider, model)) = target else {
        // 绑定目标不可解析(provider 已删 / 绑定模型被摘掉、停用或协议不再
        // 覆盖 / 该协议端点被摘掉或停用 / legacy 载体无唯一服务模型):
        // un-apply + 清绑定(既有语义 + 2026-10-16 review 移交 b 的模型级
        // 悬空)。
        conflict_latch_exit(agent_id, home);
        // 2026-10-21 review Important-2(b):本分支在 record_projection_diag
        // 之前早退,描述已删 provider 的陈旧诊断必须随绑定一起摘除。
        clear_projection_diag(agent_id);
        // 2026-10-24 review B1:绑定目标不可解析(provider 被删 / 模型被摘)
        // 之后,盘上的端点 / token 可能正是上一轮 Revoke 恢复出来的**用户
        // 自有值** —— 没有 kaya 形状痕迹就不调 unapply,只清绑定。
        let mut changed = if kaya_trace_present(agent_id, home, &agent_home)? {
            unapply_config(agent_id, &agent_home).map_err(|e| format!("unapply {agent_id}: {e}"))?
        } else {
            false
        };
        // kaya 自有产物(启动隔离文件)与用户配置无关,任何时候都复位。
        changed |= reset_kaya_owned_artifacts(agent_id, &agent_home)?;
        // spec §4.3:撤除改动过配置时,把接管快照里的用户原值写回
        // (与 Revoke 分支同一 helper 同一闸:changed == false 不触发)。
        let mut warnings = Vec::new();
        if changed
            || kaya_core::agents::config_snapshot::load_snapshot(&home.join(".kaya"), agent_id)
                .is_some()
        {
            restore_after_unapply(agent_id, &agent_home, &home.join(".kaya"), &mut warnings);
        }
        let action = if changed {
            SyncAction::Unapplied
        } else {
            SyncAction::Unchanged
        };
        return Ok((action, warnings, true, None, None));
    };

    let ep =
        resolved_endpoint(provider, agent_id).expect("resolve_binding_target 已保证端点可解析");
    let resolved = agent_config::ResolvedEndpointLike {
        base_url: ep.base_url,
        model: model.id.clone(),
    };
    let (real_key, oauth_token_present) = credential_inputs(provider, keys)
        .map_err(|e| format!("sync {agent_id}: read credential: {e}"))?;
    let has_credential = has_usable_credential(provider, real_key.as_deref(), oauth_token_present);
    // 复审 Important-5(2026-10-14 严格边界改义) + Task 6(凭据口径扩展):
    // 网关启用 + 已接入(via=true)但 provider 无可用凭据(api_key 缺失 /
    // oauth 未登录)→ Revoke 期望态(expected_form 内同一判定),撤除发生
    // 的那轮带 `gateway_no_key_revoked:<agent>` warn —— 随
    // AgentSyncOutcome.warnings 上冒,编排层记 warn 级 app_log,Bind 路径经
    // localizeAgentError 上画面板 toast。
    let no_key_revoked =
        gateway_revoked_for_missing_key(agent_id, gateway, has_credential, via_gateway);
    // 2026-10-19(全量目录 Task 9):全量候选投影的凭据前提 —— 网关在跑时
    // 用快照的每 provider 判定;未运行时(`credential_ready == None`,凭据
    // 状态**未知**)只把**绑定 provider**(刚经 credential_inputs 判定的
    // has_credential)计入,其余 provider 保守跳过 —— 且诊断**不记**
    // `CredentialNotReady`(2026-10-21 final fix wave · review I1:
    // 「没查过」不等于「没有凭据」)。
    let (catalog_models, diag) = project_for_agent(
        providers,
        agent_id,
        &provider.id,
        &model.id,
        credential_ready,
        has_credential,
        binding.only_bound_model,
    );
    // 绑定行在精确协议下**可服务**才是网关形态的最后一闸(review round 1:
    // 判据是绑定行本身,不是「投影是否为空」—— 别的 provider 有现成候选
    // 救活不了一条不可服务的绑定)。不可服务时投影直接置空:那些行不得被
    // 落进任何 agent 配置(裁决:该场景一律 Revoke)。
    let bound_servable = bound_slice_servable(provider, model, agent_id);
    // 投影用**解析后**的 (provider, model) id:legacy 载体绑定的
    // `binding.provider_id` 是 `m_` id,不能用作「绑定 provider」桶判定。
    // 2026-10-20(批次一 Task 5):投影 + 诊断(spec §5.2)—— 同一份遍历
    // 产出 `catalog_models` 与 `diag`(见上方 `project_for_agent`)。
    // 绑定行不可服务(bound_servable = false)时投影置空(老语义不变),但
    // 诊断仍跑一遍 —— 那批「被四条件丢掉的候选」正是 UI 警示行要展示的
    // 对象(用户看不到这条别名,警示行说「凭据未就绪」才能定位)。Revoke
    // 期望态下也跑:用户需要看到「为什么没经网关」。
    let catalog_models = if bound_servable {
        catalog_models
    } else {
        Vec::new()
    };
    if record_projection_diag(agent_id, diag.clone()) {
        // 相对上次该 agent 诊断迁移:发一次 info 级 app_log,记 reason 分
        // 布与 included 计数,绝不进模型 id 清单(审计零内容口径)。
        let mut by_reason = serde_json::Map::new();
        for e in &diag.excluded {
            let key = match e.reason {
                ProjectionExclusionReason::CredentialNotReady => "credential_not_ready",
                ProjectionExclusionReason::NoProtocolSlice => "no_protocol_slice",
                ProjectionExclusionReason::ProtocolNotCovered => "protocol_not_covered",
                ProjectionExclusionReason::ModelDisabled => "model_disabled",
            };
            let entry = by_reason
                .entry(key)
                .or_insert(serde_json::Value::from(0u64));
            if let serde_json::Value::Number(n) = entry {
                *entry = serde_json::Value::from(n.as_u64().unwrap_or(0) + 1);
            }
        }
        // 2026-10-21 review 阻塞修复:此前这里是裸语句,LogNote 构造后
        // 返回值被丢弃,日志永远不落盘 —— 推进 notes 出参,随 sync_locked
        // 的既有 LogNote 管道落盘。
        notes.push(crate::model_library::LogNote::info(serde_json::json!({
            "event": "gateway_projection_excluded",
            "agent_id": agent_id,
            "included": diag.included,
            "excluded_total": diag.excluded.len(),
            "by_reason": by_reason,
            // 2026-10-21(review I1):凭据判定是否权威 —— false 时本条
            // 诊断**不含**任何凭据结论(不记 credential_not_ready),
            // 读日志的人不得把「没记凭据排除」读成「凭据就绪」。
            "authoritative": diag.authoritative,
        })));
    }
    // 前提全满足却绑定行不可服务 = 网关形态不成立(spec §12 sentinel);
    // 与前提不满足(网关未启用 / via=false / 无凭据)分开,只用于 warn 归因。
    let no_models = gateway
        .is_some_and(|g| gateway_form_applies(agent_id, g, has_credential, via_gateway))
        && !bound_servable;
    // 期望态(网关形态 | Revoke,§14.1 + §17.3 + 2026-10-14 严格边界)——
    // 拼装只此一处;sync 比对与 apply / unapply 共用同一份判定。
    let form = expected_form(
        agent_id,
        provider,
        model,
        real_key,
        oauth_token_present,
        gateway,
        via_gateway,
        catalog_models,
    )
    .map_err(|e| format!("sync {agent_id}: {e}"))?;
    let status = get_status(agent_id, &agent_home).map_err(|e| format!("sync {agent_id}: {e}"))?;
    let current_key = current_api_key(agent_id, &agent_home);

    let ExpectedForm::Gateway(mut args) = form else {
        // ── Revoke:撤除 kaya 托管痕迹,真实 base_url / key 永不落配置 ──
        //
        // §17.4 Skipped 落点:kaya 痕迹完全不在时不把配置加回去。
        //
        // 2026-10-24 review 阻塞修复:判据从「盘上有没有**值**」改成
        // 「盘上有没有**kaya 形状的痕迹**」。第一轮 Revoke 已把用户
        // 自己的 base_url / model / token 从快照无损写回,此时标记已摘、
        // 值却都在 —— 旧判据不成立 ⇒ 再跑一次 unapply,而快照已随成功
        // 恢复删除 ⇒ claude 对这些键的无条件摘除会把用户配置永久删掉
        // (二次 Revoke 实测可复现:恢复出来的 `{"ANTHROPIC_BASE_URL":
        // …,"ANTHROPIC_MODEL":…,"ANTHROPIC_AUTH_TOKEN":…}` 全空)。
        //
        // **`force` 不再绕过本闸**(2026-10-24 第二轮 review):
        // `agents_model_set_via_gateway` / `agents_model_set_scope` 等显式
        // 用户动作都会强制 sync,此前 `if !force` 让它们仍无条件 unapply
        // —— 连续两次强制 Revoke(切「只显示绑定模型」再关开关)就把恢复
        // 出来的用户值删干净。force 的语义只剩「绕过漂移裁决与
        // `kaya_managed` 标志」,「没什么可撤」在任何路径下都不该写盘。
        //
        // 只有三种情况才动手:① 有 kaya 标记;② 盘上仍有 kaya 形状残留
        // (`kaya_marks_cleared` 与撤除读回校验同一口径:占位 token /
        // `kaya/` 别名 / kaya picker 行 / kaya provider 块);③ 接管快照
        // 还在(删了恢复得回)。三样都没有 = 没什么可撤的。
        let kaya_shaped = kaya_trace_present(agent_id, home, &agent_home)?;
        if !kaya_shaped {
            conflict_latch_exit(agent_id, home);
            // kaya 自有的启动隔离文件不归用户配置,残留时必须复位(见
            // `reset_kaya_owned_artifacts` 的说明 —— 它刻意不进
            // `kaya_shaped`,否则会连带放行删用户 base_url / token 的 unapply)。
            let launch_reset = reset_kaya_owned_artifacts(agent_id, &agent_home)?;
            let mut warnings = Vec::new();
            if force && no_models {
                warnings.push(format!("agent_gateway_no_models:{agent_id}"));
            }
            if launch_reset {
                return Ok((SyncAction::Unapplied, warnings, false, None, Some(false)));
            }
            // 非 force:§17.4 Skipped 落点 —— 不写盘,也不改 kaya_managed。
            if !force {
                return Ok((SyncAction::Skipped, Vec::new(), false, None, None));
            }
            // force(显式用户动作):收尾语义照旧(kaya_managed 落 false、
            // 候选为空照样带 `agent_gateway_no_models` sentinel),但**不调
            // unapply** —— 没有 kaya 痕迹时它只会删掉上一轮恢复出来的用户
            // 配置(连续两次强制 Revoke 的实测路径)。
            return Ok((SyncAction::Unchanged, warnings, false, None, Some(false)));
        }
        let mut changed =
            unapply_config(agent_id, &agent_home).map_err(|e| format!("sync {agent_id}: {e}"))?;
        conflict_latch_exit(agent_id, home);
        // warn 纪律:只在形态迁移(Unapplied)那轮携带(见函数头)。
        let mut warnings = Vec::new();
        if changed && no_key_revoked {
            warnings.push(format!("gateway_no_key_revoked:{agent_id}"));
        }
        // 候选为空(网关形态不成立)的 sentinel:与无 key warn 同一纪律
        // (形态迁移那轮),另加显式用户动作(force = Bind / 重新接入)——
        // 绑定刚落下、配置零改动时用户仍需要看到「为什么没有生效」。
        if no_models && (changed || force) {
            warnings.push(format!("agent_gateway_no_models:{agent_id}"));
        }
        // spec §4.3:撤除真正改动过配置时,把接管快照里的用户原值无损写回
        // (四个 un-apply 调用点共用 `restore_after_unapply`;无快照 = 存量
        // 用户的纯摘除语义,不算错误;恢复失败只留 sentinel,不阻断撤除)。
        if changed
            || kaya_core::agents::config_snapshot::load_snapshot(&home.join(".kaya"), agent_id)
                .is_some()
        {
            restore_after_unapply(agent_id, &agent_home, &home.join(".kaya"), &mut warnings);
        }
        // 撤除干净度读回校验(2026-10-15):unapply + 恢复之后 kaya 标记必须
        // 清零;不干净先补摘一次(unapply 幂等),仍不干净记
        // `verify_failed:<agent>` warn 上冒 —— 不静默放过残留标记。
        if !agent_config::kaya_marks_cleared(agent_id, &agent_home) {
            // 再摘一次;二次摘除若真改了文件,action 按改动报,并补一次
            // 快照恢复(2026-10-15 发版 review round-2:此前二次摘除结果
            // 被丢弃 —— 可能「报 Unchanged 却实际写了盘」,且恢复快照写
            // 回的用户值被二次摘除删掉后不再写回)。
            let second = unapply_config(agent_id, &agent_home).unwrap_or(false);
            if second {
                changed = true;
                restore_after_unapply(agent_id, &agent_home, &home.join(".kaya"), &mut warnings);
            }
            if !agent_config::kaya_marks_cleared(agent_id, &agent_home) {
                warnings.push(format!("verify_failed:{agent_id}"));
            }
        }
        let action = if changed {
            SyncAction::Unapplied
        } else {
            SyncAction::Unchanged
        };
        // kaya 撤除完成 → 不再管理该配置(2026-10-15 round-3:漂移裁决靠
        // 这个标志区分「kaya 撤的」与「用户主动取消」)。
        return Ok((action, warnings, false, None, Some(false)));
    };

    // ── 网关形态:apply loopback + 别名 + 占位 token + 全量候选 ──
    // 2026-10-19(全量目录 Task 9/10):`catalog_models` 已由 expected_form
    // 按全量投影填好(绑定模型在投影内是网关形态成立的前提),四个 agent
    // 的 apply 全部直接消费(逐候选写 picker / catalog / models 面):
    // - **claude-code**(Task 10 起):picker 与读回校验(claude_picker_covers
    //   精确集合)按全量投影走,sync 只补 `model_display`;
    // - **kimi-code**(Task 11 起):`kimi_apply` 逐候选写
    //   `[models."kaya-switch/<slug>"]`,`takeover_entries`(capture 后按
    //   快照填,见下方)驱动删除式接管;
    // - **opencode**(Task 12 起):`opencode_apply` 逐候选写
    //   `provider.kaya.models` + 顶层 `enabled_providers` 门(版本前提经
    //   `enabled_providers_supported` 注入);版本不支持时回退为按
    //   `takeover_entries`(= 快照 `provider` 节条目名)移除其它 provider 块;
    // - **codex**(Task 13 起):`codex_apply` 逐候选写 catalog(kaya 别名
    //   严格接管,bundled 不并回);全局接管开关(`binding.global_takeover`)
    //   开时经 `codex-base` 快照把网关形态写进 base `config.toml`。
    // `model_display`(§19)= 绑定模型显示名(provider 名 (模型 id)),tier
    // `_NAME` 与 picker 行 label 用(provider_model_display 口径)。
    if agent_id == "claude-code" {
        args.model_display = Some(provider_model_display(provider, &model.id));
    }
    // 本轮留痕的暂存区(codex 恢复分支可能先产生留痕,`warnings` 在更
    // 后面才声明)。
    let mut pending_warnings: Vec<String> = Vec::new();
    // codex 全局接管(Task 13)的 base 期望态:接管开 → base 必须是 kaya
    // 形态(脏则本轮要 apply 写);接管关 → base 必须无 kaya 痕迹,残留
    // (刚关开关 / 崩溃窗口)由统一恢复原语兜住 —— 都在下方的判定分支。
    let codex_base_dirty = agent_id == "codex"
        && agent_config::codex_base_has_kaya_marks(
            &agent_home.join(kaya_core::agents::config::CODEX_BASE_CONFIG_FILE),
        );
    // 接管关而 base 仍带 kaya 痕迹:走与停网关 / 退出写回 / boot 对账同一的
    // `codex_restore_base_if_needed`(幂等);真恢复过配置按 Applied 报
    // (与 apply 写盘同语义,不吞进 Unchanged)。
    if agent_id == "codex" && !binding.global_takeover && codex_base_dirty {
        let mut restore_warnings = Vec::new();
        let restored = agent_config::codex_restore_base_if_needed(
            &home.join(".kaya"),
            &agent_home,
            &mut restore_warnings,
        );
        if restored {
            conflict_latch_exit(agent_id, home);
            return Ok((
                SyncAction::Applied,
                restore_warnings,
                false,
                None,
                Some(true),
            ));
        }
        // 恢复没成功(返回 false)时,函数内推入的留痕(`codex_base_
        // unreadable:codex` —— base 读不出来 = 摘不掉)不能随局部
        // 变量一起丢:它正是「用户看得见 base 里还留着网关痕迹」的唯一
        // 信号(Minor-2)。暂存,稍后并入本轮 warnings。
        pending_warnings.extend(restore_warnings);
    }
    // catalog 覆盖判定用的期望 alias 集合 = 全量投影(绑定模型 + 全部候选)。
    let catalog_slugs: Vec<String> = args
        .catalog_models
        .iter()
        .map(|row| row.alias.clone())
        .collect();
    let values_in_sync = values_match(&status, current_key.as_deref(), &args);
    // codex 的第二维(2026-09-12):端点值全同还不够,catalog 必须
    // 存在且覆盖目标模型 —— 否则 codex 报 `Model metadata not found`
    // 而 kaya 这边一味 Unchanged,永不重写。2026-10-06 起判定经
    // 参数注入(无指针且 codex 已装也判 drift,见 agent_config)。
    // 网关形态下目标模型是条目别名(slug 形态,缺失回退 entry_id),
    // catalog 覆盖别名(§15.5:Phase 1 换模型仍经重写配置生效,别名随配置
    // 进 catalog);全量目录口径起覆盖**全部投影行** alias(Task 13)。
    // §19(2026-10-14):claude-code 的第二维是显示面 —— tier `_NAME`
    // == 期望显示名且 picker 标记行 alias 集合与全量投影**精确相等**
    // (Task 10 起;多余的旧行也要触发重写,见 claude_picker_covers)。
    let catalog_in_sync = match agent_id {
        "codex" => {
            catalog_covers(&agent_home, &args.model, &catalog_slugs)
                && metadata_covers(&agent_home, &args.catalog_models)
                && (agent_config::gateway_alias_entry_id(&args.base_url, &args.model).is_none()
                    || agent_config::codex_profile_takeover_disabled_header_covers(&agent_home))
                // 全局接管开 → base 还必须是 kaya 形态(脏则本轮写);
                // 接管关 → 上面的恢复分支已兜过,这里恒过。
                && (!binding.global_takeover
                    || (codex_base_dirty
                        && agent_config::codex_base_takeover_header_covers(
                            &agent_home.join(CODEX_BASE_CONFIG_FILE),
                        )))
        }
        "claude-code" => agent_config::claude_picker_covers(
            &agent_home,
            &args.model,
            args.model_display.as_deref(),
            &args.catalog_models,
        ),
        // 2026-10-20(最终评审 triage 2):kimi / opencode 补第二维 ——
        // 端点值全同但 picker / models 面漂移(用户删了非绑定行、改了
        // 别名、显示名陈旧)时,必须判「不覆盖」触发重写自愈;此前这两家
        // 走 `_ => true`,漂移永远静默不收敛(选中残留行 = 网关 400)。
        "kimi-code" => agent_config::kimi_models_covers(
            &agent_home,
            &args.model,
            &args.default_alias,
            &args.catalog_models,
        ),
        "opencode" => {
            // 门(`enabled_providers`)只在「缺失」这一罕见状态下才判:
            // 缺失 = 该写(版本支持时)→ 触发重写;用户自有值 = 降级未
            // 接管,不算漂移。版本探测只在门缺失时付子进程成本。
            let gate = if agent_config::opencode_gate_absent(&agent_home)
                && opencode_enabled_providers_supported()
            {
                agent_config::OpencodeGateCheck::MissingIsDrift
            } else {
                agent_config::OpencodeGateCheck::NotApplicable
            };
            agent_config::opencode_models_covers(
                &agent_home,
                &args.model,
                &args.catalog_models,
                gate,
            )
        }
        _ => true,
    };
    if values_in_sync && catalog_in_sync {
        conflict_latch_exit(agent_id, home);
        // 值已同步 = 盘上就是 kaya 网关形态 → kaya 在管,标志置 true
        // (顺带把存量 None 回填;2026-10-15 round-3)。
        let mut warnings = pending_warnings;
        let migrate_legacy_context = agent_id == "claude-code"
            && agent_config::claude_legacy_context_window_needs_evidence(home, &args);
        record_applied_evidence(
            agent_id,
            home,
            &args,
            false,
            migrate_legacy_context,
            &mut warnings,
        );
        return Ok((SyncAction::Unchanged, warnings, false, None, Some(true)));
    }
    // §17.4 漂移裁决:非 force 且值不一致时裁决(分类器与只读徽标
    // `is_drift_conflict` 共用,防两处漂移)。**裁决结果不再喂快照的
    // 「currently_kaya_managed」实参**(2026-10-20 I-1 根因:那会让
    // 「无标记的用户自有配置」走占位快照 → 用户原值不进快照 → 删了
    // 恢复不了);快照实参一律取**盘上真实 marker 状态**(见下)。
    if !force && !values_in_sync {
        // §17.4 漂移裁决(分支语义见函数头;分类器与只读徽标
        // `is_drift_conflict` 共用,防两处漂移)。codex catalog 陈旧
        // 而端点值全同(values_in_sync)时不进裁决 —— catalog 是
        // kaya 自有元数据,照常重写自愈(既有语义)。
        match classify_gateway_drift(
            agent_id,
            home,
            &status,
            current_key.as_deref(),
            &resolved,
            kaya_managed,
        )
        .map_err(|e| format!("sync {agent_id}: {e}"))?
        {
            GatewayDrift::Managed => {
                // kaya 内部漂移(端口顺延 / token 轮换 / 别名滞后 /
                // legacy 直连 → 网关形态迁移):落下方 apply 路径静默收敛。
                conflict_latch_exit(agent_id, home);
            }
            GatewayDrift::Revoked => {
                // 主动取消:配置零写盘,via_gateway 落 false;kaya_managed
                // 同步落 false(kaya 就此放弃托管,2026-10-15 round-3)。
                // 2026-10-15 round-3(agent-125 #2):陈旧快照一并作废 ——
                // 用户取消后快照里的「kaya 接管前原值」已不代表现状,留着
                // 会在下一轮「重新接入 → 撤除」时把过期值写回用户配置。
                conflict_latch_exit(agent_id, home);
                kaya_core::agents::config_snapshot::delete_snapshot(&home.join(".kaya"), agent_id);
                return Ok((
                    SyncAction::Unchanged,
                    vec![format!("gateway_via_revoked:{agent_id}")],
                    false,
                    Some(false),
                    Some(false),
                ));
            }
            GatewayDrift::Conflict => {
                // 冲突待裁决(部分改动 / 标记残缺):不覆盖、不改回。
                // 迁移闸(Important-1):只在「非冲突 → 冲突」的
                // 那一轮携带警告;冲突存续期间不再重复记。
                let migrated = conflict_latch_enter(agent_id, home);
                return Ok((
                    SyncAction::Conflict,
                    if migrated {
                        vec![format!("drift_conflict:{agent_id}")]
                    } else {
                        Vec::new()
                    },
                    false,
                    None,
                    None,
                ));
            }
        }
    }
    // spec §4.2:从非 kaya 形态接管的第一跳,apply 写盘前先落逐键快照
    // (只写 ~/.kaya/agent-config-snapshots/,不碰 agent 配置目录;快照含
    // 用户真实值,防护依赖 0o700/0o600 域)。
    //
    // 「currently_kaya_managed」实参 = **盘上真实的 kaya 标记状态**
    // (2026-10-20 最终评审 I-1 根因修复):**不是**漂移裁决的分类语义。
    // - 无标记 = 盘上是**用户自己的配置** → 必须**真拍**(`extract_keys`
    //   把用户原值记进快照:env.ANTHROPIC_API_KEY / ANTHROPIC_BASE_URL /
    //   kimi 的 default_model / opencode 的 model …)→ 接管时删掉/覆写
    //   这些值**可恢复**(Revoke 写回),不是不可逆销毁;
    // - 有标记 = 盘上已是 kaya 形态 → 接管前原值未知 → 占位快照(恢复
    //   退化为纯摘除)。
    // 取「漂移裁决的 Managed 语义」当实参是**根因**:它让「无标记的用户
    // 自有配置」也走占位快照 → 快照 keys 为空 → 消费侧的值级闸只能
    // 「不删」→ 用户 key 永远留着(与占位 token 并存 → 鉴权失败,或
    // 用户 key 优先 → **绕过网关直连 Anthropic**)。
    // 标记读取失败 → fail-closed 取 **false**(真拍):「读不出标记」不等于
    // 「用户原值不知道」—— 读不出时宁可多拍一次(拍不到会报错留痕),
    // 也不把用户原值当成「不知道」。
    // managed_key_paths 为空的 agent(codex)没有可快照的键,跳过。
    // 捕获失败不阻断 apply,只留 sentinel(零内容口径);但 apply 侧另有
    // 「受管键面可恢复」闸(见 `managed_keys_restorable`)—— 没有快照
    // 就不许覆写用户的受管键。
    let mut warnings = pending_warnings;
    // 2026-10-19(全量目录 Task 12,opencode enabled_providers 门):版本前提
    // 只在真正 apply 的轮次探测(Unchanged 轮上文已短路,不付子进程成本);
    // 探不到 / 低于阈值 = 「不可假定支持」→ apply 走移除式回退。
    if agent_id == "opencode" {
        args.enabled_providers_supported = opencode_enabled_providers_supported();
    }
    // 2026-10-19(全量目录 Task 13,codex 全局接管):base `config.toml` 快照
    // 先行 —— 与 profile 快照同一捕获纪律(core `capture_if_needed`,已存在
    // 绝不覆盖);快照可用才把「允许写 base」交给 apply(`codex_base_takeover`),
    // 不可用 → 降级只写 profile + warn(覆盖用户配置而无可恢复快照 =
    // 不可恢复,同 Task 11/12 的降级契约)。只在真正 apply 的轮次拍
    // (Unchanged 轮上文已短路);`managed` = base 当前已是 kaya 形态
    // (重入 / 崩溃残留 → 占位快照,恢复退化为纯摘除)。
    //
    // **逐键可恢复性闸(2026-10-20 第三方复核 B 缺口)**:快照「可用」不等于
    // 「快照里存着将被覆写的那个值」——
    // ① 占位快照(`managed=true`,接管前状态未知 ⇒ keys 为空):base 里若有
    //    **用户自己写**的三键(model / model_provider / model_catalog_json),
    //    原值没进快照 ⇒ 覆写不可恢复;
    // ② `Reused`(快照拍于更早的轮次):用户此后改过 base ⇒ 快照里是旧值,
    //    覆写用户的新值同样不可恢复。
    // ⇒ 两种情形都判「不可恢复」⇒ 不写 base + 留痕
    // `takeover_not_restorable:codex-base`(与 agent 面同款降级契约)。
    if agent_id == "codex" && binding.global_takeover {
        let kaya_root = home.join(".kaya");
        let base_cfg = agent_home.join(kaya_core::agents::config::CODEX_BASE_CONFIG_FILE);
        let managed = agent_config::codex_base_has_kaya_marks(&base_cfg);
        match kaya_core::agents::config_snapshot::capture_if_needed(
            &kaya_root,
            "codex-base",
            &base_cfg,
            managed,
        ) {
            Ok(_) => {
                // base 面的「kaya 自有形态」与 agent 面不同(model_provider
                // 恰是 `kaya` 本身、model_catalog_json 是文件路径)⇒ 用
                // codex 专用判定;base 面没有「库期望值」这层 escape
                // (legacy 直连形态是 profile 的事,base 只有「用户原值」与
                // 「kaya 形态」两种)。
                //
                // codex 的「受管键面」= base 面(profile 是 kaya 自有文件,
                // 没有用户原值要保)⇒ 结果写进 `managed_keys_restorable`
                // (apply 层据此决定放不放行写 base)。
                let per_key = managed_key_overwrite_ok(
                    "codex-base",
                    &base_cfg,
                    &kaya_root,
                    agent_config::codex_base_value_is_kaya_owned,
                    |_, _| false,
                );
                let all_ok = !per_key.is_empty() && per_key.values().all(|ok| *ok);
                args.managed_keys_restorable = all_ok;
                if all_ok {
                    args.codex_base_takeover = true;
                } else {
                    warnings.push("takeover_not_restorable:codex-base".to_string());
                }
            }
            Err(_) => warnings.push("snapshot_capture_failed:codex-base".to_string()),
        }
    }
    // 2026-10-19(全量目录 Task 11,kimi 删除式接管):capture 结果带出块 —
    // 快照可用(Taken / Reused / Upgraded)时把 sections 的条目名交给 apply
    // 侧做严格删除(spec §8.5/§8.9);v1 无 sections / 抓取失败 → 快照不可用,
    // apply 侧一律不得删除非 kaya 条目(§8.6 防「删了恢复不了」)。
    let mut capture_ok = false;
    if !kaya_core::agents::config_snapshot::managed_key_paths(agent_id).is_empty() {
        let kaya_root = home.join(".kaya");
        if let Some(cfg) = kaya_core::agents::config::config_path_for(agent_id, &agent_home) {
            // 实参 = 盘上真实 marker 状态(见上;I-1 根因):不取漂移裁决的
            // 分类语义 —— 无标记的用户自有配置必须真拍。
            let managed = has_kaya_marker(agent_id, home).unwrap_or(false);
            match kaya_core::agents::config_snapshot::capture_if_needed(
                &kaya_root, agent_id, &cfg, managed,
            ) {
                // 事件名 → sentinel(经既有 warnings → app_log 通道落盘)
                Ok(kaya_core::agents::config_snapshot::CaptureOutcome::Taken(event)) => {
                    warnings.push(format!("{event}:{agent_id}"));
                    capture_ok = true;
                }
                // v1→v2 升级完成(一次性迁移留痕;snapshot_ 前缀归 sync warn 桶)
                Ok(kaya_core::agents::config_snapshot::CaptureOutcome::Upgraded) => {
                    warnings.push(format!("snapshot_v1_upgraded:{agent_id}"));
                    capture_ok = true;
                }
                // v1 升级抓取失败(§8.6 防卡死):快照保持 v1,调用方(T11-13
                // 的严格接管)不得删除非 kaya 条目,只按旧行为写 kaya 命名空间。
                Ok(kaya_core::agents::config_snapshot::CaptureOutcome::V1NoSections) => {
                    warnings.push(format!("snapshot_v1_no_sections:{agent_id}"))
                }
                Ok(kaya_core::agents::config_snapshot::CaptureOutcome::Reused) => {
                    capture_ok = true;
                }
                Err(_) => warnings.push(format!("snapshot_capture_failed:{agent_id}")),
            }
            // 删除式接管的删除集合(Task 11 kimi 首个消费;Task 12 opencode
            // 版本回退同消费):快照 sections 的条目名。Reused 时是「接管时
            // 已存在」的清单 —— 接管后用户新增的条目不在其中,apply 删不到
            // 它们(spec §8.5 的边界)。
            if capture_ok {
                args.takeover_entries =
                    kaya_core::agents::config_snapshot::load_snapshot(&kaya_root, agent_id)
                        .map(|snap| takeover_entries_of(&snap));
            }
        }
    }
    // 受管键面可恢复性(2026-10-20 最终评审 I-1 同款契约):接管会**覆写**
    // 的受管标量键(kimi `default_model` / opencode `model` / claude 的
    // env.* / modelPicker.* / model)必须可恢复 —— 快照不可用(capture 失败)
    // 或用户改过值时,apply 不得覆写它们(只写 kaya 自有命名空间 + 留痕)。
    //
    // codex 例外:它的「受管键面」= **base 面**(profile 是 kaya 自有文件,
    // 没有用户原值要保)⇒ 上面的 codex 全局接管专段已经算过并写进本字段
    // (逐键判定 + 面级聚合),这里不能再用 agent 面口径覆盖它。
    if !(agent_id == "codex" && binding.global_takeover) {
        args.managed_keys_restorable = managed_keys_restorable(
            agent_id,
            home,
            &resolved.base_url,
            &resolved.model,
            &args.base_url,
        );
    }
    // claude 的「删用户自有 API_KEY」闸(2026-10-20 最终评审 Important-1):
    // **值级**判定 —— 快照里必须存着「将被删掉的盘上那个值」。三种「有
    // 快照但删了恢复不了」的情形都被这一条挡住:① 占位快照(接管前状态
    // 未知,keys 为空);② v1 快照(无 keys);③ `Reused` 分支记的是**拍摄
    // 时刻**的值,用户此后换了 key → 删的是新值、快照里只有旧值。
    // 取不到该键 = 闸不放行 = 保留用户字段 + apply 侧留痕。
    if agent_id == "claude-code" {
        args.claude_api_key_snapshot =
            kaya_core::agents::config_snapshot::load_snapshot(&home.join(".kaya"), "claude-code")
                .and_then(|snap| snap.keys.get("env.ANTHROPIC_API_KEY").cloned().flatten())
                .and_then(|v| v.as_str().map(str::to_string));
    }
    let record_context_window = agent_id == "claude-code"
        && agent_config::claude_context_window_apply_will_own(home, &args);
    let apply_warnings = agent_config::apply_config(agent_id, &agent_home, &args)
        .map_err(|e| format!("sync {agent_id}: {e}"))?;
    // 2026-10-20(最终评审缺口 2):**降级态**(接管不可恢复 → apply 保留用户
    // 原值、只写 kaya 命名空间)下,期望态**不是**网关形态 —— 读回判定按
    // 「未接管 / 保持用户原样」算:不重试、不冒 `verify_failed`(否则每轮
    // sync 一条噪声 warn + 一次徒劳重写)。aya 也不接管该配置
    // (kaya_managed 落 false)—— 下一轮 capture 成功时自然接管。
    //
    // 判定面 = **合并后的 warnings**(不只 apply 侧的):codex 全局接管的
    // base 面在 apply **之前**就被逐字段闸拦下时(那一支压根不调 apply),
    // 留痕由 sync 侧推 —— 只看 apply_warnings 会漏判 ⇒ 降级态却走
    // 读回校验 ⇒ 每轮冒 verify_failed(缺口 2 的噪声源)。
    let allow_missing_codex_catalog =
        agent_id == "codex" && codex_catalog_donor_unavailable(&apply_warnings);
    warnings.extend(apply_warnings);
    let degraded = warnings
        .iter()
        .any(|w| w.starts_with("takeover_not_restorable:"));
    if degraded {
        conflict_latch_exit(agent_id, home);
        return Ok((SyncAction::Unchanged, warnings, false, None, Some(false)));
    }
    // spec §5.1(G3):写后读回校验 —— apply 返回 Ok 只代表写盘没报错,
    // 不代表落盘内容就是期望值(写坏 / 被并发改动 / catalog 没覆盖)。
    // 读回不一致时原地重试一次 apply;仍不一致判 Failed
    // (`verify_failed:<agent>`,命令层记 warn),不把坏配置当 Applied 报成功。
    if !readback_ok_with_catalog_degraded(
        agent_id,
        &agent_home,
        &args,
        current_key.as_deref(),
        catalog_covers,
        metadata_covers,
        allow_missing_codex_catalog,
    ) {
        let retry_warnings = agent_config::apply_config(agent_id, &agent_home, &args)
            .map_err(|e| format!("sync {agent_id}: {e}"))?;
        let retry_allow_missing_codex_catalog =
            agent_id == "codex" && codex_catalog_donor_unavailable(&retry_warnings);
        warnings.extend(retry_warnings);
        if !readback_ok_with_catalog_degraded(
            agent_id,
            &agent_home,
            &args,
            current_key.as_deref(),
            catalog_covers,
            metadata_covers,
            retry_allow_missing_codex_catalog,
        ) {
            conflict_latch_exit(agent_id, home);
            return Ok((
                SyncAction::Failed(format!("verify_failed:{agent_id}")),
                warnings,
                false,
                None,
                None,
            ));
        }
    }
    conflict_latch_exit(agent_id, home);
    record_applied_evidence(
        agent_id,
        home,
        &args,
        true,
        record_context_window,
        &mut warnings,
    );
    // apply 成功 → kaya 在管该配置(2026-10-15 round-3)。
    Ok((SyncAction::Applied, warnings, false, None, Some(true)))
}

/// 读回已证实配置正确后的 best-effort 记账;失败不推翻成功的配置同步。
/// Unchanged 只补端点证据,供旧快照应对后续端口迁移;思考能力值与上下文
/// 窗口仅在实际 apply 后记录 —— 盘上「碰巧与期望一致」不等于 kaya 写过。
/// 这些值只能按「上一次明确写入并读回的值」认领,不能按值形状猜。
fn record_applied_evidence(
    agent_id: &str,
    home: &Path,
    args: &agent_config::ModelConfigApplyArgs,
    record_values: bool,
    record_context_window: bool,
    warnings: &mut Vec<String>,
) {
    if agent_id != "claude-code" {
        return;
    }
    let root = home.join(".kaya");
    let base_result = kaya_core::agents::config_snapshot::record_applied_base_url(
        &root,
        agent_id,
        &args.base_url,
    );
    // 思考能力 / effort 只能由**真实 apply + 读回通过**证明所有权。
    // Unchanged 只可接续快照明确证明接管前不存在的旧版非默认 context；
    // 不能按盘上同值捏造 thinking ownership。
    let default_alias = if args.default_alias.trim().is_empty() {
        args.model.as_str()
    } else {
        args.default_alias.as_str()
    };
    let bound_row = args
        .catalog_models
        .iter()
        .find(|row| row.alias == default_alias);
    let context_tokens = agent_config::claude_context_window_tokens(bound_row);
    let values_result = if record_values {
        let fast_row = agent_config::claude_fast_model(home, &args.catalog_models);
        let mut values = agent_config::claude_thinking_projection_values(bound_row, fast_row);
        if let Some(context_tokens) = context_tokens.filter(|_| record_context_window) {
            values.insert(
                "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS".to_string(),
                context_tokens.to_string(),
            );
        } else if let Some(previous) = kaya_core::agents::config_snapshot::load_snapshot(
            &root, agent_id,
        )
        .and_then(|snapshot| {
            snapshot
                .last_applied_values
                .get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                .cloned()
        }) {
            // 用户接管现值不代表 kaya 从未写过；保留最后一次真实写入证据，
            // 后续 apply 才能继续识别接管状态。用户现值本身不进入证据表。
            values.insert("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS".to_string(), previous);
        }
        kaya_core::agents::config_snapshot::record_applied_values(&root, agent_id, values)
    } else if let Some(context_tokens) = context_tokens.filter(|_| record_context_window) {
        // 旧版 context 的有限迁移:本轮没有写盘,盘上现值可能是用户手设值
        // (与旧版「填缺写入」不可区分)。把它同时记进 displaced_values,
        // 后续覆写或 Revoke 都会写回它,而不是按 keys 的「接管前不存在」删除。
        let context_tokens = context_tokens.to_string();
        kaya_core::agents::config_snapshot::record_adopted_value(
            &root,
            agent_id,
            "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS",
            &context_tokens,
            Some(serde_json::json!(context_tokens)),
        )
    } else {
        Ok(())
    };
    for error in [base_result, values_result]
        .into_iter()
        .filter_map(Result::err)
    {
        warnings.push(
            if error.starts_with("snapshot_missing:") || error.starts_with("snapshot_corrupt:") {
                error
            } else {
                format!("snapshot_endpoint_record_failed:{agent_id}")
            },
        );
    }
}

// ---------------------------------------------------------------------------
// 测试:tempdir 注入 home + 内存 fake keychain(不碰真实 $HOME / 真实
// keychain;同步要真的读写 agent 配置文件,所以 fixture 直接把注入的
// tempdir 当作用户 home —— 生产走 $HOME,改进程级 $HOME 会污染同进程
// 并行的其它测试,项目里那类测试必须共享 HOME_LOCK)。
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_config::{get_status, ModelConfigStatus};
    use crate::model_library::{derive_slug, ChatEndpointV2, ModelLibrary, OAuthCredential};
    use kaya_core::oauth::OAuthTokenBundle;
    use std::collections::{HashMap, HashSet};

    #[test]
    fn coordination_catalog_reads_capabilities_without_credentials_or_headers() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("model-library.json");
        std::fs::write(
            &path,
            r#"{"version":2,"providers":[{
                "id":"p_aaaa0001",
                "name":"Private Provider",
                "extra_headers":{"Authorization":"Bearer secret-header"},
                "chat":{"base_url":"https://secret-host.invalid/chat","thinking":"auto"},
                "models":[{"id":"vision-model","enabled":true,"vision":"on","slug":"vision-model"}]
            }]}"#,
        )
        .expect("library");
        let catalog = coordination_model_catalog_from(&path);
        assert_eq!(catalog.models.len(), 1);
        let model = &catalog.models[0];
        assert_eq!(model.canonical_id, "p_aaaa0001:vision-model");
        assert_eq!(model.tool_use, None, "未声明不得推断为支持");
        assert_eq!(model.image_in, Some(true));
        assert_eq!(model.thinking, None);
        assert!(model.aliases.contains("vision-model"));
        let serialized = serde_json::to_string(&catalog).expect("json");
        for forbidden in [
            "secret-host.invalid",
            "Bearer secret-header",
            "Authorization",
            "api_key",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
        assert_eq!(
            catalog.canonical_model("kaya/vision-model").as_deref(),
            Some("p_aaaa0001:vision-model")
        );
    }

    #[test]
    fn coordination_catalog_ignores_disabled_models() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("model-library.json");
        std::fs::write(
            &path,
            r#"{"version":2,"providers":[{
                "id":"p_aaaa0002",
                "name":"P",
                "models":[{"id":"off","enabled":false,"vision":"on"}]
            }]}"#,
        )
        .expect("library");
        assert!(coordination_model_catalog_from(&path).models.is_empty());
    }

    fn write_catalog_source_model(home: &Path, change: &str) -> Result<(), String> {
        let mut provider: ModelProvider = serde_json::from_value(serde_json::json!({
            "id":"p_12345678", "name":"Shared Catalog",
            "anthropic":{"base_url":"https://example.invalid/anthropic","enabled":true},
            "models":[{"id":"model-test","slug":"model-test","enabled":true,"capabilities":["tool_use"]}]
        })).unwrap();
        match change {
            "disabled" => provider.models[0].enabled = false,
            "capabilities" | "blocked" => provider.models[0].capabilities.clear(),
            _ => {}
        }
        let store = home.join(".kaya/model-library.json");
        let edit = if store.exists() {
            let current = crate::model_library::read_editor_snapshot(&store, &provider.id)?;
            crate::model_library::ModelProviderEdit::Update {
                expected_revision: current.revision,
                restore_model_ids: Vec::new(),
            }
        } else {
            crate::model_library::ModelProviderEdit::Create
        };
        crate::model_library::mutate_library(
            &store,
            &home.join(".kaya/agent-providers.json"),
            home,
            crate::model_library::LibraryOp::Upsert {
                edit,
                provider: Box::new(provider),
                api_key: None,
                clear_api_key: false,
            },
            &mut FakeKeys::default(),
            &GatewaySyncMode::ForeignOwned,
        )
        .1
        .map(|_| ())
    }

    struct CatalogSourceChild(Option<std::process::Child>);
    impl CatalogSourceChild {
        fn spawn(home: &Path, change: &str) -> Self {
            Self(Some(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "agent_model_sync::tests::coordination_catalog_source_writer_child",
                        "--nocapture",
                    ])
                    .env("KAYA_TEST_SHARED_LIBRARY_HOME", home)
                    .env("KAYA_TEST_SHARED_LIBRARY_CHANGE", change)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap(),
            ))
        }
        fn finish(mut self) {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while self.0.as_mut().unwrap().try_wait().unwrap().is_none() {
                assert!(
                    std::time::Instant::now() < until,
                    "catalog child did not finish"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let output = self.0.take().unwrap().wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    impl Drop for CatalogSourceChild {
        fn drop(&mut self) {
            if let Some(child) = &mut self.0 {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[test]
    fn coordination_catalog_source_writer_child() {
        let Some(home) = std::env::var_os("KAYA_TEST_SHARED_LIBRARY_HOME") else {
            return;
        };
        let change = std::env::var("KAYA_TEST_SHARED_LIBRARY_CHANGE").unwrap();
        let home = PathBuf::from(home);
        if change == "locked" {
            let epoch =
                kaya_core::coordination::work_store::gate_epoch::GateEpoch::for_control_path(
                    &home.join(".kaya/model-library.json"),
                )
                .unwrap();
            let _control = epoch.lock_control().unwrap();
            std::fs::write(home.join("locked"), b"ready").unwrap();
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !home.join("release").exists() {
                assert!(std::time::Instant::now() < until);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        } else if change == "blocked" {
            assert!(
                write_catalog_source_model(&home, &change).is_err(),
                "临时路径被目录占用，保存必须明确失败"
            );
        } else {
            write_catalog_source_model(&home, &change).unwrap();
        }
    }

    async fn catalog_source_fixture() -> (
        tempfile::TempDir,
        kaya_core::coordination::engine::CoordinationEngine,
        kaya_core::coordination::work_store::WorkStoreActor,
    ) {
        let dir = tempfile::tempdir().unwrap();
        write_catalog_source_model(dir.path(), "initial").unwrap();
        let (engine, actor) = kaya_core::coordination::engine::CoordinationEngine::spawn(
            dir.path().join("work.sqlite"),
            "device-a".into(),
        )
        .unwrap();
        engine.configure_home(dir.path());
        // 故意保留本进程旧cache；另一app的CRUD不会替此内存发布新目录。
        engine.replace_model_catalog(coordination_model_catalog_from(
            &dir.path().join(".kaya/model-library.json"),
        ));
        (dir, engine, actor)
    }

    async fn catalog_source_observes_child_mutation(change: &str) {
        let (dir, engine, actor) = catalog_source_fixture().await;
        let old = coordination_model_catalog_snapshot(&engine).unwrap();
        assert_eq!(old.catalog().models[0].tool_use, Some(true));
        assert!(old.is_current());
        CatalogSourceChild::spawn(dir.path(), change).finish();
        let new = coordination_model_catalog_snapshot(&engine).unwrap();
        assert!(new.is_current());
        if change == "disabled" {
            assert!(
                new.catalog().models.is_empty(),
                "必须重读真实库，不能复用engine旧目录"
            );
        } else {
            assert_eq!(new.catalog().models[0].tool_use, None);
        }
        assert_eq!(old.catalog().models[0].tool_use, Some(true));
        assert!(
            !old.is_current(),
            "另一进程正式CRUD必须在首写前撤销旧能力票"
        );
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn coordination_catalog_source_child_disable_revokes_old_ticket() {
        catalog_source_observes_child_mutation("disabled").await;
    }

    #[tokio::test]
    async fn coordination_catalog_source_child_capability_change_revokes_old_ticket() {
        catalog_source_observes_child_mutation("capabilities").await;
    }

    #[tokio::test]
    async fn coordination_catalog_source_errors_never_reuse_cached_catalog() {
        let (dir, engine, actor) = catalog_source_fixture().await;
        let path = dir.path().join(".kaya/model-library.json");
        for bad in [
            "{",
            r#"{"version":99}"#,
            r#"{"version":2,"providers":{}}"#,
            r#"{"version":2,"providers":[{}]}"#,
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(
                coordination_model_catalog_snapshot(&engine).is_err(),
                "bad library: {bad}"
            );
        }
        std::fs::remove_file(&path).unwrap();
        let missing = coordination_model_catalog_snapshot(&engine).unwrap();
        assert!(
            missing.catalog().models.is_empty(),
            "缺库是合法空库，不能取旧cache"
        );
        assert!(missing.is_current());
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn coordination_catalog_source_missing_home_or_bad_header_never_issues_ticket() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, actor) = kaya_core::coordination::engine::CoordinationEngine::spawn(
            dir.path().join("work.sqlite"),
            "device-a".into(),
        )
        .unwrap();
        assert!(coordination_model_catalog_snapshot(&engine).is_err());
        engine.configure_home(dir.path());
        std::fs::create_dir_all(dir.path().join(".kaya")).unwrap();
        std::fs::write(
            dir.path().join(".kaya/model-library.json.gate-epoch"),
            [0_u8; 64],
        )
        .unwrap();
        assert!(coordination_model_catalog_snapshot(&engine).is_err());
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn coordination_catalog_source_control_lock_has_no_cache_fallback() {
        let (dir, engine, actor) = catalog_source_fixture().await;
        let child = CatalogSourceChild::spawn(dir.path(), "locked");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !dir.path().join("locked").exists() {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(coordination_model_catalog_snapshot(&engine).is_err());
        std::fs::write(dir.path().join("release"), b"release").unwrap();
        child.finish();
        assert!(coordination_model_catalog_snapshot(&engine)
            .unwrap()
            .is_current());
        actor.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn coordination_catalog_source_inflight_and_failed_save_cannot_issue_ticket() {
        use std::io::Read as _;
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let (dir, engine, actor) = catalog_source_fixture().await;
        let path = dir.path().join(".kaya/model-library.json");
        // 首次Upsert建v2库，下一轮才补一次性迁移标记；先让它完成，FIFO只拦本次保存。
        write_catalog_source_model(dir.path(), "initial").unwrap();
        // 未知顶层键由真实漏斗保留；payload大于pipe容量，能在实际write中确定性停住。
        let mut store = crate::model_library::load_library(&path).unwrap();
        store.insert(
            "test_padding".into(),
            serde_json::Value::String("x".repeat(256 * 1024)),
        );
        std::fs::write(&path, serde_json::to_vec(&store).unwrap()).unwrap();
        let old = coordination_model_catalog_snapshot(&engine).unwrap();
        let backup = PathBuf::from(format!("{}.bak", path.display()));
        if backup.exists() {
            std::fs::remove_file(&backup).unwrap();
        }
        let pending = path.with_extension("kaya-tmp");
        let fifo = std::ffi::CString::new(pending.as_os_str().as_bytes()).unwrap();
        // 真实write_with_backup已做备份、但在写临时文件前停住，无生产注入hook。
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let child = CatalogSourceChild::spawn(dir.path(), "blocked");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !backup.exists() {
            assert!(
                std::time::Instant::now() < until,
                "writer did not reach the real save funnel"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            !old.is_current(),
            "write_with_backup首个文件写入前必须已撤旧票"
        );
        assert!(
            coordination_model_catalog_snapshot(&engine).is_err(),
            "保存未结束不得签出旧目录的新票"
        );
        // 读首字节证明writer已持FIFO fd，余下大payload仍在写；使真实rename确定失败。
        let mut reader = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&pending)
            .unwrap();
        let mut first = [0_u8; 1];
        let read_until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match reader.read(&mut first) {
                Ok(1) => break,
                Ok(0) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                other => panic!("unexpected FIFO first read: {other:?}"),
            }
            assert!(
                std::time::Instant::now() < read_until,
                "writer did not enter real FIFO write"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let held_fifo = pending.with_extension("source-test-pipe");
        std::fs::rename(&pending, &held_fifo).unwrap();
        std::fs::create_dir(&pending).unwrap();
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => bytes.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("FIFO drain failed: {error}"),
            }
            assert!(
                std::time::Instant::now() < read_until,
                "writer did not finish failed save"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        drop(reader);
        assert!(!bytes.is_empty());
        child.finish();
        std::fs::remove_dir(&pending).unwrap();
        std::fs::remove_file(&held_fifo).unwrap();
        assert!(!old.is_current());
        let recovered = coordination_model_catalog_snapshot(&engine).unwrap();
        assert!(recovered.is_current());
        assert_eq!(
            recovered.catalog().models[0].tool_use,
            Some(true),
            "失败保存保留原库；新票仍须从真实原库签出"
        );
        actor.shutdown().await.unwrap();
    }

    #[derive(Default)]
    struct FakeKeys {
        map: HashMap<String, String>,
        /// get 专用失败开关(keychain 读失败的降级路径)。
        fail_get: bool,
        /// Task 6:oauth provider 的 token 包存在集合(本地读,零网络)。
        oauth_tokens: std::collections::HashSet<String>,
        /// 2026-10-27(OpenAI ChatGPT 订阅):oauth provider 的凭据材料
        /// (token + 可选的 ChatGPT 账号身份)。ChatGPT 路径按它判定
        /// (缺账号身份 = 无凭据)。
        oauth_credentials: HashMap<String, OAuthCredential>,
        /// api_key get 调用计数(断言 oauth provider 不读 api_key)。
        gets: std::cell::RefCell<HashMap<String, usize>>,
    }

    impl FakeKeys {
        fn get_calls(&self, key: &str) -> usize {
            self.gets.borrow().get(key).copied().unwrap_or(0)
        }
    }

    impl KeyStore for FakeKeys {
        fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
            self.map.insert(key.to_string(), value.to_string());
            Ok(())
        }
        fn delete(&mut self, key: &str) -> Result<(), String> {
            self.map.remove(key);
            Ok(())
        }
        fn get(&self, key: &str) -> Result<Option<String>, String> {
            *self.gets.borrow_mut().entry(key.to_string()).or_insert(0) += 1;
            if self.fail_get {
                return Err("keychain unavailable (test)".into());
            }
            Ok(self.map.get(key).cloned())
        }
        fn oauth_token_present(&self, provider_id: &str) -> Result<bool, String> {
            if self.fail_get {
                return Err("keychain unavailable (test)".into());
            }
            Ok(self.oauth_tokens.contains(provider_id))
        }
        /// 2026-10-27:一次读出凭据材料(token + 可选的 ChatGPT 账号身份)——
        /// ChatGPT 路径据此判「缺账号身份 = 无凭据」。
        fn oauth_credential(&self, provider_id: &str) -> Result<Option<OAuthCredential>, String> {
            if self.fail_get {
                return Err("keychain unavailable (test)".into());
            }
            Ok(self.oauth_credentials.get(provider_id).cloned())
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        home: PathBuf,
        keys: FakeKeys,
    }

    fn fixture() -> Fixture {
        // 环境覆盖会让 config_home 指向真实配置目录(测试写盘 = 动用户文件),
        // 这里直接失败而不是静默跑到用户目录上。
        assert!(
            std::env::var_os("KIMI_CODE_HOME").is_none()
                && std::env::var_os("CODEX_HOME").is_none()
                && std::env::var_os("CLAUDE_CONFIG_DIR").is_none(),
            "tests inject home; unset KIMI_CODE_HOME / CODEX_HOME / CLAUDE_CONFIG_DIR before running them"
        );
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        Fixture {
            _dir: dir,
            home,
            keys: FakeKeys::default(),
        }
    }

    fn agent_home(f: &Fixture, agent_id: &str) -> PathBuf {
        config_home(agent_id, &f.home)
    }

    fn config_path(f: &Fixture, agent_id: &str) -> PathBuf {
        kaya_core::agents::config::config_path_for(agent_id, &agent_home(f, agent_id)).unwrap()
    }

    fn read_config(f: &Fixture, agent_id: &str) -> String {
        std::fs::read_to_string(config_path(f, agent_id)).unwrap()
    }

    fn backup_path(f: &Fixture, agent_id: &str) -> PathBuf {
        PathBuf::from(format!("{}.bak", config_path(f, agent_id).display()))
    }

    /// 用真实 apply 写一次 agent 配置(等价于 v2.2.0 面板上的「使用」按钮)。
    fn apply(f: &Fixture, agent_id: &str, base_url: &str, key: &str, model: &str, clear: bool) {
        agent_config::apply_config(
            agent_id,
            &agent_home(f, agent_id),
            &ModelConfigApplyArgs {
                base_url: base_url.into(),
                api_key: key.into(),
                model: model.into(),
                clear_api_key: clear,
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

    fn status(f: &Fixture, agent_id: &str) -> ModelConfigStatus {
        get_status(agent_id, &agent_home(f, agent_id)).unwrap()
    }

    fn file_key(f: &Fixture, agent_id: &str) -> Option<String> {
        current_api_key(agent_id, &agent_home(f, agent_id))
    }

    /// v1 形状的端点 fixture 入参(base_url + model + wire + enabled)——
    /// 测试构造的便利输入;`entry()` 把它拆成 v2 形状:端点去掉 model,
    /// model 按 id 归并进 provider.models(protocols 记切片归属)。
    #[derive(Clone)]
    struct Ep {
        base_url: String,
        model: String,
        wire: String,
        enabled: bool,
    }

    fn ep(base_url: &str, model: &str) -> Ep {
        Ep {
            base_url: base_url.into(),
            model: model.into(),
            wire: "chat".into(),
            enabled: true,
        }
    }

    /// chat 端点 fixture(v2 不带 model;服务 chat 归属的模型经
    /// `model_fixture(id, &["chat"])` 显式进 models)。
    fn chat_ep(base_url: &str) -> ChatEndpointV2 {
        ChatEndpointV2 {
            base_url: base_url.into(),
            reasoning_model: None,
            thinking: "auto".into(),
            max_context_messages: None,
            enabled: true,
        }
    }

    /// 模型 fixture(启用 + 指定协议归属;slug 由 `entry()` 统一定格)。
    fn model_fixture(id: &str, protocols: &[&str]) -> ProviderModel {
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

    /// 旧 `entry(id, anthropic, openai)` 的 v2 平移,返回 ModelProvider:
    /// - name = `entry {id}`(显示名断言沿用);
    /// - id 是 `m_` 形状时定格 `legacy_entry_id = Some(id)`(模拟迁移来的
    ///   provider —— legacy 别名 `kaya/<m_id>` 连续性与 legacy 载体绑定的
    ///  解析都靠它);`p_` 形状 = 全新 provider;
    /// - models = 各切片 model 按 id 去重合并(protocols 记切片归属),
    ///   slug 按 `derive_slug(model_id, provider_id, taken)` 定格(生产
    ///   upsert 同款闸);需要「slug 缺失回退」的用例自行把 model.slug
    ///   置 None。
    fn entry(id: &str, anthropic: Option<Ep>, openai: Option<Ep>) -> ModelProvider {
        fn to_v2(ep: &Ep) -> ProviderEndpointV2 {
            ProviderEndpointV2 {
                base_url: ep.base_url.clone(),
                wire: ep.wire.clone(),
                enabled: ep.enabled,
            }
        }
        let mut models: Vec<ProviderModel> = Vec::new();
        for (ep, protocol) in [(&anthropic, "anthropic"), (&openai, "openai")]
            .into_iter()
            .filter_map(|(e, p)| e.as_ref().map(|e| (e, p)))
        {
            if ep.model.trim().is_empty() {
                continue;
            }
            if let Some(m) = models.iter_mut().find(|m| m.id == ep.model) {
                m.protocols.push(protocol.to_string());
            } else {
                models.push(model_fixture(&ep.model, &[protocol]));
            }
        }
        let mut taken = std::collections::HashSet::new();
        for m in &mut models {
            m.slug = crate::model_library::derive_slug(&m.id, id, &taken);
            if let Some(s) = &m.slug {
                taken.insert(s.clone());
            }
        }
        ModelProvider {
            id: id.into(),
            name: format!("entry {id}"),
            preset_id: None,
            chat: None,
            anthropic: anthropic.as_ref().map(to_v2),
            openai: openai.as_ref().map(to_v2),
            auth_kind: None,
            legacy_entry_id: id.starts_with("m_").then(|| id.to_string()),
            models,
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: std::collections::BTreeMap::new(),
        }
    }

    /// 老 binding 形状(裸字符串,via_gateway 待回填 None)—— legacy 载体
    /// fixture(存量库的形状;via=None 按 false,期望态落 Revoke;经
    /// provider 的 `legacy_entry_id` 解析回 (provider, 唯一服务模型))。
    fn store_with(bindings: &[(&str, &str)]) -> Map<String, Value> {
        store_with_via(
            &bindings
                .iter()
                .map(|(a, e)| (*a, *e, None))
                .collect::<Vec<_>>(),
        )
    }

    /// legacy 载体绑定(`{entry_id, via_gateway}` 老对象形状)的 store 构造。
    fn store_with_via(bindings: &[(&str, &str, Option<bool>)]) -> Map<String, Value> {
        let mut store = Map::new();
        for (agent_id, entry_id, via) in bindings {
            assert!(set_binding(&mut store, agent_id, entry_id, *via));
        }
        store
    }

    /// 新形状绑定(`{provider_id, model_id, via_gateway}`,生产 Bind 的
    /// 落盘形状)的 store 构造:model 取 provider 里服务该 agent 协议的
    /// 首个启用模型(fixture 按族单模型构造;多模型同族的用例显式走
    /// `set_binding_v2`)。
    fn store_bound_via(bindings: &[(&str, &ModelProvider, bool)]) -> Map<String, Value> {
        let mut store = Map::new();
        for (agent_id, p, via) in bindings {
            let protocol = protocol_for(agent_id).unwrap();
            let model = p
                .models
                .iter()
                .find(|m| m.enabled && model_protocol_covers(m, protocol))
                .unwrap_or_else(|| panic!("fixture provider {} 没有服务 {agent_id} 的模型", p.id));
            assert!(set_binding_v2(&mut store, agent_id, &p.id, &model.id, *via));
        }
        store
    }

    /// 单模型 fixture 的模型引用(断言别名 / 调 expected_form 用)。
    fn only_model(p: &ModelProvider) -> &ProviderModel {
        assert_eq!(p.models.len(), 1, "fixture 必须是单模型: {p:?}");
        &p.models[0]
    }

    /// `expected_form` 的全量投影入参(2026-10-19 Task 9):单 provider 的
    /// 全部同协议启用模型(凭据就绪 = 该 provider 自己)。多 provider 的
    /// 编排用例直接调 `project_catalog_rows`。
    fn projection_of(p: &ModelProvider, agent_id: &str) -> Vec<CatalogProjectionRow> {
        let Some(protocol) = protocol_for(agent_id) else {
            return Vec::new();
        };
        let Some(model) = p
            .models
            .iter()
            .find(|m| m.enabled && model_protocol_covers(m, protocol))
        else {
            return Vec::new();
        };
        let ready: HashSet<String> = [p.id.clone()].into_iter().collect();
        project_catalog_rows(
            std::slice::from_ref(p),
            agent_id,
            &p.id,
            &model.id,
            &CredentialGate::authoritative(&ready),
            false,
        )
    }

    /// 显式用户动作(Bind / 重新接入)的收敛:force_apply 绕过 §17.4 的
    /// Skipped 落点与漂移裁决,无标记无配置也按期望形态写。
    fn sync_force(
        f: &mut Fixture,
        providers: &[ModelProvider],
        store: &mut Map<String, Value>,
        agent_id: &str,
        mode: &GatewaySyncMode,
    ) -> (Vec<AgentSyncOutcome>, bool) {
        sync_agents_with(
            &f.home,
            providers,
            store,
            &mut f.keys,
            agent_config::codex_catalog_covers,
            agent_config::codex_catalog_metadata_covers,
            mode,
            Some(agent_id),
        )
    }

    fn action_of(outcomes: &[AgentSyncOutcome], agent_id: &str) -> SyncAction {
        outcomes
            .iter()
            .find(|o| o.agent_id == agent_id)
            .unwrap_or_else(|| panic!("no outcome for {agent_id}: {outcomes:?}"))
            .action
            .clone()
    }

    /// 登记跑全部四个 agent 的简写(测试里绝大多数场景)。
    fn adopt_all(
        f: &Fixture,
        providers: &[ModelProvider],
        store: &mut Map<String, Value>,
    ) -> (Vec<AgentSyncOutcome>, bool) {
        adopt_bindings(&f.home, None, providers, store, &f.keys)
    }

    fn binding_of(store: &Map<String, Value>, agent_id: &str) -> Option<String> {
        bindings_of(store).get(agent_id).cloned()
    }

    /// 2026-10-15 round-3:bindings_changed 现在合法包含 kaya_managed 托管
    /// 标志的回写(apply → true / 撤除 → false)。「sync 不动绑定」的旧断言
    /// 口径改为:entry_id 与 via_gateway 不变(标志回写不算动绑定)。
    fn assert_binding_intact(
        store: &Map<String, Value>,
        agent_id: &str,
        entry_id: &str,
        via: Option<bool>,
    ) {
        let detail = bindings_detail_of(store);
        let b = detail
            .get(agent_id)
            .unwrap_or_else(|| panic!("{agent_id} 应有绑定"));
        assert_eq!(b.provider_id, entry_id, "{agent_id} 绑定目标不变");
        assert_eq!(b.via_gateway, via, "{agent_id} via_gateway 不变");
    }

    /// 直接落一份 codex profile(字段值与库一致),用于 catalog drift 判定:
    /// `catalog` 为 Some 时写 `model_catalog_json` 指针。
    fn seed_codex_profile(
        f: &Fixture,
        base_url: &str,
        key: &str,
        model: &str,
        catalog: Option<&Path>,
    ) {
        let path = config_path(f, "codex");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut text = String::new();
        if let Some(c) = catalog {
            // 用 toml 序列化而非手拼字符串:Windows 路径反斜杠(如 `\U`)在
            // TOML basic string 里会被当转义序列,手拼产物直接解析失败。
            let line = toml::Value::String(c.display().to_string()).to_string();
            text.push_str(&format!("model_catalog_json = {line}\n"));
        }
        text.push_str(&format!(
            "model_provider = \"kaya\"\nmodel = \"{model}\"\n\n\
             [model_providers.kaya]\nname = \"kaya\"\nbase_url = \"{base_url}\"\n\
             wire_api = \"responses\"\nexperimental_bearer_token = \"{key}\"\n"
        ));
        if agent_config::gateway_alias_entry_id(base_url, model).is_some() {
            text.push_str(&format!(
                "\n[model_providers.kaya.http_headers]\n{} = \"{}\"\n",
                kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER,
                kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER_DISABLED_VALUE,
            ));
        }
        std::fs::write(&path, text).unwrap();
    }

    const CODEX_BASE: &str = "https://api.deepseek.com/v1";
    const CODEX_MODEL: &str = "deepseek-flash";

    const KIMI_BASE: &str = "https://api.kimi.com/coding/v1";
    const KIMI_MODEL: &str = "kimi-for-coding";

    #[test]
    fn displaced_only_context_revoke_paths_keep_user_control() {
        for mode in ["unbind", "gateway_off", "dangling", "boot"] {
            for current in [None, Some("262144"), Some("1048576")] {
                let mut f = fixture();
                let root = f.home.join(".kaya");
                let cfg = config_path(&f, "claude-code");
                std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
                std::fs::write(&cfg, "{}").unwrap();
                kaya_core::agents::config_snapshot::capture_if_needed(
                    &root,
                    "claude-code",
                    &cfg,
                    false,
                )
                .unwrap();
                let mut snap =
                    kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code")
                        .unwrap();
                snap.keys.clear();
                snap.keys
                    .insert("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS".into(), None);
                kaya_core::agents::config_snapshot::write_snapshot(&root, &snap).unwrap();
                kaya_core::agents::config_snapshot::record_adopted_value(
                    &root,
                    "claude-code",
                    "env.CLAUDE_CODE_MAX_CONTEXT_TOKENS",
                    "1048576",
                    Some(serde_json::json!("128000")),
                )
                .unwrap();
                let obj = current
                    .map(|v| serde_json::json!({"env":{"CLAUDE_CODE_MAX_CONTEXT_TOKENS":v}}))
                    .unwrap_or(serde_json::json!({}));
                std::fs::write(&cfg, obj.to_string()).unwrap();
                let e = entry(
                    "p_d15c0001",
                    Some(ep("https://ds.example/anthropic", "model")),
                    None,
                );
                let mut store = store_bound_via(&[("claude-code", &e, true)]);
                match mode {
                    "unbind" => {
                        unapply_agent("claude-code", &f.home).unwrap();
                    }
                    "gateway_off" => {
                        sync_force(
                            &mut f,
                            &[e],
                            &mut store,
                            "claude-code",
                            &GatewaySyncMode::Disabled,
                        );
                    }
                    "dangling" => {
                        reconcile_dangling_binding("claude-code", &f.home, &[], &mut store)
                            .unwrap();
                    }
                    _ => {
                        let reports =
                            kaya_core::agents::config_snapshot::restore_orphaned_snapshots(
                                &root,
                                &|_| false,
                                &|_| Some(cfg.clone()),
                            );
                        assert_eq!(reports.len(), 1);
                    }
                }
                let after: Value =
                    serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
                let expected = if current == Some("1048576") {
                    Some("128000")
                } else {
                    current
                };
                assert_eq!(
                    after["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"].as_str(),
                    expected,
                    "{mode}"
                );
                unapply_agent("claude-code", &f.home).unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&std::fs::read_to_string(&cfg).unwrap()).unwrap(),
                    after
                );
            }
        }
    }

    #[test]
    fn codex_sync_revoke_effort_matrix() {
        for reason in ["gateway_off", "via_off", "provider_deleted"] {
            for tune in [false, true] {
                let mut f = fixture();
                let id = "p_c0de0001";
                f.keys.map.insert(api_key_name(id), "sk-test".into());
                let e = entry(id, None, Some(ep("https://ds.example/v1", "deepseek-v4")));
                let mut entries = vec![e];
                let mut store = store_bound_via(&[("codex", &entries[0], true)]);
                let gw = gw_snapshot(19737, false, &["codex"]);
                let (outcomes, _) = sync_force(
                    &mut f,
                    &entries,
                    &mut store,
                    "codex",
                    &GatewaySyncMode::Active(gw.clone()),
                );
                assert_eq!(action_of(&outcomes, "codex"), SyncAction::Applied);
                let path = config_path(&f, "codex");
                let mut table = kaya_core::agents::config::read_toml_table(&path).unwrap();
                table.insert(
                    "model_reasoning_effort".into(),
                    toml::Value::String("high".into()),
                );
                if tune {
                    table.insert(
                        "notify".into(),
                        toml::Value::Array(vec![toml::Value::String("notify".into())]),
                    );
                }
                std::fs::write(&path, toml::to_string(&table).unwrap()).unwrap();
                let base = agent_home(&f, "codex").join("config.toml");
                let base_text = "model_reasoning_effort = 'low'\n";
                std::fs::write(&base, base_text).unwrap();
                if reason == "via_off" {
                    set_via_gateway(&mut store, "codex", false);
                }
                if reason == "provider_deleted" {
                    entries.clear();
                }
                let mode = if reason == "gateway_off" {
                    GatewaySyncMode::Disabled
                } else {
                    GatewaySyncMode::Active(gw)
                };
                for _ in 0..2 {
                    sync_force(&mut f, &entries, &mut store, "codex", &mode);
                    assert_eq!(std::fs::read_to_string(&base).unwrap(), base_text);
                    if tune {
                        let result = kaya_core::agents::config::read_toml_table(&path).unwrap();
                        assert!(!result.contains_key("model_reasoning_effort"));
                        assert!(result.contains_key("notify"));
                    } else {
                        assert!(!path.exists(), "{reason}");
                    }
                }
            }
        }
    }

    #[test]
    fn protocol_and_endpoint_mapping_mirrors_frontend() {
        assert_eq!(protocol_for("claude-code"), Some("anthropic"));
        for agent in ["kimi-code", "opencode", "codex"] {
            assert_eq!(protocol_for(agent), Some("openai"), "{agent}");
        }
        assert_eq!(protocol_for("future-agent"), None);

        let both = entry(
            "p_00000001",
            Some(ep("https://a.example/v1", "am")),
            Some(ep("https://o.example/v1", "om")),
        );
        assert_eq!(
            endpoint_for(&both, "claude-code").unwrap().base_url,
            "https://a.example/v1"
        );
        assert_eq!(
            endpoint_for(&both, "codex").unwrap().base_url,
            "https://o.example/v1"
        );
        // v2:端点不带 model;模型 id 从绑定取,models 表按切片归属记录。
        assert_eq!(
            resolved_endpoint(&both, "kimi-code").unwrap().base_url,
            "https://o.example/v1"
        );
        assert_eq!(both.models.len(), 2);
        assert_eq!(both.models[0].id, "am");
        assert_eq!(both.models[0].protocols, vec!["anthropic".to_string()]);
        assert_eq!(both.models[1].id, "om");
        assert_eq!(both.models[1].protocols, vec!["openai".to_string()]);
        // 未知 agent:协议未知 → 两个解析器都回 None。
        assert!(endpoint_for(&both, "future-agent").is_none());
        assert!(resolved_endpoint(&both, "future-agent").is_none());

        // openai 协议回退 chat(与前端 resolveEndpoint 一致);anthropic 不回退。
        let chat_only = ModelProvider {
            chat: Some(chat_ep("https://chat.example/v1")),
            models: vec![model_fixture("cm", &["chat"])],
            ..entry("p_00000002", None, None)
        };
        assert_eq!(
            resolved_endpoint(&chat_only, "opencode").unwrap().base_url,
            "https://chat.example/v1"
        );
        assert!(endpoint_for(&chat_only, "opencode").is_none());
        assert!(resolved_endpoint(&chat_only, "claude-code").is_none());

        // base_url trim 后为空 → 不可解析(model 维度由绑定 / models 表承载)。
        let blank_base = entry("p_00000003", None, Some(ep("   ", "m")));
        assert!(endpoint_for(&blank_base, "codex").is_none());
        assert!(resolved_endpoint(&blank_base, "codex").is_none());
        let no_models = entry("p_00000004", Some(ep("https://a.example/v1", " ")), None);
        assert!(no_models.models.is_empty(), "空 model 不进 models 表");
        assert!(resolve_binding_target(
            &Binding {
                provider_id: "p_00000004".into(),
                model_id: Some("x".into()),
                via_gateway: Some(true),
                kaya_managed: None,
                only_bound_model: false,
                global_takeover: false,
                legacy: false,
            },
            "claude-code",
            std::slice::from_ref(&no_models),
        )
        .is_none());
    }

    // —— §3.2 登记 ——

    #[test]
    fn adopt_registers_unique_match_once() {
        let mut f = fixture();
        let e = entry("p_0000a001", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        // v2.2.0 的「使用」按钮写过的配置(库里当时没有绑定记录)。
        apply(&f, "kimi-code", KIMI_BASE, "sk-old", KIMI_MODEL, false);
        // 2026-10-12 三元组:kaya 写配置时 key 同时进 keychain,fixture 补
        // 齐同一现场(配置里的明文 key 与条目 keychain key 相等才算 Unique)。
        f.keys
            .map
            .insert(api_key_name("p_0000a001"), "sk-old".to_string());

        let mut store = Map::new();
        let (outcomes, changed) = adopt_all(&f, std::slice::from_ref(&e), &mut store);
        assert!(changed);
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        assert_eq!(
            binding_of(&store, "kimi-code").as_deref(),
            Some("p_0000a001")
        );
        // Task 8:认领写的是新形状绑定(provider + model)。
        assert_eq!(
            bindings_detail_of(&store)
                .get("kimi-code")
                .and_then(|b| b.model_id.as_deref()),
            Some(KIMI_MODEL)
        );
        // §17.2:直连形态认领回 via_gateway = Some(false)(新绑定默认不走
        // 网关的同口径)。
        assert_eq!(
            bindings_detail_of(&store)
                .get("kimi-code")
                .and_then(|b| b.via_gateway),
            Some(false)
        );
        // 幂等:第二次不再改动(调用方据此跳过落盘)。
        let (_, changed) = adopt_all(&f, &[e], &mut store);
        assert!(!changed);
    }

    /// B1 复现场景:用户自己手写的配置——端点与库里某条条目逐字相同,但
    /// **没有 kaya 标记**——绝不能被认领。认领的后果实测过:此后删掉那条
    /// 条目,收敛走 un-apply,用户自己的 base_url / model / 明文 token
    /// 会被静默删光(只剩他自己的 permissions)。
    #[test]
    fn adopt_never_claims_handwritten_config_without_kaya_marker() {
        let mut f = fixture();
        // ① claude-code:用户自己的 settings.json(env + permissions),
        //    modelPicker 里是他自己写的行(无 kaya 标记)。
        let path = config_path(&f, "claude-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://anthropic-proxy.example/v1",
                 "ANTHROPIC_MODEL":"claude-sonnet-4-5","ANTHROPIC_AUTH_TOKEN":"sk-mine"},
               "permissions":{"allow":["Bash"]},
               "modelPicker":{"options":[{"model":"claude-sonnet-4-5","label":"我的行"}]}}"#,
        )
        .unwrap();
        // ② kimi-code:用户自己的 provider(名字不是 kaya-switch)。
        let kimi_path = config_path(&f, "kimi-code");
        std::fs::create_dir_all(kimi_path.parent().unwrap()).unwrap();
        std::fs::write(
            &kimi_path,
            format!(
                "default_model = \"mine/main\"\n\n[providers.\"mine\"]\ntype = \"openai\"\n\
                 base_url = \"{KIMI_BASE}\"\napi_key = \"sk-mine\"\n\n\
                 [models.\"mine/main\"]\nprovider = \"mine\"\nmodel = \"{KIMI_MODEL}\"\n"
            ),
        )
        .unwrap();
        // ③ opencode:用户自己的 provider。
        let oc_path = config_path(&f, "opencode");
        std::fs::create_dir_all(oc_path.parent().unwrap()).unwrap();
        std::fs::write(
            &oc_path,
            r#"{"model":"mine/m1","provider":{"mine":{"options":{"baseURL":"https://o.example/v1","apiKey":"sk-mine"}}}}"#,
        )
        .unwrap();

        let mut store = Map::new();
        let (outcomes, changed) = adopt_all(
            &f,
            &[
                entry(
                    "p_0000a001",
                    Some(ep(
                        "https://anthropic-proxy.example/v1",
                        "claude-sonnet-4-5",
                    )),
                    None,
                ),
                entry("p_0000a002", None, Some(ep(KIMI_BASE, KIMI_MODEL))),
                entry("p_0000a003", None, Some(ep("https://o.example/v1", "m1"))),
            ],
            &mut store,
        );
        assert!(!changed, "手配配置不得被认领");
        assert!(bindings_of(&store).is_empty());
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Skipped);
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Skipped);
        assert_eq!(action_of(&outcomes, "opencode"), SyncAction::Skipped);
        // 对照:同一个端点 + kaya 标记 → 正常认领(证明不是「端点匹配整体失效」)。
        apply(&f, "kimi-code", KIMI_BASE, "sk-old", KIMI_MODEL, false);
        // 2026-10-12 三元组:条目的 keychain key 与配置明文 key 对齐。
        f.keys
            .map
            .insert(api_key_name("p_0000a002"), "sk-old".to_string());
        let mut store = Map::new();
        let (_, changed) = adopt_all(
            &f,
            &[entry("p_0000a002", None, Some(ep(KIMI_BASE, KIMI_MODEL)))],
            &mut store,
        );
        assert!(changed);
        assert_eq!(
            binding_of(&store, "kimi-code").as_deref(),
            Some("p_0000a002")
        );
    }

    /// codex 旧布局(2026-09-09 前 kaya 直接写官方 base config.toml)没有
    /// profile 文件,但 base 里的 `model_provider = "kaya"` 就是 kaya 标记
    /// —— 还没重新 apply 过的升级用户必须能被认领。
    #[test]
    fn adopt_accepts_codex_legacy_base_config_marker() {
        let f = fixture();
        let legacy = agent_home(&f, "codex").join("config.toml");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(
            &legacy,
            "model_provider = \"kaya\"\nmodel = \"deepseek-chat\"\n\n\
             [model_providers.\"kaya\"]\nname = \"kaya\"\n\
             base_url = \"https://api.deepseek.com/v1\"\nexperimental_bearer_token = \"sk-1\"\n",
        )
        .unwrap();
        assert!(has_kaya_marker("codex", &f.home).unwrap());

        // 用户自己的 base config(指向官方 openai)→ 不是标记。
        let own = fixture();
        let own_path = agent_home(&own, "codex").join("config.toml");
        std::fs::create_dir_all(own_path.parent().unwrap()).unwrap();
        std::fs::write(
            &own_path,
            "model_provider = \"openai\"\nmodel = \"gpt-5\"\n",
        )
        .unwrap();
        assert!(!has_kaya_marker("codex", &own.home).unwrap());

        // 标记判定与 apply 写入点一致:profile 含顶层 `model_provider` 即认
        // (方案 B 布局,round-1 F2)。
        apply(&f, "codex", "https://api.deepseek.com/v1", "sk", "m", false);
        assert!(config_path(&f, "codex").exists());
        assert!(has_kaya_marker("codex", &f.home).unwrap());
    }

    /// review round-1 F2(2026-10-15):Agent Tune 也写 codex profile
    /// (`tui.status_line` / `notify` / `model_auto_compact_token_limit`,
    /// 不含模型键)—— profile 文件存在不再是 marker 充分条件,必须含
    /// `model_provider`(kaya 写入形态)才算;profile 损坏按 Err 上抛,
    /// 不当「没有标记」放行。
    #[test]
    fn codex_marker_requires_model_provider_key_in_profile() {
        let f = fixture();
        let profile = config_path(&f, "codex");
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        // tune-only profile(无模型键)→ 不是 marker。
        std::fs::write(
            &profile,
            "model_auto_compact_token_limit = 272000\n\n[tui]\nstatus_line = [\"model-with-context\"]\n",
        )
        .unwrap();
        assert!(
            !has_kaya_marker("codex", &f.home).unwrap(),
            "tune-only profile 不得算 kaya 模型标记"
        );
        // 损坏的 profile → Err(读失败按失败处理,不放行)。独立 fixture:
        // 坏文件留着会让后续 apply 读 profile 时报错。
        let broken = fixture();
        let broken_profile = config_path(&broken, "codex");
        std::fs::create_dir_all(broken_profile.parent().unwrap()).unwrap();
        std::fs::write(&broken_profile, "not [valid").unwrap();
        assert!(
            has_kaya_marker("codex", &broken.home).is_err(),
            "损坏的 profile 必须按 Err 上抛"
        );
        // sync 写入形态(含 model_provider)→ marker。
        apply(&f, "codex", "https://api.deepseek.com/v1", "sk", "m", false);
        assert!(has_kaya_marker("codex", &f.home).unwrap());
    }

    /// review round-2 收紧(2026-10-15):marker 判定与 `codex_strip_legacy`
    /// 摘除清单同三面(顶层 model_provider / `[model_providers."kaya"]` 块 /
    /// 指向 kaya catalog 的指针,任一命中即算);profile 无 kaya 痕迹时继续
    /// 查 base 旧布局,不提前回 false。
    #[test]
    fn codex_marker_covers_partial_profile_and_base_fallthrough() {
        // 用户手删 model_provider 单行,留下 provider 块 → 仍是 marker。
        let f = fixture();
        let profile = config_path(&f, "codex");
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(
            &profile,
            "[model_providers.kaya]\nbase_url = \"https://api.deepseek.com/v1\"\n",
        )
        .unwrap();
        assert!(
            has_kaya_marker("codex", &f.home).unwrap(),
            "残存 [model_providers.kaya] 块必须算 marker"
        );
        // 只剩 catalog 指针 → 仍是 marker。
        std::fs::write(
            &profile,
            "model_catalog_json = \"/home/u/.codex/kaya-model-catalog.json\"\n",
        )
        .unwrap();
        assert!(
            has_kaya_marker("codex", &f.home).unwrap(),
            "残存 kaya catalog 指针必须算 marker"
        );
        // 指向别的 catalog → 不算(kaya 锚是文件名后缀)。
        std::fs::write(
            &profile,
            "model_catalog_json = \"/home/u/.codex/mine.json\"\n",
        )
        .unwrap();
        assert!(!has_kaya_marker("codex", &f.home).unwrap());
        // tune-only profile + base 旧布局 marker → 继续查 base,命中。
        std::fs::write(&profile, "model_auto_compact_token_limit = 272000\n").unwrap();
        std::fs::write(
            profile.parent().unwrap().join(CODEX_BASE_CONFIG_FILE),
            "model_provider = \"kaya\"\n",
        )
        .unwrap();
        assert!(
            has_kaya_marker("codex", &f.home).unwrap(),
            "profile 无痕迹时不得遮蔽 base 旧布局 marker"
        );
    }

    #[test]
    fn adopt_skips_ambiguous_unmatched_and_empty_config() {
        let matched = || entry("p_0000a001", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let twin = || entry("p_0000a002", None, Some(ep(KIMI_BASE, KIMI_MODEL)));

        // ≥2 条同端点且同 key(真实重复账号,upsert 已拦、只可能来自
        // 2026-10-12 前的存量库)= 歧义 → 不登记。不同 key 的多账号由
        // `adopt_disambiguates_same_endpoint_entries_by_key` 覆盖。
        let mut f = fixture();
        apply(&f, "kimi-code", KIMI_BASE, "sk", KIMI_MODEL, false);
        f.keys
            .map
            .insert(api_key_name("p_0000a001"), "sk".to_string());
        f.keys
            .map
            .insert(api_key_name("p_0000a002"), "sk".to_string());
        let mut store = Map::new();
        let (_, changed) = adopt_all(&f, &[matched(), twin()], &mut store);
        assert!(!changed);
        assert!(bindings_of(&store).is_empty());

        // 值不匹配(用户自己配的 / 改过)→ 不登记。
        let mut store = Map::new();
        let other = entry(
            "p_0000a003",
            None,
            Some(ep("https://other.example/v1", "m")),
        );
        let (_, changed) = adopt_all(&f, &[other], &mut store);
        assert!(!changed);
        assert!(bindings_of(&store).is_empty());

        // 配置文件为空(从没用过 kaya)→ 不登记。
        let fresh = fixture();
        let mut store = Map::new();
        let (_, changed) = adopt_all(&fresh, &[matched()], &mut store);
        assert!(!changed);
        assert!(bindings_of(&store).is_empty());
    }

    #[test]
    fn adopt_never_rewrites_an_existing_binding() {
        let f = fixture();
        apply(&f, "kimi-code", KIMI_BASE, "sk", KIMI_MODEL, false);
        let mut store = store_with(&[("kimi-code", "m_0000ffff")]);
        let (_, changed) = adopt_all(
            &f,
            &[entry("p_0000a001", None, Some(ep(KIMI_BASE, KIMI_MODEL)))],
            &mut store,
        );
        assert!(!changed);
        assert_eq!(
            binding_of(&store, "kimi-code").as_deref(),
            Some("m_0000ffff")
        );
    }

    #[test]
    fn adopt_matches_anthropic_endpoint_for_claude() {
        let mut f = fixture();
        let base = "https://anthropic-proxy.example/v1";
        apply(&f, "claude-code", base, "sk", "claude-sonnet-4-5", false);
        // 2026-10-12 三元组:keychain 里补上该条目的 key(与配置明文一致)。
        f.keys
            .map
            .insert(api_key_name("p_0000a009"), "sk".to_string());
        let mut store = Map::new();
        let claude = entry("p_0000a009", Some(ep(base, "claude-sonnet-4-5")), None);
        // 同一 (base_url, model) 的 openai 端点 provider 不该被 claude 认领。
        let openai_twin = entry("p_0000a00a", None, Some(ep(base, "claude-sonnet-4-5")));
        let (_, changed) = adopt_all(&f, &[openai_twin, claude], &mut store);
        assert!(changed);
        assert_eq!(
            binding_of(&store, "claude-code").as_deref(),
            Some("p_0000a009")
        );
    }

    // —— 2026-10-12 多账号:登记的三元组匹配(端点 + key)与 B/C 兜底 ——

    /// 同供应商同端点的两个账号条目:配置里的明文 key 决定认领到哪一条。
    /// 二元组时代这场景恒 Ambiguous 永不认领;存量重复库(2026-10-07 查重
    /// 闸之前建的)由此获得比现状**更好**的恢复路径(评审 C)。
    #[test]
    fn adopt_disambiguates_same_endpoint_entries_by_key() {
        let mut f = fixture();
        apply(
            &f,
            "kimi-code",
            KIMI_BASE,
            "sk-account-b",
            KIMI_MODEL,
            false,
        );
        f.keys
            .map
            .insert(api_key_name("p_aa000001"), "sk-account-a".to_string());
        f.keys
            .map
            .insert(api_key_name("p_bb000002"), "sk-account-b".to_string());
        let a = entry("p_aa000001", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let b = entry("p_bb000002", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = Map::new();
        let (_, changed) = adopt_all(&f, &[a, b], &mut store);
        assert!(changed);
        assert_eq!(
            binding_of(&store, "kimi-code").as_deref(),
            Some("p_bb000002")
        );
    }

    /// 配置 key 与所有候选都不同 → NoMatch 不认领(凭据不属于任何条目);
    /// 同一判定喂给陈旧检测会报残迹,用户补救路径不变(点「使用」重新收敛)。
    #[test]
    fn adopt_key_mismatch_is_no_match_and_reports_stale() {
        let mut f = fixture();
        apply(&f, "kimi-code", KIMI_BASE, "sk-outside", KIMI_MODEL, false);
        f.keys
            .map
            .insert(api_key_name("p_aa000001"), "sk-account-a".to_string());
        let e = || entry("p_aa000001", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = Map::new();
        let (_, changed) = adopt_all(&f, &[e()], &mut store);
        assert!(!changed);
        assert!(bindings_of(&store).is_empty());
        assert!(stale_kaya_config(
            "kimi-code",
            &f.home,
            &[e()],
            &Map::new(),
            &f.keys
        ));
    }

    /// B 兜底:配置里取不到明文 key(claude 的托管字段被用户删掉)时退回
    /// 二元组旧行为 —— 单候选仍 Unique 认领;多候选仍 Ambiguous 不认领。
    /// 不得比三元组引入前更差。
    #[test]
    fn adopt_falls_back_to_binary_when_config_key_unavailable() {
        let f = fixture();
        let base = "https://anthropic-proxy.example/v1";
        apply(&f, "claude-code", base, "sk", "claude-sonnet-4-5", false);
        // 用户把托管 key 字段删了:端点与 kaya 标记还在,key 不可得。
        let path = config_path(&f, "claude-code");
        let mut obj: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        obj["env"]
            .as_object_mut()
            .unwrap()
            .remove("ANTHROPIC_AUTH_TOKEN");
        std::fs::write(&path, serde_json::to_string(&obj).unwrap()).unwrap();
        assert!(current_plaintext_api_key("claude-code", &agent_home(&f, "claude-code")).is_none());
        // 单候选:退回旧行为 → Unique 认领。
        let e = || entry("p_cc000001", Some(ep(base, "claude-sonnet-4-5")), None);
        let twin = || entry("p_cc000002", Some(ep(base, "claude-sonnet-4-5")), None);
        let mut store = Map::new();
        let (_, changed) = adopt_all(&f, &[e()], &mut store);
        assert!(changed);
        assert_eq!(
            binding_of(&store, "claude-code").as_deref(),
            Some("p_cc000001")
        );
        // 多候选:退回旧行为 → Ambiguous 不认领(与旧版一致)。
        let mut store = Map::new();
        let (_, changed) = adopt_all(&f, &[e(), twin()], &mut store);
        assert!(!changed);
        assert!(bindings_of(&store).is_empty());
    }

    /// B 兜底:keychain 读失败同样退回旧行为(单候选 Unique)—— 读不出
    /// 就无法证明区别,但绝不把原本能 Unique 的匹配降级成「匹配不上」。
    #[test]
    fn adopt_falls_back_to_binary_when_keychain_unreadable() {
        let mut f = fixture();
        apply(&f, "kimi-code", KIMI_BASE, "sk", KIMI_MODEL, false);
        f.keys.fail_get = true;
        let e = entry("p_aa000001", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = Map::new();
        let (_, changed) = adopt_all(&f, &[e], &mut store);
        assert!(changed);
        assert_eq!(
            binding_of(&store, "kimi-code").as_deref(),
            Some("p_aa000001")
        );
    }

    /// codex 的 env_key 形态(变量名而非 key 本体)在三元组里按「key 不可
    /// 得」处理:退回二元组,单候选照常认领;`current_api_key`(同步比对
    /// 口径)仍把 env_key 算作「已带凭据」,两个口径互不干扰。
    #[test]
    fn adopt_codex_env_key_config_uses_binary_fallback() {
        let f = fixture();
        let path = config_path(&f, "codex");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!(
                "model_provider = \"kaya\"\nmodel = \"{CODEX_MODEL}\"\n\n\
                 [model_providers.kaya]\nname = \"kaya\"\nbase_url = \"{CODEX_BASE}\"\n\
                 wire_api = \"responses\"\nenv_key = \"MY_CODEX_KEY\"\n"
            ),
        )
        .unwrap();
        assert!(
            current_plaintext_api_key("codex", &agent_home(&f, "codex")).is_none(),
            "env_key 是变量名,不是明文 key"
        );
        assert_eq!(
            current_api_key("codex", &agent_home(&f, "codex")).as_deref(),
            Some("MY_CODEX_KEY"),
            "同步口径不变:env_key 仍算已配置"
        );
        let e = entry("p_dd000001", None, Some(ep(CODEX_BASE, CODEX_MODEL)));
        let mut store = Map::new();
        let (_, changed) = adopt_all(&f, &[e], &mut store);
        assert!(changed);
        assert_eq!(binding_of(&store, "codex").as_deref(), Some("p_dd000001"));
    }

    /// MAJOR-1(2026-09-10 复审):升级前删掉条目留下的**存量残迹** —— 有 kaya
    /// 标记、没有绑定记录、库里已无任何条目与之对应。只报不改:没有绑定就
    /// 没有「这是 kaya 写的、该由 kaya 收回去」的证据,自动 un-apply 会误删
    /// 用户自己的配置(与 B1 同一个理由),所以这里只给 app_log 一个信号。
    #[test]
    fn stale_kaya_config_reports_only_leftover_without_matching_entry() {
        let other = || {
            entry(
                "p_0000b002",
                None,
                Some(ep("https://other.example/v1", "m")),
            )
        };
        let matched = || entry("p_0000b001", None, Some(ep(KIMI_BASE, KIMI_MODEL)));

        let mut f = fixture();
        apply(&f, "kimi-code", KIMI_BASE, "sk-old", KIMI_MODEL, false);
        // 2026-10-12 三元组:配置里的 key 要和条目 keychain key 对得上才算
        // 「这条目写出的配置」,否则判 NoMatch(残迹)。这里给匹配条目补 key。
        f.keys
            .map
            .insert(api_key_name("p_0000b001"), "sk-old".to_string());

        // 库里那一条已被删掉(只剩别的条目)→ 残迹。
        assert!(stale_kaya_config(
            "kimi-code",
            &f.home,
            &[other()],
            &Map::new(),
            &f.keys
        ));
        // 条目还在、端点与 key 都唯一对上 → 不是残迹(登记会认领它,不走告警)。
        assert!(!stale_kaya_config(
            "kimi-code",
            &f.home,
            &[matched()],
            &Map::new(),
            &f.keys
        ));
        // 已有绑定 → 归收敛管(悬空绑定那一支),不再算残迹。
        let bound = store_with(&[("kimi-code", "m_0000b002")]); // legacy 载体悬空 id:有绑定即不算残迹
        assert!(!stale_kaya_config(
            "kimi-code",
            &f.home,
            &[other()],
            &bound,
            &f.keys
        ));
        // 没有 kaya 标记(用户手写,或从没用过 kaya)→ 绝不报。
        let clean = fixture();
        assert!(!stale_kaya_config(
            "kimi-code",
            &clean.home,
            &[other()],
            &Map::new(),
            &clean.keys
        ));
    }

    // —— §3.3 收敛 ——

    #[test]
    fn sync_applies_endpoint_change() {
        let mut f = fixture();
        let e = entry(
            "p_0000a001",
            None,
            Some(ep("https://api.moonshot.cn/v1", "kimi-k2-0905")),
        );
        let mut store = store_bound_via(&[("kimi-code", &e, true)]);
        f.keys.map.insert(api_key_name("p_0000a001"), "sk-1".into());
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        // §17.4(2026-10-14):绑定 + 磁盘零配置零标记的首次收敛走 force
        // (Bind 的显式用户动作语义);无 force 的裸 sync 对「kaya 痕迹不在」
        // 落 Skipped(不把配置加回去)。2026-10-14 严格边界:期望态 = 网关
        // 形态(loopback + kaya/<slug> 别名 + 占位 token),真实
        // base_url / key 永不落配置。
        let (outcomes, _bindings_changed) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw),
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        assert_binding_intact(&store, "kimi-code", "p_0000a001", Some(true));
        for agent in ["claude-code", "opencode", "codex"] {
            assert_eq!(action_of(&outcomes, agent), SyncAction::Skipped, "{agent}");
        }
        let s = status(&f, "kimi-code");
        assert_eq!(s.base_url.as_deref(), Some("http://127.0.0.1:19737"));
        // 别名 = 绑定模型的 slug(v2:model 级,slug 由模型 id 派生)。
        assert_eq!(s.model.as_deref(), Some("kaya/kimi-k2-0905"));
        assert_eq!(
            file_key(&f, "kimi-code").as_deref(),
            Some("kayagw_kimi-code_0123456789abcdef")
        );
        let text = read_config(&f, "kimi-code");
        assert!(!text.contains("api.moonshot.cn"), "真实 base_url 不落配置");
        assert!(!text.contains("sk-1\""), "真实 key 不落配置");
    }

    /// 红线:绑定门**不是**同步门禁 —— 存量 codex 绑定不被绑定时的
    /// 可服务判定中断(否则一次规则收紧即静默拆掉用户正在用的配置)。
    /// 2026-11-21(Responses→Chat):wire=chat 的 provider 在新绑定契约下
    /// **可服务**(Chat→Responses 适配),本用例改为钉「可服务判定下收敛
    /// 行为不变」;绑定门自身的口径见
    /// `model_library::tests::bind_codex_requires_responses_wire_declaration`。
    /// 2026-10-14 严格边界:收敛产物是网关形态(kaya/<slug> 别名),
    /// 不再是直连端点值。
    #[test]
    fn sync_does_not_gate_codex_on_wire_declaration() {
        let mut f = fixture();
        let entries = vec![entry(
            "p_00000001",
            None,
            Some(ep(CODEX_BASE, CODEX_MODEL)), // 缺省 chat
        )];
        assert!(
            bound_slice_servable(&entries[0], only_model(&entries[0]), "codex"),
            "该 provider 在新绑定契约下对 codex 可服务(Chat→Responses 适配)"
        );
        let mut store = store_bound_via(&[("codex", &entries[0], true)]);
        f.keys.set(&api_key_name("p_00000001"), "sk-1").unwrap();
        // 存量绑定在使用中的真实形态:配置在盘上、带 kaya 标记(legacy 直连
        // 形态,端点值与绑定条目一致 → §17.4 判 Managed 静默迁网关,不算
        // 外部改动)。
        seed_codex_profile(&f, CODEX_BASE, "sk-1", CODEX_MODEL, None);
        let gw = gw_snapshot(19737, false, &["codex"]);

        let (outcomes, changed) = sync_agents(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw),
            None,
        );

        assert_eq!(action_of(&outcomes, "codex"), SyncAction::Applied);
        let _ = changed;
        assert_binding_intact(&store, "codex", "p_00000001", Some(true));
        let text = read_config(&f, "codex");
        assert!(text.contains("kaya/deepseek-flash"), "网关形态收敛: {text}");
        assert!(!text.contains(CODEX_BASE), "真实 base_url 不落配置: {text}");
    }

    /// 核心场景(2026-10-14 严格边界改义):网关形态下配置是静态的
    /// (loopback + 别名 + 占位 token),**key 轮换不再需要写 agent 配置**
    /// —— 真实 key 只经网关路由快照注入;key 被清掉 → 期望态落 Revoke,
    /// 撤除 kaya 托管配置并带 `gateway_no_key_revoked` warn。
    /// (旧语义「只改 keychain key 必须推下去」由网关侧接管,这里钉死的是
    /// 新边界:配置内容不随 key 变化。)
    #[test]
    fn sync_applies_key_rotation_and_key_removal() {
        let mut f = fixture();
        let id = "p_0000a001";
        f.keys.map.insert(api_key_name(id), "sk-old".into());
        let e = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = store_bound_via(&[("kimi-code", &e, true)]);
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        // 先收敛进网关形态(force = 显式接入动作)。
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        let gateway_text = read_config(&f, "kimi-code");
        let bak = backup_path(&f, "kimi-code");
        let _ = std::fs::remove_file(&bak);

        // key 轮换:期望形态不变(配置里没有真实 key)→ Unchanged 零写盘。
        f.keys.map.insert(api_key_name(id), "sk-new".into());
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unchanged);
        assert_eq!(read_config(&f, "kimi-code"), gateway_text);
        assert!(!bak.exists(), "key 轮换不得写盘");

        // 库里 key 被清掉 → Revoke:撤除 kaya 托管配置 + warn(形态迁移那轮)。
        f.keys.map.remove(&api_key_name(id));
        let (outcomes, _changed) = sync_agents(
            &f.home,
            &[e],
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw),
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unapplied);
        assert_binding_intact(&store, "kimi-code", id, Some(true));
        assert!(
            outcomes
                .iter()
                .find(|o| o.agent_id == "kimi-code")
                .unwrap()
                .warnings
                .iter()
                .any(|w| w == "gateway_no_key_revoked:kimi-code"),
            "无 key 撤除必须留 warn: {outcomes:?}"
        );
        let text = read_config(&f, "kimi-code");
        assert!(!text.contains("kaya-switch"), "kaya 痕迹必须移除: {text}");
        assert_eq!(status(&f, "kimi-code").base_url, None);
    }

    /// 全同 → Unchanged 且一个字都不写盘(不刷 .bak)—— 库里的增删改都会跑
    /// 同步,每次重写四个配置文件 + 刷 .bak 是不可接受的。
    /// (2026-10-14 严格边界: fixture 落网关形态,这是唯一的写入形态。)
    #[test]
    fn sync_unchanged_writes_nothing() {
        let mut f = fixture();
        let id = "p_0000a001";
        f.keys.map.insert(api_key_name(id), "sk-1".into());
        let e = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = store_bound_via(&[("kimi-code", &e, true)]);
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        let bak = backup_path(&f, "kimi-code");
        let _ = std::fs::remove_file(&bak);
        let before = read_config(&f, "kimi-code");

        let (outcomes, bindings_changed) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw),
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unchanged);
        assert!(!bindings_changed);
        assert!(!bak.exists(), "Unchanged 不得写盘(否则每次改库都刷 .bak)");
        assert_eq!(read_config(&f, "kimi-code"), before);
    }

    /// 2026-09-12:codex catalog 陈旧检测 —— 端点值全同但 catalog 指针悬空
    /// (指向的文件不存在),不能再算 Unchanged:重写一次让旧状态自愈
    /// (本修复前「配置已同步、元数据没同步」会永远停在 Unchanged,用户
    /// 侧一直是 `Model metadata not found`)。
    /// (2026-10-14 严格边界:fixture 落网关形态 —— 唯一的写入形态;
    /// catalog 的目标别名是 `kaya/<slug>` 形态。)
    #[test]
    fn sync_reenapplies_codex_when_catalog_pointer_is_dangling() {
        let mut f = fixture();
        let id = "p_0000c002";
        f.keys.map.insert(api_key_name(id), "sk-codex".into());
        let dangling = f.home.join(".codex").join("gone.json");
        seed_codex_profile(
            &f,
            "http://127.0.0.1:19737",
            "kayagw_codex_0123456789abcdef",
            "kaya/deepseek-flash",
            Some(&dangling),
        );
        let e = entry(id, None, Some(ep(CODEX_BASE, CODEX_MODEL)));
        let mut store = store_bound_via(&[("codex", &e, true)]);
        let gw = gw_snapshot(19737, false, &["codex"]);

        COVERS_FALSE_ONCE_DANGLING.store(true, std::sync::atomic::Ordering::SeqCst);
        let (outcomes, _) = sync_agents_with(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            covers_dangling_then_true,
            |_, _| true,
            &GatewaySyncMode::Active(gw),
            None,
        );
        assert_eq!(
            action_of(&outcomes, "codex"),
            SyncAction::Applied,
            "悬空 catalog 指针必须触发重写"
        );
    }

    /// catalog 文件在、但里面没有目标模型的 slug(模型改过名 / 文件被外部
    /// 换成旧版)→ 同样是 drift。
    #[test]
    fn sync_reenapplies_codex_when_catalog_lacks_target_model() {
        let mut f = fixture();
        let id = "p_0000c002";
        f.keys.map.insert(api_key_name(id), "sk-codex".into());
        let catalog = f.home.join(".codex").join("kaya-model-catalog.json");
        std::fs::create_dir_all(catalog.parent().unwrap()).unwrap();
        std::fs::write(&catalog, r#"{"models":[{"slug":"some-old-model"}]}"#).unwrap();
        seed_codex_profile(
            &f,
            "http://127.0.0.1:19737",
            "kayagw_codex_0123456789abcdef",
            "kaya/deepseek-flash",
            Some(&catalog),
        );
        let e = entry(id, None, Some(ep(CODEX_BASE, CODEX_MODEL)));
        let mut store = store_bound_via(&[("codex", &e, true)]);
        let gw = gw_snapshot(19737, false, &["codex"]);

        COVERS_FALSE_ONCE_STALE.store(true, std::sync::atomic::Ordering::SeqCst);
        let (outcomes, _) = sync_agents_with(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            covers_stale_then_true,
            |_, _| true,
            &GatewaySyncMode::Active(gw),
            None,
        );
        assert_eq!(
            action_of(&outcomes, "codex"),
            SyncAction::Applied,
            "catalog 不含目标模型必须触发重写"
        );
    }

    /// catalog 覆盖目标模型 → Unchanged,不制造无谓重写。
    #[test]
    fn sync_keeps_codex_unchanged_when_catalog_covers_model() {
        let mut f = fixture();
        let id = "p_0000c002";
        f.keys.map.insert(api_key_name(id), "sk-codex".into());
        let catalog = f.home.join(".codex").join("kaya-model-catalog.json");
        std::fs::create_dir_all(catalog.parent().unwrap()).unwrap();
        std::fs::write(
            &catalog,
            serde_json::json!({"models":[{
                "slug":"kaya/deepseek-flash", "display_name":"entry p_0000c002 (deepseek-flash)",
                "input_modalities":["text"], "context_window":128000, "max_context_window":128000,
                "supported_reasoning_levels":[
                    {"effort":"low","description":"low"},
                    {"effort":"high","description":"high"},
                    {"effort":"max","description":"max"}
                ],
                "priority":0, "description":"entry p_0000c002 (deepseek-flash) (via Kaya) · Responses→Chat"
            }]})
            .to_string(),
        )
        .unwrap();
        seed_codex_profile(
            &f,
            "http://127.0.0.1:19737",
            "kayagw_codex_0123456789abcdef",
            "kaya/deepseek-flash",
            Some(&catalog),
        );
        let mut e = entry(id, None, Some(ep(CODEX_BASE, CODEX_MODEL)));
        e.models[0].context_window = Some(128000);
        e.models[0].vision = Some("off".into());
        let mut store = store_bound_via(&[("codex", &e, true)]);
        let gw = gw_snapshot(19737, false, &["codex"]);
        let projected = projection_of(&e, "codex");
        assert_eq!(projected[0].thinking_efforts, vec!["low", "high", "max"]);
        assert!(agent_config::codex_catalog_metadata_covers(
            &f.home, &projected
        ));

        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw),
            None,
        );
        assert_eq!(action_of(&outcomes, "codex"), SyncAction::Unchanged);
        assert!(
            !backup_path(&f, "codex").exists(),
            "Unchanged 不得写盘(否则每次同步都刷 .bak)"
        );
    }

    /// 没有 catalog 指针且机器上没有 codex → 不算 drift:不强制重试,
    /// 避免无 codex 的机器每次同步都重写 + 反复告警。2026-10-06 起
    /// 「codex 是否在场」参与判定(见 agent_config::codex_catalog_covers),
    /// 本用例经 sync_agents_with 注入「始终覆盖」固定判定,与机器无关。
    #[test]
    fn sync_treats_codex_without_catalog_pointer_as_in_sync() {
        let mut f = fixture();
        let id = "p_0000c002";
        f.keys.map.insert(api_key_name(id), "sk-codex".into());
        seed_codex_profile(
            &f,
            "http://127.0.0.1:19737",
            "kayagw_codex_0123456789abcdef",
            "kaya/deepseek-flash",
            None,
        );
        let e = entry(id, None, Some(ep(CODEX_BASE, CODEX_MODEL)));
        let mut store = store_bound_via(&[("codex", &e, true)]);
        let gw = gw_snapshot(19737, false, &["codex"]);

        let (outcomes, _) = sync_agents_with(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            |_, _, _| true,
            |_, _| true,
            &GatewaySyncMode::Active(gw),
            None,
        );
        assert_eq!(action_of(&outcomes, "codex"), SyncAction::Unchanged);
    }

    /// 2026-10-06:没有 catalog 指针但 catalog 健康判定判 drift(codex
    /// 已装、从未生成成功 —— 「先绑模型、后装 codex」场景)→ 必须重写
    /// 一次自愈,不能再停 Unchanged(否则 codex 永远报
    /// `Model metadata not found`,且面板「使用」按钮在无值 drift 时
    /// 禁用,用户无恢复路径)。
    ///
    /// §5.1(G3)读回校验后的注入口径:catalog_covers 用「首次 false、之后
    /// true」的状态迁移 stub —— 真实 codex_apply 会生成 catalog,写后读回
    /// 理应判覆盖;无状态恒 false 会让读回永远判失败,不符合现实。
    static COVERS_FALSE_ONCE: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    fn covers_false_then_true(_home: &Path, _model: &str, _extra_slugs: &[String]) -> bool {
        !COVERS_FALSE_ONCE.swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    // 2026-10-16:下面两个 catalog drift 重写测试此前走 `sync_agents`(真实
    // codex_catalog_covers + 真实 codex_apply)——apply 里的 catalog 再生成
    // 依赖宿主真的装着可运行的 codex 二进制(`codex debug models
    // --bundled`),没有 codex 的机器(无影 Windows CI runner 实测)上读回
    // 校验恒 false,verify_failed 假失败。与 covers_false_then_true 同口径
    // 改成注入 stub;「悬空指针 / 缺目标 slug → covers=false」的真实文件判定
    // 由 agent_config 的 codex_catalog_covers_checks_* 单测覆盖。每个测试
    // 独立 static:同进程并行跑,共享一个 flag 会互相吃掉对方的 false。
    static COVERS_FALSE_ONCE_DANGLING: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    static COVERS_FALSE_ONCE_STALE: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    fn covers_dangling_then_true(_home: &Path, _model: &str, _extra_slugs: &[String]) -> bool {
        !COVERS_FALSE_ONCE_DANGLING.swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    fn covers_stale_then_true(_home: &Path, _model: &str, _extra_slugs: &[String]) -> bool {
        !COVERS_FALSE_ONCE_STALE.swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    #[test]
    fn sync_reenapplies_codex_when_catalog_never_generated() {
        let mut f = fixture();
        let id = "p_0000c002";
        f.keys.map.insert(api_key_name(id), "sk-codex".into());
        seed_codex_profile(
            &f,
            "http://127.0.0.1:19737",
            "kayagw_codex_0123456789abcdef",
            "kaya/deepseek-flash",
            None,
        );
        let e = entry(id, None, Some(ep(CODEX_BASE, CODEX_MODEL)));
        let mut store = store_bound_via(&[("codex", &e, true)]);
        let gw = gw_snapshot(19737, false, &["codex"]);

        COVERS_FALSE_ONCE.store(true, std::sync::atomic::Ordering::SeqCst);
        let (outcomes, _) = sync_agents_with(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            covers_false_then_true,
            |_, _| true,
            &GatewaySyncMode::Active(gw),
            None,
        );
        assert_eq!(
            action_of(&outcomes, "codex"),
            SyncAction::Applied,
            "无指针且 codex 在场必须触发重写以生成 catalog"
        );
    }

    /// `provider_model_display`(2026-10-16 Task 8:编程 agent 侧的模型
    /// 显示名)= 「provider 名 (模型 id)」;name 空 → model;两者相同
    /// (忽略大小写)→ 只用 name,不重复。
    #[test]
    fn provider_model_display_joins_name_and_model_id() {
        // 常规:provider 名 (模型 id)。
        let e = entry(
            "p_0000f001",
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        );
        assert_eq!(
            provider_model_display(&e, "deepseek-v4"),
            format!("entry p_0000f001 (deepseek-v4)")
        );
        let e = entry("p_0000f002", None, Some(ep(CODEX_BASE, CODEX_MODEL)));
        assert_eq!(
            provider_model_display(&e, CODEX_MODEL),
            format!("entry p_0000f002 ({CODEX_MODEL})")
        );
        // 模型与 provider 名相同(忽略大小写)→ 不重复。
        let mut e = entry("p_0000f004", Some(ep("https://a.example/v1", "x")), None);
        e.name = "DeepSeek-V4".into();
        assert_eq!(provider_model_display(&e, "deepseek-v4"), "DeepSeek-V4");
        // provider 名为空 → 回落模型 id。
        e.name = "  ".into();
        assert_eq!(provider_model_display(&e, "deepseek-v4"), "deepseek-v4");
    }

    static COVERS_RECORD: std::sync::Mutex<Vec<(String, Vec<String>)>> =
        std::sync::Mutex::new(Vec::new());

    fn recording_covers(_home: &Path, model: &str, extra_slugs: &[String]) -> bool {
        COVERS_RECORD
            .lock()
            .unwrap()
            .push((model.to_string(), extra_slugs.to_vec()));
        true
    }

    /// 恒 true 的 catalog_covers 注入(纯函数单测用,不录制)。
    fn recording_covers_true(_home: &Path, _model: &str, _extra_slugs: &[String]) -> bool {
        true
    }

    /// spec §5.1(G3):写后读回校验纯函数 —— apply 真写盘后读回应一致;
    /// 盘上值被篡改(模型别名换掉)必须判不一致。
    #[test]
    fn readback_ok_detects_tampered_config() {
        let f = fixture();
        let home = agent_home(&f, "claude-code");
        let args = ModelConfigApplyArgs {
            base_url: "http://127.0.0.1:19737".into(),
            api_key: "kayagw_claude-code_x".into(),
            model: "kaya/m_0000d001".into(),
            clear_api_key: false,
            catalog_models: Vec::new(),
            default_alias: String::new(),
            claude_api_key_snapshot: None,

            managed_keys_restorable: true,
            replace_models: false,
            takeover_entries: None,
            model_display: Some("DeepSeek".into()),
            enabled_providers_supported: false,
            codex_base_takeover: false,
        };
        agent_config::apply_config("claude-code", &home, &args).unwrap();
        assert!(readback_ok(
            "claude-code",
            &home,
            &args,
            None,
            recording_covers_true,
            |_, _| true
        ));
        // 篡改:把 ANTHROPIC_MODEL 改掉
        let path = config_path(&f, "claude-code");
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        v["env"]["ANTHROPIC_MODEL"] = serde_json::json!("kaya/m_deadbeef");
        std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        assert!(!readback_ok(
            "claude-code",
            &home,
            &args,
            None,
            recording_covers_true,
            |_, _| true
        ));
    }

    /// 全量目录口径(2026-10-19 Task 13):网关形态(model 是 `kaya/<slug>`
    /// 别名)的 codex 绑定时,sync 把**全量投影**(绑定模型 + 同 provider
    /// 同族的其余候选模型)带给 catalog 覆盖判定;直连形态不带。
    /// (catalog 文件写盘依赖 codex 二进制,这里不起真实进程 —— 写盘形状
    /// 由 agent_config 的 build_codex_model_catalog 纯函数用例覆盖,本用例
    /// 钉死 sync 侧的投影穿线。)
    #[test]
    fn sync_codex_gateway_form_writes_expanded_catalog() {
        let mut f = fixture();
        let id = "p_0000b001";
        f.keys.map.insert(api_key_name(id), "sk-codex".into());
        // 同 provider 两个 openai 族模型:绑定 CODEX_MODEL,glm-4.6 扩列。
        let mut bound = entry(id, None, Some(ep(CODEX_BASE, CODEX_MODEL)));
        bound.models.push(model_fixture("glm-4.6", &["openai"]));
        bound.models[1].slug = crate::model_library::derive_slug(
            "glm-4.6",
            id,
            &bound.models[0].slug.clone().into_iter().collect(),
        );
        let entries = vec![bound];
        let mut store = store_bound_via(&[("codex", &entries[0], true)]);
        let gw = gw_snapshot(19737, false, &["codex"]);

        COVERS_RECORD.lock().unwrap().clear();
        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers,
            |_, _| true,
            &GatewaySyncMode::Active(gw),
            // force:显式接入动作,绕过 §17.4 的 Skipped 落点(全新 home 无
            // kaya 标记,否则直连口径下不会写)。
            Some("codex"),
        );
        assert_eq!(action_of(&outcomes, "codex"), SyncAction::Applied);
        // 网关形态期望:model = 主 alias,配置落盘为网关形态
        assert_eq!(
            status(&f, "codex").model.as_deref(),
            Some("kaya/deepseek-flash")
        );
        let calls = COVERS_RECORD.lock().unwrap().clone();
        // §5.1(G3)读回校验后,catalog 判定跑两次:pre-check(drift 判定)
        // 一次 + apply 写后读回一次,两次穿线口径必须一致。全量目录口径
        // (Task 13):期望 alias 集合 = 全量投影(绑定模型 + 全部候选),
        // 不再只是「扩列 extras」。
        assert_eq!(
            calls,
            vec![
                (
                    "kaya/deepseek-flash".to_string(),
                    vec![
                        "kaya/deepseek-flash".to_string(),
                        "kaya/glm-4-6".to_string()
                    ]
                ),
                (
                    "kaya/deepseek-flash".to_string(),
                    vec![
                        "kaya/deepseek-flash".to_string(),
                        "kaya/glm-4-6".to_string()
                    ]
                ),
            ],
            "网关形态必须把全量投影 alias(绑定模型 + 候选)带给 catalog 判定(pre-check + 读回各一次): {calls:?}"
        );

        // 网关关停(Disabled)→ Revoke(2026-10-14 严格边界:不再写回直连,
        // 而是撤除 kaya 托管配置;Revoke 路径不触 catalog 判定)。
        COVERS_RECORD.lock().unwrap().clear();
        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers,
            |_, _| true,
            &GatewaySyncMode::Disabled,
            Some("codex"),
        );
        assert_eq!(action_of(&outcomes, "codex"), SyncAction::Unapplied);
        assert!(
            COVERS_RECORD.lock().unwrap().is_empty(),
            "Revoke 不触 catalog 判定: {:?}",
            COVERS_RECORD.lock().unwrap()
        );
        assert!(
            !config_path(&f, "codex").exists(),
            "codex profile 是 kaya 布局,撤除 = 模型键摘除;摘完是空壳 → 删文件"
        );
    }

    /// §19(2026-10-14):claude-code 网关形态 —— sync 填 `model_display`
    /// (绑定模型显示名)+ **anthropic 族**扩列清单,apply 落盘 tier `_NAME`
    /// = 显示名、picker 绑定行 + 扩列行;跨族(openai 归属)模型不进
    /// claude 的清单(§18 族过滤口径;2026-10-16 Task 8:扩列 = 同
    /// provider 同族模型)。
    #[test]
    fn sync_claude_gateway_form_writes_display_name_and_picker_rows() {
        let mut f = fixture();
        let id = "p_0000d001";
        f.keys.map.insert(api_key_name(id), "sk-claude".into());
        // 同 provider:绑定 deepseek-v4(anthropic)+ 扩列 glm-4.6
        // (anthropic)+ 跨族 gpt-5(openai,不进 claude 清单)。
        let mut bound = entry(
            id,
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        );
        bound.models.push(model_fixture("glm-4.6", &["anthropic"]));
        bound.models.push(model_fixture("gpt-5", &["openai"]));
        let mut taken: std::collections::HashSet<String> =
            bound.models[0].slug.clone().into_iter().collect();
        for m in &mut bound.models[1..] {
            m.slug = crate::model_library::derive_slug(&m.id, id, &taken);
            if let Some(sl) = &m.slug {
                taken.insert(sl.clone());
            }
        }
        let entries = vec![bound];
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        let gw = gw_snapshot(19737, false, &["claude-code"]);

        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers,
            |_, _| true,
            &GatewaySyncMode::Active(gw),
            Some("claude-code"),
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Applied);
        let path = config_path(&f, "claude-code");
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let env = &v["env"];
        assert_eq!(env["ANTHROPIC_MODEL"], "kaya/deepseek-v4");
        assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL"], "kaya/deepseek-v4");
        assert_eq!(
            env["ANTHROPIC_DEFAULT_SONNET_MODEL_NAME"],
            format!("entry {id} (deepseek-v4)"),
            "tier 显示名必须是「provider 名 (模型 id)」而不是别名"
        );
        let rows = v["modelPicker"]["options"].as_array().unwrap();
        let models: Vec<&str> = rows.iter().filter_map(|r| r["model"].as_str()).collect();
        assert_eq!(
            models,
            vec!["kaya/deepseek-v4", "kaya/glm-4-6"],
            "绑定行置顶 + 同族扩列,跨族模型不出现: {models:?}"
        );
        assert_eq!(rows[0]["label"], format!("entry {id} (deepseek-v4)"));
        assert_eq!(rows[1]["label"], format!("entry {id} (glm-4.6)"));
    }

    /// §19:显示面陈旧的存量配置自愈 —— §19 之前写出的网关形态配置
    /// (_NAME 是别名、无扩列行)端点值全同,旧口径会停 Unchanged;
    /// covers 第二维不满足 → 重写(非 force 路径:值全同不进 §17.4
    /// 裁决,显示面是 kaya 自有元数据,与 codex catalog 自愈同立场)。
    #[test]
    fn sync_claude_gateway_form_self_heals_stale_picker() {
        let mut f = fixture();
        let id = "p_0000e001";
        f.keys.map.insert(api_key_name(id), "sk-claude".into());
        // 旧形态现场:别名写进 _NAME、picker 只有绑定行(§19 前的 apply)。
        apply(
            &f,
            "claude-code",
            "http://127.0.0.1:19737",
            "kayagw_claude-code_0123456789abcdef",
            "kaya/deepseek-v4",
            false,
        );
        let mut bound = entry(
            id,
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        );
        bound.models.push(model_fixture("glm-4.6", &["anthropic"]));
        bound.models[1].slug = crate::model_library::derive_slug(
            "glm-4.6",
            id,
            &bound.models[0].slug.clone().into_iter().collect(),
        );
        let entries = vec![bound];
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        let gw = gw_snapshot(19737, false, &["claude-code"]);

        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers,
            |_, _| true,
            &GatewaySyncMode::Active(gw),
            None, // 非 force:靠 covers 维度触发自愈
        );
        assert_eq!(
            action_of(&outcomes, "claude-code"),
            SyncAction::Applied,
            "显示面陈旧必须触发重写自愈"
        );
        let path = config_path(&f, "claude-code");
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(
            v["env"]["ANTHROPIC_DEFAULT_SONNET_MODEL_NAME"],
            format!("entry {id} (deepseek-v4)")
        );
        let rows = v["modelPicker"]["options"].as_array().unwrap();
        let models: Vec<&str> = rows.iter().filter_map(|r| r["model"].as_str()).collect();
        assert_eq!(models, vec!["kaya/deepseek-v4", "kaya/glm-4-6"]);
    }

    /// 2026-10-20(最终评审 Critical 的**终态**版):无 marker 的用户自有
    /// 配置**可以**被接管 —— 但必须「**能删且可恢复**」:
    /// ① 接入后用户自己的 `env.ANTHROPIC_API_KEY` **被删**(换成网关占位
    ///    token)—— 留着它会带用户 key 打网关(鉴权失败)或 key 优先
    ///    (绕过网关直连 Anthropic);
    /// ② 快照里存着 "sk-user-own" 且**非占位**(`snapshot_missing ==
    ///    false`)—— 根因修复(capture 实参取盘上真实 marker 状态)让无标记
    ///    的用户自有配置走 `extract_keys` **真拍**;
    /// ③ 接入轮**不留痕**(能删且可恢复 ≠ 降级);
    /// ④ Revoke 后用户的 key 与 base_url **原样写回**。
    /// (端到端版:见 `sync_attach_deletes_user_key_then_revoke_restores_it`。)
    #[test]
    fn sync_never_takes_over_users_own_config_without_marker() {
        let mut f = fixture();
        let id = "p_0000c0d1";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let entries = vec![entry(
            id,
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        let cpath = config_path(&f, "claude-code");

        // 盘上 = 用户自己的配置(无任何 kaya 痕迹)。
        std::fs::create_dir_all(cpath.parent().unwrap()).unwrap();
        std::fs::write(
            &cpath,
            serde_json::to_string_pretty(&serde_json::json!({"env": {
                "ANTHROPIC_BASE_URL": "https://u.example/v1",
                "ANTHROPIC_AUTH_TOKEN": "user-own-token",
                "ANTHROPIC_MODEL": "u-model",
                "ANTHROPIC_API_KEY": "user-own-key",
            }}))
            .unwrap(),
        )
        .unwrap();

        // 接入(force)。
        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers_true,
            |_, _| true,
            &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
            Some("claude-code"),
        );
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cpath).unwrap()).unwrap();
        // ① 用户的 key 被删(换成占位 token),端点换成回环。
        assert!(
            v["env"].get("ANTHROPIC_API_KEY").is_none(),
            "① 接入后用户自己的 key 必须被删(留着 = 鉴权失败 / 绕过网关): {v}"
        );
        assert_eq!(v["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:19737");
        // ② 快照真拍:存着用户的原值,非占位。
        let snap =
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "claude-code")
                .expect("接入应落快照");
        assert!(
            !snap.snapshot_missing,
            "② 无 marker 的用户自有配置必须真拍(非占位): {snap:?}"
        );
        assert_eq!(
            snap.keys.get("env.ANTHROPIC_API_KEY"),
            Some(&Some(serde_json::json!("user-own-key"))),
            "② 快照必须存着用户原 key: {snap:?}"
        );
        // ③ 能删且可恢复 → 不留痕。
        let notes: Vec<String> = outcomes
            .iter()
            .find(|o| o.agent_id == "claude-code")
            .map(|o| o.warnings.clone())
            .unwrap_or_default();
        assert!(
            !notes.iter().any(|n| n.contains("claude_user_api_key_kept")),
            "③ 能删且可恢复时不得留「保留了你的 key」: {notes:?}"
        );
        assert!(
            !notes.iter().any(|n| n.contains("takeover_not_restorable")),
            "③ 能删且可恢复时不得留「不可恢复」: {notes:?}"
        );
    }

    /// 2026-10-20(最终评审缺口 1,sync 层):**逐字段**可恢复性 ——
    /// 用户在**拍摄之后**改了某个受管键(这里是 `env.ANTHROPIC_MODEL`):
    /// 快照里存的是拍摄时刻的值(≠ 用户改后的值)⇒ 覆写了写不回来 ⇒
    /// **不得覆写**(用户的编辑保留)+ 留痕。
    ///
    /// 为什么这一轮用 **force** 同步:§17.4 漂移裁决只在
    /// `!force && !values_in_sync` 时才跑(force = 重新接入 / boot 对账)
    /// ⇒ **force 路径下 §17.4 整段跳过**,「拍摄之后被改」的值没人拦。
    /// 逐字段闸是这条路径上**唯一**的防线(它不可替代的场景)。
    #[test]
    fn sync_keeps_managed_key_edited_after_capture() {
        let mut f = fixture();
        let id = "p_0000c0f1";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let entries = vec![entry(
            id,
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        let cpath = config_path(&f, "claude-code");

        // 首次接入:真拍快照 + 网关形态落盘。
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&entries[0]),
            &mut store,
            "claude-code",
            &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Applied);
        let snap =
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "claude-code")
                .expect("首次接入应落快照");
        assert!(
            !snap.snapshot_missing,
            "首次接入(无 marker)必须真拍: {snap:?}"
        );

        // 用户在拍摄之后改了一个受管键(不是 kaya 别名形态 → 是用户值)。
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cpath).unwrap()).unwrap();
        v["env"]["ANTHROPIC_MODEL"] = serde_json::json!("my-own-model");
        std::fs::write(&cpath, serde_json::to_string_pretty(&v).unwrap()).unwrap();

        // 下一轮 sync(force ⇒ §17.4 整段跳过):逐字段闸必须拦下该键的覆写。
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&entries[0]),
            &mut store,
            "claude-code",
            &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
        );
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cpath).unwrap()).unwrap();
        assert_eq!(
            v["env"]["ANTHROPIC_MODEL"], "my-own-model",
            "用户在拍摄之后改的受管键不得被覆写(覆写了写不回来): {v}"
        );
        let notes: Vec<String> = outcomes
            .iter()
            .find(|o| o.agent_id == "claude-code")
            .map(|o| o.warnings.clone())
            .unwrap_or_default();
        // 留痕:逐字段闸拦下了(不可恢复 ⇒ 不覆写 + 留痕)。
        assert!(
            notes.iter().any(|n| n.contains("takeover_not_restorable")),
            "拍摄后被改的受管键必须留「接管不可恢复」痕: {notes:?}"
        );
        // force 路径下 §17.4 整段跳过 ⇒ 这条痕**只可能**来自逐字段闸。
        assert!(
            !notes.iter().any(|n| n.contains("drift_conflict")),
            "force 路径不该走 §17.4 裁决(它整段跳过): {notes:?}"
        );
        assert!(
            !notes.iter().any(|n| n.contains("verify_failed")),
            "降级态不得冒 verify_failed: {notes:?}"
        );
        assert_eq!(
            action_of(&outcomes, "claude-code"),
            SyncAction::Unchanged,
            "降级态不得判 Failed: {outcomes:?}"
        );
    }

    /// 2026-10-20(逐字段闸的**防误伤**):claude settings.json 的**顶层**
    /// `model` 是 **claude-code 自己**在 /model picker 里写的(claude 按
    /// Enter 就落它),**kaya 的 apply 从不写它**(撤除时也只摘「值是
    /// `kaya/` 别名」的,用户自选的顶层 model 原样保留)⇒ 它**不是**「被
    /// 覆写的受管键」。
    ///
    /// 若把它算进逐字段闸:用户在**拍摄之后**自选了顶层 model(Claude Code
    /// 在 /model 里按 Enter 就会落它)→ 闸判「快照里没有这个原值」⇒
    /// **整个接管误降级** —— 而 kaya 压根没打算改那个键(降级 = agent
    /// 没走网关 = 用户白配了)。本用例钉住:这种情形下接管**照常完成**。
    #[test]
    fn sync_ignores_user_own_top_level_model_for_takeover_gate() {
        let mut f = fixture();
        let id = "p_0000c0f2";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let entries = vec![entry(
            id,
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        let cpath = config_path(&f, "claude-code");

        // 用户自己的配置(接入前;顶层 model 此刻还没有)。
        std::fs::create_dir_all(cpath.parent().unwrap()).unwrap();
        std::fs::write(
            &cpath,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://u.example/v1",
                    "ANTHROPIC_MODEL": "u-model",
                },
            }))
            .unwrap(),
        )
        .unwrap();

        // 首次接入:真拍快照(此刻顶层 model 缺席 → 快照记 None)。
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&entries[0]),
            &mut store,
            "claude-code",
            &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Applied);

        // 用户在**拍摄之后**自选了顶层 model(claude 在 /model 里按 Enter
        // 就会落它)—— 那是用户的值,不是 kaya 要写的。
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cpath).unwrap()).unwrap();
        v["model"] = serde_json::json!("my-own-model");
        std::fs::write(&cpath, serde_json::to_string_pretty(&v).unwrap()).unwrap();

        // 再一轮 force 同步,**网关换了端口**(端口顺延:网关重启后落在
        // 19738)—— 这是一次真实的「必须重写配置」的重同步:
        // 端点值不再是期望值 ⇒ 走 apply 路径 ⇒ 逐字段闸被求值。
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&entries[0]),
            &mut store,
            "claude-code",
            &GatewaySyncMode::Active(gw_snapshot(19738, false, &["claude-code"])),
        );
        let notes: Vec<String> = outcomes
            .iter()
            .find(|o| o.agent_id == "claude-code")
            .map(|o| o.warnings.clone())
            .unwrap_or_default();
        assert_eq!(
            action_of(&outcomes, "claude-code"),
            SyncAction::Applied,
            "用户自选的顶层 model 不得让接管误降级(端口迁移必须完成): {outcomes:?}"
        );
        assert!(
            !notes.iter().any(|n| n.contains("takeover_not_restorable")),
            "顶层 model 不是被覆写的受管键,不该触发降级: {notes:?}"
        );
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cpath).unwrap()).unwrap();
        assert_eq!(
            v["model"], "my-own-model",
            "用户自选的顶层 model 必须原样保留: {v}"
        );
        assert_eq!(
            v["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:19738",
            "端口迁移必须完成(端点换成新回环端口): {v}"
        );
    }

    /// 2026-10-20(最终评审缺口 2 + 缺口 4,sync 层):**降级态**的端到端契约 ——
    /// 接管快照不可用(此处制造:capture 失败 —— 快照目录被一个**文件**占住,
    /// 锁文件建不出来)时:
    /// ① 用户的配置**原样保留**(不覆写、不删);
    /// ② 留痕(快照捕获失败 + 接管不可恢复),用户看得见「没接管」;
    /// ③ **不冒 `verify_failed`、不反复重试**(期望态在降级态下不是网关形态,
    ///    读回按「未接管 / 保持用户原样」算);
    /// ④ 下一轮 capture 恢复后自然接管(本用例再跑一轮即接管 ✓)。
    #[test]
    fn sync_degraded_when_snapshot_unavailable_keeps_user_config_without_verify_failed() {
        let mut f = fixture();
        let id = "p_0000c0e1";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let entries = vec![entry(
            id,
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        let cpath = config_path(&f, "claude-code");

        // 用户自己的配置(无 kaya 痕迹)。
        std::fs::create_dir_all(cpath.parent().unwrap()).unwrap();
        std::fs::write(
            &cpath,
            serde_json::to_string_pretty(&serde_json::json!({"env": {
                "ANTHROPIC_BASE_URL": "https://u.example/v1",
                "ANTHROPIC_MODEL": "u-model",
                "ANTHROPIC_API_KEY": "user-own",
            }}))
            .unwrap(),
        )
        .unwrap();
        // 让 capture 失败:快照目录被一个文件占住(锁文件建不出来)。
        let snap_dir = f.home.join(".kaya").join("agent-config-snapshots");
        std::fs::create_dir_all(snap_dir.parent().unwrap()).unwrap();
        std::fs::write(&snap_dir, "not a dir").unwrap();

        let (outcomes, _) = sync_agents(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
            None,
        );
        let notes: Vec<String> = outcomes
            .iter()
            .find(|o| o.agent_id == "claude-code")
            .map(|o| o.warnings.clone())
            .unwrap_or_default();
        // ① 用户的配置原样保留。
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cpath).unwrap()).unwrap();
        assert_eq!(
            v["env"]["ANTHROPIC_BASE_URL"], "https://u.example/v1",
            "① 降级不得覆写用户的端点: {v}"
        );
        assert_eq!(
            v["env"]["ANTHROPIC_MODEL"], "u-model",
            "① 降级不得覆写用户的模型: {v}"
        );
        assert_eq!(
            v["env"]["ANTHROPIC_API_KEY"], "user-own",
            "① 降级不得删用户的 key: {v}"
        );
        // ② 留痕。
        assert!(
            notes.iter().any(|n| n.contains("snapshot_capture_failed")),
            "② 快照捕获失败必须留痕: {notes:?}"
        );
        assert!(
            notes.iter().any(|n| n.contains("takeover_not_restorable")),
            "② 接管不可恢复必须留痕: {notes:?}"
        );
        // ③ 不冒 verify_failed、不判 Failed(期望态在降级态下不是网关形态)。
        assert!(
            !notes.iter().any(|n| n.contains("verify_failed")),
            "③ 降级态不得冒 verify_failed(读回按「未接管 / 保持用户原样」算): {notes:?}"
        );
        assert_eq!(
            action_of(&outcomes, "claude-code"),
            SyncAction::Unchanged,
            "③ 降级态不得判 Failed: {outcomes:?}"
        );
    }

    /// 2026-10-20(最终评审 I-1,sync 层):用户自有 `env.ANTHROPIC_API_KEY`
    /// 的**删键闸是值级**的 —— 快照里存着**盘上这个值**才允许删:
    /// ① 用户自有配置(无 marker)接入 → capture **真拍**(根因修复:实参取
    ///    盘上真实 marker 状态)→ 快照存着 "user-own" → **能删且可恢复** →
    ///    key 被删(换成网关占位 token)且**不留痕**(不是降级);
    /// ② 用户之后把 key 换成新值 → 快照(上一轮拍的)里是**旧值** → 删新值
    ///    恢复不了 → **保留 + 留痕** `claude_user_api_key_kept:claude-code`。
    #[test]
    fn sync_deletes_user_api_key_only_when_snapshot_holds_that_value() {
        let mut f = fixture();
        let id = "p_0000c0b1";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let entries = vec![entry(
            id,
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        let cpath = config_path(&f, "claude-code");

        // 盘上是**用户自己的配置**(无 kaya 标记)且带自己的 API_KEY。
        std::fs::create_dir_all(cpath.parent().unwrap()).unwrap();
        std::fs::write(
            &cpath,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://u.example/v1",
                    "ANTHROPIC_AUTH_TOKEN": "user-own-token",
                    "ANTHROPIC_MODEL": "u-model",
                    "ANTHROPIC_API_KEY": "user-own",
                }
            }))
            .unwrap(),
        )
        .unwrap();

        // ① 接入(force):真拍 → 快照存着 "user-own" → 闸放行 → 删掉用户键
        //    (删了能写回)。**不留痕**(能删且可恢复 ≠ 降级)。
        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers_true,
            |_, _| true,
            &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
            Some("claude-code"),
        );
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cpath).unwrap()).unwrap();
        assert!(
            v["env"].get("ANTHROPIC_API_KEY").is_none(),
            "① 快照里存着同一个值 → 可删(删了能写回): {v}"
        );
        assert_eq!(
            v["env"]["ANTHROPIC_AUTH_TOKEN"],
            "kayagw_claude-code_0123456789abcdef"
        );
        let notes: Vec<String> = outcomes
            .iter()
            .find(|o| o.agent_id == "claude-code")
            .map(|o| o.warnings.clone())
            .unwrap_or_default();
        assert!(
            !notes.iter().any(|n| n.contains("claude_user_api_key_kept")),
            "① 能删且可恢复时不得留「保留了你的 key」: {notes:?}"
        );
        assert!(
            !notes.iter().any(|n| n.contains("takeover_not_restorable")),
            "① 能删且可恢复时不得留「不可恢复」: {notes:?}"
        );
        // 快照此刻记的是 "user-own"。
        let snap =
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "claude-code")
                .expect("接入应落快照");
        assert!(
            !snap.snapshot_missing,
            "① 无 marker 的用户自有配置必须真拍(非占位): {snap:?}"
        );
        assert_eq!(
            snap.keys.get("env.ANTHROPIC_API_KEY"),
            Some(&Some(serde_json::json!("user-own"))),
            "① 快照必须存着用户原值: {snap:?}"
        );

        // ② 用户把 key 换成新值 → 快照里是**旧值** → 删新值恢复不了 →
        //    保留 + 留痕。(同时删掉一条 picker 行 —— 端点值全同,靠
        //    **第二维**漂移触发重写:这正是「库里加模型 / 用户改坏 picker」
        //    时的自愈路径。)
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cpath).unwrap()).unwrap();
        v["env"]["ANTHROPIC_API_KEY"] = serde_json::json!("user-new");
        v["modelPicker"]["options"] = serde_json::json!([]);
        std::fs::write(&cpath, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers_true,
            |_, _| true,
            &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
            Some("claude-code"),
        );
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cpath).unwrap()).unwrap();
        assert_eq!(
            v["env"]["ANTHROPIC_API_KEY"], "user-new",
            "② 快照里是旧值 → 不得删新值(恢复不了): {v}"
        );
        let notes: Vec<String> = outcomes
            .iter()
            .find(|o| o.agent_id == "claude-code")
            .map(|o| o.warnings.clone())
            .unwrap_or_default();
        assert!(
            notes.iter().any(|n| n.contains("claude_user_api_key_kept")),
            "② 不可恢复时必须留痕: {notes:?}"
        );
    }

    /// 2026-10-20(最终评审 Important-1,占位快照分支):盘上**已经是 kaya
    /// 形态**(接管前状态未知)→ capture 走占位快照(`keys` 为空)→ 用户
    /// 自己的 `ANTHROPIC_API_KEY` 根本不在快照里 → 删了恢复不了 → 保留
    /// + 留痕。这条正是「有快照 ≠ 快照里有将被删的值」的差集。
    #[test]
    fn sync_keeps_user_api_key_when_snapshot_is_placeholder() {
        let mut f = fixture();
        let id = "p_0000c0b2";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let entries = vec![entry(
            id,
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        let cpath = config_path(&f, "claude-code");

        // 盘上已是 kaya 形态(被托管)+ 用户自己加的 API_KEY。
        apply(
            &f,
            "claude-code",
            "http://127.0.0.1:19737",
            "kayagw_claude-code_0123456789abcdef",
            "kaya/deepseek-v4",
            false,
        );
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cpath).unwrap()).unwrap();
        v["env"]["ANTHROPIC_API_KEY"] = serde_json::json!("user-own");
        std::fs::write(&cpath, serde_json::to_string_pretty(&v).unwrap()).unwrap();

        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers_true,
            |_, _| true,
            &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
            Some("claude-code"),
        );
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cpath).unwrap()).unwrap();
        assert_eq!(
            v["env"]["ANTHROPIC_API_KEY"], "user-own",
            "占位快照不含用户原值 → 不得删(删了恢复不了): {v}"
        );
        let notes: Vec<String> = outcomes
            .iter()
            .find(|o| o.agent_id == "claude-code")
            .map(|o| o.warnings.clone())
            .unwrap_or_default();
        assert!(
            notes.iter().any(|n| n.contains("claude_user_api_key_kept")),
            "必须留痕: {notes:?}"
        );
    }

    /// 2026-10-20(最终评审 triage 2 的 sync 层):kimi / opencode 的第二维
    /// 必须在**真实 sync 路径**上生效 ——
    /// ① 网关形态收敛后不产生假 verify_failed(判定口径与 apply 一致);
    /// ② 用户删掉一条 kaya 条目(端点值仍全同)→ 下一轮 sync 判「不覆盖」
    /// → 重写自愈(此前这两家走 `_ => true`,漂移永远静默不收敛)。
    #[test]
    fn sync_kimi_and_opencode_self_heal_stale_catalog_rows() {
        let mut f = fixture();
        let id = "p_0000c0a1";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let mut bound = entry(id, None, Some(ep("https://ds.example/v1", "deepseek-v4")));
        bound.models.push(model_fixture("glm-4.6", &["openai"]));
        let mut taken: std::collections::HashSet<String> =
            bound.models[0].slug.clone().into_iter().collect();
        for m in &mut bound.models[1..] {
            m.slug = crate::model_library::derive_slug(&m.id, id, &taken);
            if let Some(sl) = &m.slug {
                taken.insert(sl.clone());
            }
        }
        let entries = vec![bound];
        let mut store = store_bound_via(&[
            ("kimi-code", &entries[0], true),
            ("opencode", &entries[0], true),
        ]);
        let gw = gw_snapshot(19737, false, &["kimi-code", "opencode"]);

        let (outcomes, _) = sync_agents(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw),
            None,
        );
        for agent in ["kimi-code", "opencode"] {
            assert_eq!(
                action_of(&outcomes, agent),
                SyncAction::Applied,
                "{agent} 首次接入必须写盘"
            );
            let notes: Vec<String> = outcomes
                .iter()
                .find(|o| o.agent_id == agent)
                .map(|o| o.warnings.clone())
                .unwrap_or_default();
            assert!(
                !notes.iter().any(|n| n.starts_with("verify_failed")),
                "{agent} 正常收敛不得有假 verify_failed: {notes:?}"
            );
        }
        // kimi:两条 kaya 条目都在(default_model 指向绑定行)。
        let kpath = config_path(&f, "kimi-code");
        let ktext = std::fs::read_to_string(&kpath).unwrap();
        assert!(ktext.contains("kaya-switch/deepseek-v4"), "{ktext}");
        assert!(ktext.contains("kaya-switch/glm-4-6"), "{ktext}");

        // 用户删掉 kimi 的一条条目(端点值仍全同)→ 下一轮必须重写自愈。
        let mut table: toml::Table = toml::from_str(&ktext).unwrap();
        table["models"]
            .as_table_mut()
            .unwrap()
            .remove("kaya-switch/glm-4-6");
        std::fs::write(&kpath, toml::to_string(&table).unwrap()).unwrap();
        let (outcomes, _) = sync_agents(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw_snapshot(19737, false, &["kimi-code", "opencode"])),
            None,
        );
        assert_eq!(
            action_of(&outcomes, "kimi-code"),
            SyncAction::Applied,
            "条目被删必须触发重写自愈"
        );
        let ktext = std::fs::read_to_string(&kpath).unwrap();
        assert!(
            ktext.contains("kaya-switch/glm-4-6"),
            "自愈后条目必须回来: {ktext}"
        );

        // opencode 同一口径:删掉一条 models 行 → 重写自愈。
        let opath = config_path(&f, "opencode");
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&opath).unwrap()).unwrap();
        v["provider"]["kaya"]["models"]
            .as_object_mut()
            .unwrap()
            .remove("glm-4-6");
        std::fs::write(&opath, serde_json::to_string_pretty(&v).unwrap()).unwrap();
        let (outcomes, _) = sync_agents(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw_snapshot(19737, false, &["kimi-code", "opencode"])),
            None,
        );
        assert_eq!(
            action_of(&outcomes, "opencode"),
            SyncAction::Applied,
            "opencode 条目被删同样必须触发重写自愈"
        );
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&opath).unwrap()).unwrap();
        assert!(
            v["provider"]["kaya"]["models"].get("glm-4-6").is_some(),
            "opencode 自愈后条目必须回来: {v}"
        );
    }

    /// Task 10(精确集合自愈):盘上残留的**多余** kaya picker 行(库里模型
    /// 已删 / 端点被摘后的旧投影)必须触发重写收敛 —— 端点值、`_NAME` 与
    /// `replaceBuiltInOptions` 全对也不放过。旧口径是「至少覆盖」,残留行
    /// 会永远留在 picker 里;选中它就是一个已死的 alias(网关 400)。
    #[test]
    fn sync_claude_picker_exact_set_removes_stale_catalog_rows() {
        let mut f = fixture();
        let id = "p_0000f001";
        f.keys.map.insert(api_key_name(id), "sk-claude".into());
        let e = entry(
            id,
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        );
        let entries = vec![e];
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        let gw = gw_snapshot(19737, false, &["claude-code"]);
        // 盘上形态:网关端点值 / 显示名 / 托管键全对,只多一条 kaya 行。
        let display = provider_model_display(&entries[0], "deepseek-v4");
        let path = config_path(&f, "claude-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "http://127.0.0.1:19737",
                    "ANTHROPIC_AUTH_TOKEN": "kayagw_claude-code_0123456789abcdef",
                    "ANTHROPIC_MODEL": "kaya/deepseek-v4",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME": display.clone(),
                    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME": display.clone(),
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME": display.clone(),
                },
                "modelPicker": {
                    "replaceBuiltInOptions": true,
                    "options": [
                        {
                            "model": "kaya/deepseek-v4",
                            "label": display.clone(),
                            "description": format!("Custom model · {CLAUDE_PICKER_ROW_NOTE}"),
                        },
                        {
                            "model": "kaya/gone-1",
                            "label": "已删模型",
                            "description": format!("Custom model · {CLAUDE_PICKER_ROW_NOTE}"),
                        },
                    ],
                },
            }))
            .unwrap(),
        )
        .unwrap();

        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers,
            |_, _| true,
            &GatewaySyncMode::Active(gw),
            None, // 非 force:值全同、不进 §17.4 裁决,靠 covers 维度自愈
        );
        assert_eq!(
            action_of(&outcomes, "claude-code"),
            SyncAction::Applied,
            "多余的 kaya 行必须触发重写自愈: {outcomes:?}"
        );
        let v: serde_json::Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        let models: Vec<&str> = v["modelPicker"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["model"].as_str())
            .collect();
        assert_eq!(models, vec!["kaya/deepseek-v4"], "残留行必须被摘除");
    }

    #[test]
    fn sync_backfills_legacy_endpoint_evidence_before_gateway_port_changes() {
        for version in [1, 2] {
            let mut f = fixture();
            let entries = vec![entry(
                "p_0000d001",
                Some(ep("https://ds.example/anthropic", "deepseek-v4")),
                None,
            )];
            f.keys
                .map
                .insert(api_key_name("p_0000d001"), "sk-ds".into());
            let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
            let run = |f: &mut Fixture, store: &mut Map<String, Value>, port| {
                sync_agents_with(
                    &f.home,
                    &entries,
                    store,
                    &mut f.keys,
                    recording_covers_true,
                    |_, _| true,
                    &GatewaySyncMode::Active(gw_snapshot(port, false, &["claude-code"])),
                    None,
                )
            };
            let (first, _) = run(&mut f, &mut store, 19737);
            assert_eq!(action_of(&first, "claude-code"), SyncAction::Applied);
            let root = f.home.join(".kaya");
            let path = root.join("agent-config-snapshots/claude-code.json");
            let mut old: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            old["version"] = version.into();
            old.as_object_mut().unwrap().remove("last_applied_base_url");
            std::fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
            let config_before = read_config(&f, "claude-code");
            let (unchanged, _) = run(&mut f, &mut store, 19737);
            assert_eq!(action_of(&unchanged, "claude-code"), SyncAction::Unchanged);
            assert_eq!(read_config(&f, "claude-code"), config_before);
            let evidence =
                kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
            assert_eq!(
                evidence.last_applied_base_url.as_deref(),
                Some("http://127.0.0.1:19737")
            );
            let (moved, _) = run(&mut f, &mut store, 19738);
            assert_eq!(action_of(&moved, "claude-code"), SyncAction::Applied);
            let after =
                kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
            assert_eq!(after.keys, evidence.keys);
            assert_eq!(
                after.last_applied_base_url.as_deref(),
                Some("http://127.0.0.1:19738")
            );
        }
    }

    /// 首轮 apply 写入的思考能力 / 默认档必须被记为 kaya 写入证据；用户
    /// 接管上下文后，历史写入证据仍须跨轮保留，最终撤除也不能删掉用户值。
    #[test]
    fn sync_claude_reapplies_kaya_written_thinking_effort_values() {
        let mut f = fixture();
        let mut entries = vec![entry(
            "p_0000d001",
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        entries[0].models[0].thinking = Some(true);
        entries[0].models[0].thinking_efforts = vec!["low".into(), "high".into()];
        entries[0].models[0].thinking_default = Some("low".into());
        entries[0].models[0].context_window = Some(1_048_576);
        f.keys
            .map
            .insert(api_key_name("p_0000d001"), "sk-ds".into());
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        let (first, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers_true,
            |_, _| true,
            &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
            None,
        );
        assert_eq!(action_of(&first, "claude-code"), SyncAction::Applied);
        let evidence =
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "claude-code")
                .unwrap();
        assert_eq!(
            evidence.last_applied_values.get("effortLevel"),
            Some(&"low".to_string()),
            "首轮 apply 必须记录写入证据"
        );
        assert_eq!(
            evidence
                .last_applied_values
                .get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
            Some(&"1048576".to_string()),
            "上下文窗口必须与 thinking 证据记录在同一张表"
        );

        let mut user_context: Value =
            serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        user_context["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"] = "128000".into();
        std::fs::write(
            kaya_core::agents::config::config_path_for("claude-code", &f.home).unwrap(),
            serde_json::to_string_pretty(&user_context).unwrap(),
        )
        .unwrap();

        let mut changed = entries.clone();
        changed[0].models[0].thinking_efforts = vec!["low".into(), "high".into(), "max".into()];
        changed[0].models[0].thinking_default = Some("high".into());
        let (second, _) = sync_agents_with(
            &f.home,
            &changed,
            &mut store,
            &mut f.keys,
            recording_covers_true,
            |_, _| true,
            &GatewaySyncMode::Active(gw_snapshot(19738, false, &["claude-code"])),
            Some("claude-code"),
        );
        assert_eq!(
            action_of(&second, "claude-code"),
            SyncAction::Applied,
            "kaya 自己写入的档位不得被当成用户原值: {second:?}"
        );
        let config: Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        assert_eq!(config["effortLevel"], "high");
        assert!(config["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
        assert_eq!(
            config["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "128000",
            "用户接管上下文值后 apply 不得覆盖"
        );
        let after =
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "claude-code")
                .unwrap();
        assert_eq!(
            after
                .last_applied_values
                .get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
            Some(&"1048576".to_string()),
            "保留用户现值时必须保留历史写入证据，不能把用户值记成 kaya 写入"
        );
        assert!(
            config["env"]["ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES"]
                .as_str()
                .unwrap()
                .contains("max_effort")
        );
        assert!(config["env"]["ANTHROPIC_BASE_URL"]
            .as_str()
            .unwrap()
            .contains("19738"));

        let mut third_entries = changed.clone();
        third_entries[0].models[0].thinking_default = Some("low".into());
        let (third, _) = sync_agents_with(
            &f.home,
            &third_entries,
            &mut store,
            &mut f.keys,
            recording_covers_true,
            |_, _| true,
            &GatewaySyncMode::Active(gw_snapshot(19739, false, &["claude-code"])),
            Some("claude-code"),
        );
        assert_eq!(action_of(&third, "claude-code"), SyncAction::Applied);
        let config: Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        assert_eq!(
            config["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "128000",
            "后续 sync 更新证据表后仍不得覆盖用户接管的默认值"
        );

        let (changed, _) = unapply_agent("claude-code", &f.home).unwrap();
        assert!(changed, "撤除其他 kaya 键后必须进入快照恢复路径");
        let restored: Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        assert_eq!(
            restored["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "128000",
            "接管前不存在的键也不得在撤除和快照恢复时删除用户新增值"
        );
    }

    /// Unchanged 只证明「配置已一致」,不证明这些值由 kaya 写过。旧快照
    /// 缺证据时不得在 Unchanged 轮补造 ownership,否则后续变更会覆写不可
    /// 恢复的用户原值。
    #[test]
    fn sync_unchanged_does_not_manufacture_thinking_ownership_evidence() {
        let mut f = fixture();
        let mut entries = vec![entry(
            "p_0000d001",
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        entries[0].models[0].thinking = Some(true);
        entries[0].models[0].thinking_efforts = vec!["low".into(), "high".into()];
        entries[0].models[0].thinking_default = Some("low".into());
        f.keys
            .map
            .insert(api_key_name("p_0000d001"), "sk-ds".into());
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        let run = |f: &mut Fixture,
                   store: &mut Map<String, Value>,
                   entries: &[ModelProvider],
                   port,
                   force| {
            sync_agents_with(
                &f.home,
                entries,
                store,
                &mut f.keys,
                recording_covers_true,
                |_, _| true,
                &GatewaySyncMode::Active(gw_snapshot(port, false, &["claude-code"])),
                force,
            )
        };
        let (first, _) = run(&mut f, &mut store, &entries, 19737, None);
        assert_eq!(action_of(&first, "claude-code"), SyncAction::Applied);

        // 模拟功能上线前的旧 v2 快照:回填证据字段被清空。
        let root = f.home.join(".kaya");
        let mut legacy =
            kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
        legacy.last_applied_values.clear();
        kaya_core::agents::config_snapshot::write_snapshot(&root, &legacy).unwrap();

        let (same, _) = run(&mut f, &mut store, &entries, 19737, None);
        assert_eq!(action_of(&same, "claude-code"), SyncAction::Unchanged);
        let after =
            kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
        assert!(
            after.last_applied_values.is_empty(),
            "Unchanged 不得制造 ownership 证据"
        );

        let mut changed = entries.clone();
        changed[0].models[0].thinking_efforts = vec!["low".into(), "high".into(), "max".into()];
        changed[0].models[0].thinking_default = Some("max".into());
        let (blocked, _) = run(&mut f, &mut store, &changed, 19738, Some("claude-code"));
        let outcome = blocked
            .iter()
            .find(|o| o.agent_id == "claude-code")
            .unwrap();
        assert_eq!(outcome.action, SyncAction::Unchanged);
        assert!(outcome
            .warnings
            .iter()
            .any(|w| w == "takeover_not_restorable:claude-code"));
    }

    #[test]
    fn sync_unchanged_migrates_legacy_nondefault_context_ownership() {
        let mut f = fixture();
        let mut entries = vec![entry(
            "p_0000d001",
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        entries[0].models[0].context_window = Some(262_144);
        f.keys
            .map
            .insert(api_key_name("p_0000d001"), "sk-ds".into());
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        let run = |f: &mut Fixture, store: &mut Map<String, Value>, entries: &[ModelProvider]| {
            sync_agents_with(
                &f.home,
                entries,
                store,
                &mut f.keys,
                recording_covers_true,
                |_, _| true,
                &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
                None,
            )
        };
        let (first, _) = run(&mut f, &mut store, &entries);
        assert_eq!(action_of(&first, "claude-code"), SyncAction::Applied);

        // 旧版已经写了非默认窗口，但尚未引入 last_applied_values。
        let root = f.home.join(".kaya");
        let mut legacy =
            kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
        legacy.last_applied_values.clear();
        assert_eq!(
            legacy.keys.get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
            Some(&None)
        );
        kaya_core::agents::config_snapshot::write_snapshot(&root, &legacy).unwrap();

        let (same, _) = run(&mut f, &mut store, &entries);
        assert_eq!(action_of(&same, "claude-code"), SyncAction::Unchanged);
        let migrated =
            kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
        assert_eq!(
            migrated
                .last_applied_values
                .get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
            Some(&"262144".to_string()),
            "快照明确接管前不存在时，Unchanged 应接续旧版非默认窗口的所有权"
        );
        assert_eq!(
            migrated
                .displaced_values
                .get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
            Some(&serde_json::json!("262144")),
            "推断认领没有写盘，盘上值必须先备份，Revoke 才能写回"
        );

        let mut changed = entries.clone();
        changed[0].models[0].context_window = Some(1_048_576);
        let (applied, _) = run(&mut f, &mut store, &changed);
        assert_eq!(action_of(&applied, "claude-code"), SyncAction::Applied);
        let config: Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        assert_eq!(config["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "1048576");

        let after_apply =
            kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
        assert_eq!(
            after_apply
                .displaced_values
                .get("env.CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
            Some(&serde_json::json!("262144")),
            "覆写后仍须保留迁移时备份的原值"
        );
        let (changed, _) = unapply_agent("claude-code", &f.home).unwrap();
        assert!(changed, "撤除 kaya 键后必须进入快照恢复路径");
        let restored: Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        assert_eq!(
            restored["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "262144",
            "Revoke 必须写回迁移时备份的值，而不是按「接管前不存在」删除"
        );
    }

    /// 把快照退化成「功能上线前的旧 v2 快照」:思考能力 / 默认档键不在
    /// `keys` 里(旧版 `managed_key_paths` 没有它们),也没有
    /// `last_applied_values` 证据 —— 恢复写不回来,Revoke 只能保留盘上值。
    use crate::agent_config::strip_thinking_snapshot_evidence;

    /// 2026-10-24 review 阻塞修复(路径一:旧快照 → Unchanged → Revoke)。
    ///
    /// 旧 v2 快照没有思考键的 `keys` 记录,`Unchanged` 轮早退既不拍快照
    /// 也不记 ownership 证据 —— Revoke 无条件摘除 = **删了恢复不回来**。
    /// 逐键证据闸下,盘上值必须原样保留。
    #[test]
    fn sync_revoke_keeps_thinking_values_when_old_snapshot_cannot_restore_them() {
        let mut f = fixture();
        let mut entries = vec![entry(
            "p_0000d001",
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        entries[0].models[0].thinking = Some(true);
        entries[0].models[0].thinking_efforts = vec!["low".into(), "high".into()];
        entries[0].models[0].thinking_default = Some("low".into());
        f.keys
            .map
            .insert(api_key_name("p_0000d001"), "sk-ds".into());
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        let run = |f: &mut Fixture,
                   store: &mut Map<String, Value>,
                   entries: &[ModelProvider],
                   mode: &GatewaySyncMode| {
            sync_agents_with(
                &f.home,
                entries,
                store,
                &mut f.keys,
                recording_covers_true,
                |_, _| true,
                mode,
                None,
            )
        };
        let (first, _) = run(
            &mut f,
            &mut store,
            &entries,
            &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
        );
        assert_eq!(action_of(&first, "claude-code"), SyncAction::Applied);

        let root = f.home.join(".kaya");
        strip_thinking_snapshot_evidence(&root);

        // Unchanged:盘上仍是 kaya 形态 → 早退,不拍快照、不补证据。
        let (same, _) = run(
            &mut f,
            &mut store,
            &entries,
            &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
        );
        assert_eq!(action_of(&same, "claude-code"), SyncAction::Unchanged);
        let after =
            kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
        assert!(
            after.last_applied_values.is_empty(),
            "Unchanged 不得制造 ownership 证据"
        );

        // 停网关 → Revoke:没有证据 + 快照写不回来 ⇒ 保留盘上现值。
        let (revoked, _) = run(&mut f, &mut store, &entries, &GatewaySyncMode::Disabled);
        assert_eq!(action_of(&revoked, "claude-code"), SyncAction::Unapplied);
        let config: Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        assert_eq!(
            config["effortLevel"], "low",
            "旧快照恢复不回来的思考档位不得被 Revoke 删除"
        );
        assert!(config["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
        assert!(
            config["env"]["ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES"]
                .as_str()
                .is_some_and(|v| v.contains("thinking")),
            "旧快照恢复不回来的能力声明同样保留"
        );
        // 其余托管键照旧摘除(端点 / 模型回到快照里的用户原值 —— fixture
        // 接管前没有 base_url,恢复后应为缺失)。
        assert!(
            config["env"].get("ANTHROPIC_BASE_URL").is_none(),
            "端点仍必须摘除(快照里接管前不存在)"
        );
    }

    /// 2026-10-24 review 阻塞修复(路径二:旧快照 → 接管降级 → Revoke)。
    ///
    /// 可恢复性闸把 apply 拦下(旧快照没有四键原值)→ 盘上是用户自己的
    /// 值;随后停网关 / 解绑走同一 `unapply` —— 用户值必须原样保留。
    #[test]
    fn sync_revoke_keeps_user_thinking_values_after_degrade_on_old_snapshot() {
        let mut f = fixture();
        let mut entries = vec![entry(
            "p_0000d001",
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        entries[0].models[0].thinking = Some(true);
        entries[0].models[0].thinking_efforts = vec!["low".into(), "high".into()];
        entries[0].models[0].thinking_default = Some("low".into());
        f.keys
            .map
            .insert(api_key_name("p_0000d001"), "sk-ds".into());
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);

        // 用户自有配置:第三方端点 + 自配的思考声明 / 档位。
        let path = config_path(&f, "claude-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://user.example/v1",
                    "ANTHROPIC_MODEL": "user-model",
                    "CLAUDE_CODE_EFFORT_LEVEL": "medium",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES": "user-opus-capabilities"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        // 先真实拍一张再退化:旧版 capture 不抓这四键。
        let root = f.home.join(".kaya");
        kaya_core::agents::config_snapshot::capture_if_needed(&root, "claude-code", &path, false)
            .unwrap();
        strip_thinking_snapshot_evidence(&root);

        let run = |f: &mut Fixture,
                   store: &mut Map<String, Value>,
                   entries: &[ModelProvider],
                   mode: &GatewaySyncMode| {
            sync_agents_with(
                &f.home,
                entries,
                store,
                &mut f.keys,
                recording_covers_true,
                |_, _| true,
                mode,
                None,
            )
        };
        let (degraded, _) = run(
            &mut f,
            &mut store,
            &entries,
            &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
        );
        let outcome = degraded
            .iter()
            .find(|o| o.agent_id == "claude-code")
            .unwrap();
        assert_eq!(outcome.action, SyncAction::Unchanged);
        assert!(outcome
            .warnings
            .iter()
            .any(|w| w == "takeover_not_restorable:claude-code"));
        let untouched: Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        assert_eq!(untouched["env"]["CLAUDE_CODE_EFFORT_LEVEL"], "medium");
        assert_eq!(
            untouched["env"]["ANTHROPIC_BASE_URL"],
            "https://user.example/v1"
        );

        // 停网关 → Revoke:用户值一条都不能丢。
        let (revoked, _) = run(&mut f, &mut store, &entries, &GatewaySyncMode::Disabled);
        assert_eq!(action_of(&revoked, "claude-code"), SyncAction::Unapplied);
        let config: Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        assert_eq!(
            config["env"]["CLAUDE_CODE_EFFORT_LEVEL"], "medium",
            "降级后 Revoke 不得删除用户自配的思考档位"
        );
        assert_eq!(
            config["env"]["ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES"],
            "user-opus-capabilities",
            "降级后 Revoke 不得删除用户自配的能力声明"
        );
        assert_eq!(
            config["env"]["ANTHROPIC_BASE_URL"],
            "https://user.example/v1"
        );
        assert_eq!(config["env"]["ANTHROPIC_MODEL"], "user-model");
    }

    #[test]
    fn sync_keeps_success_when_endpoint_evidence_cannot_be_recorded() {
        let mut f = fixture();
        let entries = vec![entry(
            "p_0000d001",
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        f.keys
            .map
            .insert(api_key_name("p_0000d001"), "sk-ds".into());
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        // 损坏的原快照不可覆写;空配置仍可安全写网关形态。
        let path = f.home.join(".kaya/agent-config-snapshots/claude-code.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"broken snapshot").unwrap();
        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers_true,
            |_, _| true,
            &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
            Some("claude-code"),
        );
        let outcome = outcomes
            .iter()
            .find(|o| o.agent_id == "claude-code")
            .unwrap();
        assert_eq!(outcome.action, SyncAction::Applied);
        assert!(outcome
            .warnings
            .iter()
            .any(|w| w == "snapshot_corrupt:claude-code"));
        assert_eq!(std::fs::read(&path).unwrap(), b"broken snapshot");
        assert!(read_config(&f, "claude-code").contains("http://127.0.0.1:19737"));
    }

    #[test]
    fn sync_does_not_claim_user_loopback_endpoint_but_migrates_known_gateway_port() {
        for (user_url, force, provider_url) in [
            (
                "http://127.0.0.1:11434/v1",
                false,
                "https://ds.example/anthropic",
            ),
            (
                "http://localhost:11434/v1",
                true,
                "https://ds.example/anthropic",
            ),
            (
                "http://localhost:11434/v1",
                true,
                "http://localhost:11434/v1",
            ),
            (
                "https://localhost.evil.example/v1",
                true,
                "https://ds.example/anthropic",
            ),
            (
                "https://example.com/v1?proxy=localhost",
                true,
                "https://ds.example/anthropic",
            ),
        ] {
            let mut f = fixture();
            let entries = vec![entry(
                "p_0000d001",
                Some(ep(provider_url, "deepseek-v4")),
                None,
            )];
            f.keys
                .map
                .insert(api_key_name("p_0000d001"), "sk-ds".into());
            let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
            let run = |f: &mut Fixture, store: &mut Map<String, Value>, port, forced| {
                sync_agents_with(
                    &f.home,
                    &entries,
                    store,
                    &mut f.keys,
                    recording_covers,
                    |_, _| true,
                    &GatewaySyncMode::Active(gw_snapshot(port, false, &["claude-code"])),
                    forced,
                )
            };
            let (first, _) = run(&mut f, &mut store, 19737, Some("claude-code"));
            assert_eq!(action_of(&first, "claude-code"), SyncAction::Applied);
            let root = f.home.join(".kaya");
            let snap =
                kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
            assert_eq!(
                snap.last_applied_base_url.as_deref(),
                Some("http://127.0.0.1:19737")
            );
            // 已明确写出的旧端点可随实际网关迁移,原快照键保持不变。
            let (moved, _) = run(&mut f, &mut store, 19738, None);
            assert_eq!(action_of(&moved, "claude-code"), SyncAction::Applied);
            let after =
                kaya_core::agents::config_snapshot::load_snapshot(&root, "claude-code").unwrap();
            assert_eq!(snap.keys, after.keys);
            assert_eq!(
                after.last_applied_base_url.as_deref(),
                Some("http://127.0.0.1:19738")
            );
            let path = config_path(&f, "claude-code");
            let mut cfg: serde_json::Value =
                serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
            cfg["env"]["ANTHROPIC_BASE_URL"] = serde_json::json!(user_url);
            std::fs::write(&path, serde_json::to_vec(&cfg).unwrap()).unwrap();
            let (out, _) = run(
                &mut f,
                &mut store,
                19738,
                if force { Some("claude-code") } else { None },
            );
            let current: serde_json::Value =
                serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
            assert_eq!(current["env"]["ANTHROPIC_BASE_URL"], user_url, "{out:?}");
            assert!(
                out.iter().any(|o| o
                    .warnings
                    .iter()
                    .any(|w| w.starts_with("takeover_not_restorable:"))),
                "{out:?}"
            );
        }
    }

    #[test]
    fn sync_captures_snapshot_on_first_takeover_and_restores_on_revoke() {
        let mut f = fixture();
        // 用户接管前的自有配置
        let path = config_path(&f, "claude-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://old-gw.example",
                    "ANTHROPIC_AUTH_TOKEN": "sk-user-own",
                    "ANTHROPIC_API_KEY": "sk-ant-own"
                },
                "permissions": {"allow": ["Bash(ls)"]}
            }))
            .unwrap(),
        )
        .unwrap();

        let id = "p_0000d001";
        f.keys.map.insert(api_key_name(id), "sk-ds".into());
        let entries = vec![entry(
            id,
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        let gw = gw_snapshot(19737, false, &["claude-code"]);

        // 接管:apply + 快照落盘
        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers,
            |_, _| true,
            &GatewaySyncMode::Active(gw.clone()),
            Some("claude-code"),
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Applied);
        let snap =
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "claude-code")
                .expect("接管应落快照");
        assert_eq!(
            snap.keys["env.ANTHROPIC_AUTH_TOKEN"],
            Some(serde_json::json!("sk-user-own"))
        );

        // 撤除:via=false → Revoke → 用户值恢复
        let mut store = store_bound_via(&[("claude-code", &entries[0], false)]);
        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers,
            |_, _| true,
            &GatewaySyncMode::Active(gw),
            Some("claude-code"),
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Unapplied);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["env"]["ANTHROPIC_BASE_URL"], "https://old-gw.example");
        assert_eq!(v["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-user-own");
        assert_eq!(v["env"]["ANTHROPIC_API_KEY"], "sk-ant-own");
        assert!(v["env"].get("ANTHROPIC_MODEL").is_none());
        assert_eq!(v["permissions"]["allow"][0], "Bash(ls)");
        assert!(
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "claude-code")
                .is_none(),
            "恢复后快照已删"
        );

        // 第二轮 Revoke(2026-10-24 review I1):恢复出来的用户值不是 kaya
        // 痕迹 —— 判据必须按「kaya 形状」而不是「有没有值」,否则再跑一次
        // unapply 会把 base_url / model / token 无条件删掉且再也恢复不回来
        // (快照已删)。
        //
        // 两轮都要覆盖:① **强制** Revoke —— `agents_model_set_via_gateway` /
        // `agents_model_set_scope` 走 force sync,此前 `if !force` 让强制路径
        // 绕过保护,连续两次强制动作就把用户配置删干净;② 非强制。
        // force 下收尾语义照旧(kaya_managed 落 false)→ Unchanged;
        // 非 force → Skipped。两者都**不得调 unapply**。
        for (round, force, want_action) in [
            ("强制", Some("claude-code"), SyncAction::Unchanged),
            ("非强制", None, SyncAction::Skipped),
        ] {
            let (again, _) = sync_agents_with(
                &f.home,
                &entries,
                &mut store,
                &mut f.keys,
                recording_covers,
                |_, _| true,
                &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
                force,
            );
            assert_eq!(
                action_of(&again, "claude-code"),
                want_action,
                "{round} Revoke 无 kaya 痕迹不得调 unapply"
            );
            let v: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(
                v["env"]["ANTHROPIC_BASE_URL"], "https://old-gw.example",
                "{round} Revoke 不得删除恢复出来的用户端点"
            );
            assert_eq!(
                v["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-user-own",
                "{round} Revoke 不得删除恢复出来的用户 token"
            );
            assert_eq!(v["env"]["ANTHROPIC_API_KEY"], "sk-ant-own");
            if force.is_some() {
                // force 早退仍要收尾:kaya 不再管理该配置。
                assert_eq!(
                    bindings_detail_of(&store)
                        .get("claude-code")
                        .and_then(|b| b.kaya_managed),
                    Some(false),
                    "{round} 收尾必须落 kaya_managed=false"
                );
            }
        }
    }

    /// 2026-10-24 review B1:Revoke 恢复出来的用户配置不能被**后续的**
    /// 「删 provider / 显式解绑」再删一次 —— 这两个 unapply 调用点同样要过
    /// kaya 痕迹闸(此前只有 sync 的 Revoke 分支有闸)。
    #[test]
    fn delete_provider_or_unbind_after_revoke_keeps_restored_user_config() {
        let mut f = fixture();
        let path = config_path(&f, "claude-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://old-gw.example",
                    "ANTHROPIC_AUTH_TOKEN": "sk-user-own"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let id = "p_0000d001";
        f.keys.map.insert(api_key_name(id), "sk-ds".into());
        let entries = vec![entry(
            id,
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        let mut store = store_bound_via(&[("claude-code", &entries[0], true)]);
        let gw = gw_snapshot(19737, false, &["claude-code"]);
        let (first, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers,
            |_, _| true,
            &GatewaySyncMode::Active(gw.clone()),
            Some("claude-code"),
        );
        assert_eq!(action_of(&first, "claude-code"), SyncAction::Applied);

        // 第一轮 Revoke:用户值写回、快照删除。
        let mut store = store_bound_via(&[("claude-code", &entries[0], false)]);
        let (revoked, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers,
            |_, _| true,
            &GatewaySyncMode::Active(gw),
            Some("claude-code"),
        );
        assert_eq!(action_of(&revoked, "claude-code"), SyncAction::Unapplied);
        let assert_intact = |f: &Fixture, when: &str| {
            let v: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(config_path(f, "claude-code")).unwrap(),
            )
            .unwrap();
            assert_eq!(
                v["env"]["ANTHROPIC_BASE_URL"], "https://old-gw.example",
                "{when}:用户端点不得被删除"
            );
            assert_eq!(
                v["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-user-own",
                "{when}:用户 token 不得被删除"
            );
        };
        assert_intact(&f, "Revoke 后");

        // ① 显式解绑:只清绑定,不动配置。
        let (changed, _) = unapply_agent("claude-code", &f.home).unwrap();
        assert!(!changed, "无 kaya 痕迹时解绑不得写盘");
        assert_intact(&f, "显式解绑后");

        // ② 删 provider(providers 变空 → 绑定目标不可解析):只清绑定。
        let (outcomes, _) = sync_agents(
            &f.home,
            &[],
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
            None,
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Unchanged);
        assert!(
            binding_of(&store, "claude-code").is_none(),
            "目标不可解析必须清绑定"
        );
        assert_intact(&f, "删 provider 后");
    }

    /// 2026-10-24 第四轮 review:user settings 已恢复 / 手清干净、无快照，
    /// 但 kaya 自有的 `--settings` 启动隔离文件仍指着旧网关 —— Revoke 不能
    /// 因为「user settings 无 kaya 痕迹」就早退，必须复位隔离文件，同时
    /// **不得动用户配置**。
    #[test]
    fn revoke_resets_dirty_launch_settings_without_touching_user_config() {
        let mut f = fixture();
        let path = config_path(&f, "claude-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://old-gw.example",
                    "ANTHROPIC_AUTH_TOKEN": "sk-user-own"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let launch = f.home.join(".kaya/agents/claude/settings.json");
        std::fs::create_dir_all(launch.parent().unwrap()).unwrap();
        let dirty = serde_json::json!({
            "env": {
                "ANTHROPIC_BASE_URL": "http://127.0.0.1:19737",
                "ANTHROPIC_AUTH_TOKEN": "kayagw_claude-code_x"
            }
        });
        std::fs::write(&launch, dirty.to_string()).unwrap();

        let id = "p_0000d001";
        f.keys.map.insert(api_key_name(id), "sk-ds".into());
        let entries = vec![entry(
            id,
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        let mut store = store_bound_via(&[("claude-code", &entries[0], false)]);
        for (round, force) in [("非 force", None), ("force", Some("claude-code"))] {
            // 每轮重新写脏：两条路径都必须复位。
            std::fs::write(&launch, dirty.to_string()).unwrap();
            let (outcomes, _) = sync_agents_with(
                &f.home,
                &entries,
                &mut store,
                &mut f.keys,
                recording_covers,
                |_, _| true,
                &GatewaySyncMode::Active(gw_snapshot(19737, false, &["claude-code"])),
                force,
            );
            assert_eq!(
                action_of(&outcomes, "claude-code"),
                SyncAction::Unapplied,
                "{round} Revoke 必须复位残留的启动隔离文件"
            );
            let v: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&launch).unwrap()).unwrap();
            assert_eq!(v, serde_json::json!({}), "{round} 隔离文件必须清空");
            let u: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(
                u["env"]["ANTHROPIC_BASE_URL"], "https://old-gw.example",
                "{round}:用户端点不得被删"
            );
            assert_eq!(
                u["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-user-own",
                "{round}:用户 token 不得被删"
            );
        }
    }

    #[test]
    fn sync_revoke_without_snapshot_keeps_legacy_delete_semantics() {
        let mut f = fixture();
        // kaya 形态但无快照(存量用户):撤除退化为纯摘除 + snapshot_missing sentinel
        let path = config_path(&f, "claude-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "http://127.0.0.1:19737",
                    "ANTHROPIC_MODEL": "kaya/m_0000d001",
                    "ANTHROPIC_AUTH_TOKEN": "kayagw_claude-code_abc123"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let id = "p_0000d001";
        f.keys.map.insert(api_key_name(id), "sk-ds".into());
        let entries = vec![entry(
            id,
            Some(ep("https://ds.example/anthropic", "deepseek-v4")),
            None,
        )];
        let mut store = store_bound_via(&[("claude-code", &entries[0], false)]);
        let gw = gw_snapshot(19737, false, &["claude-code"]);
        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers,
            |_, _| true,
            &GatewaySyncMode::Active(gw),
            Some("claude-code"),
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Unapplied);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            v["env"].get("ANTHROPIC_BASE_URL").is_none(),
            "无快照:纯摘除"
        );
    }

    /// spec §4.3:条目被删 / 端点被摘除的 un-apply 分支同样恢复快照 ——
    /// 用户接管前的原值写回、快照删除(预置快照 = 接管时捕获的等价物,
    /// 直接调引擎写入,避免把测试耦合到 apply 分支的捕获时序)。
    #[test]
    fn sync_restores_snapshot_when_entry_deleted() {
        let mut f = fixture();
        let path = config_path(&f, "claude-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://old-gw.example",
                    "ANTHROPIC_AUTH_TOKEN": "sk-user-own"
                },
                "permissions": {"allow": ["Bash(ls)"]}
            }))
            .unwrap(),
        )
        .unwrap();
        kaya_core::agents::config_snapshot::capture_if_needed(
            &f.home.join(".kaya"),
            "claude-code",
            &path,
            false,
        )
        .unwrap();
        // kaya 接管后的形态覆写
        apply(
            &f,
            "claude-code",
            "http://127.0.0.1:19737",
            "kayagw_claude-code_abc123",
            "kaya/m_0000d001",
            false,
        );
        let mut store = store_with(&[("claude-code", "m_0000d001")]);

        // 条目已删(entries 空)→ un-apply + 清绑定 + 快照恢复
        let (outcomes, bindings_changed) = sync_agents(
            &f.home,
            &[],
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
            None,
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Unapplied);
        assert!(bindings_changed);
        let v: serde_json::Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        assert_eq!(v["env"]["ANTHROPIC_BASE_URL"], "https://old-gw.example");
        assert_eq!(v["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-user-own");
        assert!(v["env"].get("ANTHROPIC_MODEL").is_none());
        assert_eq!(v["permissions"]["allow"][0], "Bash(ls)");
        assert!(
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "claude-code")
                .is_none(),
            "恢复后快照已删"
        );
    }

    /// spec §5.2(2026-10-15 review fix):快照记录的 config_path(路径 A)与
    /// 当前解析路径(路径 B)不一致 = 用户在接管期间搬了配置目录
    /// (CLAUDE_CONFIG_DIR)。恢复仍写到 B(agent 现在实际读的路径),推
    /// `snapshot_path_moved:claude-code` sentinel;A 不被创建 / 改动。
    #[test]
    fn sync_restore_warns_when_snapshot_path_moved() {
        let mut f = fixture();
        // 接管时的旧配置目录(路径 A):用户原值在这里被捕获进快照。
        let path_a = f.home.join("moved-away").join("settings.json");
        std::fs::create_dir_all(path_a.parent().unwrap()).unwrap();
        std::fs::write(
            &path_a,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://old-gw.example",
                    "ANTHROPIC_AUTH_TOKEN": "sk-user-own"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        kaya_core::agents::config_snapshot::capture_if_needed(
            &f.home.join(".kaya"),
            "claude-code",
            &path_a,
            false,
        )
        .unwrap();
        // 用户随后搬走配置目录:A 已不存在(恢复不得把它建回来)。
        std::fs::remove_file(&path_a).unwrap();

        // 当前解析路径(路径 B)上是 kaya 接管后的形态。
        let path_b = config_path(&f, "claude-code");
        assert_ne!(path_a, path_b, "测试前提:快照路径与当前解析路径不同");
        apply(
            &f,
            "claude-code",
            "http://127.0.0.1:19737",
            "kayagw_claude-code_abc123",
            "kaya/m_0000d001",
            false,
        );
        let mut store = store_with(&[("claude-code", "m_0000d001")]);

        // 条目已删(entries 空)→ un-apply + 清绑定 + 快照恢复(到 B)。
        let (outcomes, _) = sync_agents(
            &f.home,
            &[],
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
            None,
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Unapplied);
        let o = outcomes
            .iter()
            .find(|o| o.agent_id == "claude-code")
            .unwrap();
        assert!(
            o.warnings
                .iter()
                .any(|w| w == "snapshot_path_moved:claude-code"),
            "路径搬移必须留 sentinel: {:?}",
            o.warnings
        );
        // 用户原值写回当前路径 B
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path_b).unwrap()).unwrap();
        assert_eq!(v["env"]["ANTHROPIC_BASE_URL"], "https://old-gw.example");
        assert_eq!(v["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-user-own");
        assert!(v["env"].get("ANTHROPIC_MODEL").is_none());
        // 旧路径 A 不被创建 / 改动
        assert!(!path_a.exists(), "恢复不得把旧路径建回来");
    }

    /// spec §4.3:悬空绑定收敛(读路径)同样恢复快照 —— TOML 直写
    /// (kimi-code)覆盖另一条序列化路径。
    #[test]
    fn reconcile_dangling_binding_restores_snapshot() {
        let f = fixture();
        // 用户接管前的自有配置(TOML)
        let path = config_path(&f, "kimi-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "default_model = \"user/own-model\"\n").unwrap();
        kaya_core::agents::config_snapshot::capture_if_needed(
            &f.home.join(".kaya"),
            "kimi-code",
            &path,
            false,
        )
        .unwrap();
        // kaya 接管形态
        apply(&f, "kimi-code", KIMI_BASE, "sk-old", KIMI_MODEL, false);
        let mut store = store_with(&[("kimi-code", "m_deadbeef")]);

        // 绑定条目不在库里 → un-apply + 清绑定 + 快照恢复
        let (changed, warnings) =
            reconcile_dangling_binding("kimi-code", &f.home, &[], &mut store).unwrap();
        assert!(changed);
        assert!(warnings.is_empty(), "有快照的恢复无 sentinel: {warnings:?}");
        let text = read_config(&f, "kimi-code");
        assert!(
            text.contains("default_model = \"user/own-model\""),
            "用户原值必须写回: {text}"
        );
        assert!(!text.contains("kaya-switch"), "kaya 痕迹必须移除: {text}");
        assert!(
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "kimi-code")
                .is_none(),
            "恢复后快照已删"
        );
    }

    /// spec §4.3:显式解绑(unapply_agent)同样恢复快照。
    #[test]
    fn unapply_agent_restores_snapshot() {
        let f = fixture();
        let path = config_path(&f, "claude-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://old-gw.example",
                    "ANTHROPIC_AUTH_TOKEN": "sk-user-own"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        kaya_core::agents::config_snapshot::capture_if_needed(
            &f.home.join(".kaya"),
            "claude-code",
            &path,
            false,
        )
        .unwrap();
        apply(
            &f,
            "claude-code",
            "http://127.0.0.1:19737",
            "kayagw_claude-code_abc123",
            "kaya/m_0000d001",
            false,
        );

        let (changed, warnings) = unapply_agent("claude-code", &f.home).unwrap();
        assert!(changed);
        assert!(warnings.is_empty(), "有快照的恢复无 sentinel: {warnings:?}");
        let v: serde_json::Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        assert_eq!(v["env"]["ANTHROPIC_BASE_URL"], "https://old-gw.example");
        assert_eq!(v["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-user-own");
        assert!(v["env"].get("ANTHROPIC_MODEL").is_none());
        assert!(
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "claude-code")
                .is_none(),
            "恢复后快照已删"
        );
    }

    #[test]
    fn sync_unapplies_deleted_entry_and_clears_binding() {
        let mut f = fixture();
        let id = "m_0000a001";
        apply(&f, "kimi-code", KIMI_BASE, "sk-old", KIMI_MODEL, false);
        let mut store = store_with(&[("kimi-code", id)]);

        // entries 里已经没有这条了(用户把条目删了)→ un-apply + 清绑定。
        let (outcomes, bindings_changed) = sync_agents(
            &f.home,
            &[],
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unapplied);
        assert!(bindings_changed);
        assert_eq!(binding_of(&store, "kimi-code"), None);
        let text = read_config(&f, "kimi-code");
        assert!(!text.contains("kaya-switch"), "kaya 痕迹必须移除: {text}");
        assert!(!text.contains("sk-old"));
        assert_eq!(status(&f, "kimi-code").base_url, None);
        // 第二次:已经没有绑定了 → Skipped,不再碰文件。
        let before = read_config(&f, "kimi-code");
        let (outcomes, bindings_changed) = sync_agents(
            &f.home,
            &[],
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Skipped);
        assert!(!bindings_changed);
        assert_eq!(read_config(&f, "kimi-code"), before);
    }

    #[test]
    fn sync_unapplies_when_protocol_endpoint_removed() {
        let mut f = fixture();
        let id = "m_0000a001";
        apply(&f, "kimi-code", KIMI_BASE, "sk", KIMI_MODEL, false);
        let mut store = store_with(&[("kimi-code", id)]);
        // 条目还在,但 openai 端点被摘掉了(只剩 anthropic)→ kimi-code 不可解析。
        let e = entry(id, Some(ep("https://anthropic.example/v1", "m")), None);
        let (outcomes, bindings_changed) = sync_agents(
            &f.home,
            &[e],
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unapplied);
        assert!(bindings_changed);
        assert_eq!(binding_of(&store, "kimi-code"), None);
        assert!(!read_config(&f, "kimi-code").contains("kaya-switch"));
    }

    /// 2026-09-18(E53/E52b):停用(`enabled: false`)视同端点被摘掉 ——
    /// 可用性判定一律不可用,但字段值保留(重新启用即恢复)。
    #[test]
    fn disabled_endpoint_is_unusable_but_kept() {
        let mut disabled_openai = entry(
            "p_0000d001",
            None,
            Some(Ep {
                enabled: false,
                ..ep(KIMI_BASE, KIMI_MODEL)
            }),
        );
        assert!(endpoint_for(&disabled_openai, "kimi-code").is_none());
        assert!(resolved_endpoint(&disabled_openai, "kimi-code").is_none());
        // codex 可服务判定同样把停用切片当不存在(2026-11-21 起经
        // `bound_slice_servable` 的精确切片判定,不再看 provider 级 wire)。
        let mut codex_entry = entry(
            "p_0000d002",
            None,
            Some(Ep {
                wire: "both".into(),
                enabled: false,
                ..ep(CODEX_BASE, CODEX_MODEL)
            }),
        );
        assert!(!bound_slice_servable(
            &codex_entry,
            only_model(&codex_entry),
            "codex"
        ));

        // 停用 openai + 启用的 chat → openai 协议回退 chat(与「摘掉 openai
        // 切片」同口径);chat 也停用才彻底不可解析。
        disabled_openai.chat = Some(chat_ep("https://chat.example/v1"));
        assert_eq!(
            resolved_endpoint(&disabled_openai, "kimi-code")
                .unwrap()
                .base_url,
            "https://chat.example/v1"
        );
        disabled_openai.chat.as_mut().unwrap().enabled = false;
        assert!(resolved_endpoint(&disabled_openai, "kimi-code").is_none());

        // anthropic 停用:claude-code 不可解析(无回退)。
        let claude_disabled = entry(
            "p_0000d003",
            Some(Ep {
                enabled: false,
                ..ep("https://a.example/v1", "am")
            }),
            None,
        );
        assert!(resolved_endpoint(&claude_disabled, "claude-code").is_none());

        // 重新启用 → 原值恢复可解析。
        codex_entry.openai.as_mut().unwrap().enabled = true;
        assert!(bound_slice_servable(
            &codex_entry,
            only_model(&codex_entry),
            "codex"
        ));
        assert_eq!(
            resolved_endpoint(&codex_entry, "codex").unwrap().base_url,
            CODEX_BASE
        );
    }

    // —— 2026-11-21 Responses→Chat:模型级协议选择(单一事实源
    //    `gateway_protocol_slice`;网关装配 / 绑定校验 / 实例配置复验同口径)——

    /// 测试辅助:不引用 struct 字段给模型置 `responses_via_chat`(与手改库
    /// / 前端 wire 同一条 JSON 路径)。
    fn with_responses_via_chat(m: &ProviderModel, value: bool) -> ProviderModel {
        let mut v = serde_json::to_value(m).unwrap();
        v["responses_via_chat"] = serde_json::json!(value);
        serde_json::from_value(v).unwrap()
    }

    /// 有独立 Chat URL + openai wire=responses 时:只有显式
    /// `responses_via_chat=true` 的模型行把入站 Responses 改向 Chat URL
    /// (ResponsesToChat,`Adapted`);兄弟行(无键)原生 Responses 不变;
    /// 两行的 Chat 入站都用 Chat 端点。
    #[test]
    fn responses_via_chat_selector_routes_only_flagged_model_through_chat_url() {
        let mut p = entry(
            "p_0000f001",
            None,
            Some(Ep {
                wire: "responses".into(),
                ..ep("https://native.example/v1", "m1")
            }),
        );
        p.chat = Some(chat_ep("https://chat.example/v1"));
        // 兄弟行(不带偏好键)。
        let mut sibling = model_fixture("m2", &["openai"]);
        sibling.slug = Some("m2".into());
        p.models.push(sibling);
        let flagged = with_responses_via_chat(&p.models[0], true);

        let slice = gateway_protocol_slice(&p, &flagged, ProjectionProtocol::OpenAiResponses)
            .expect("指定行必须有 Responses 切片");
        assert_eq!(slice.base_url, "https://chat.example/v1");
        assert_eq!(slice.adapter, Some(AdapterKind::ResponsesToChat));
        assert_eq!(
            slice_kind(&p, &flagged, ProjectionProtocol::OpenAiResponses),
            Some(SliceKind::Adapted)
        );
        // 兄弟行:原生 Responses 不变。
        let native = gateway_protocol_slice(&p, &p.models[1], ProjectionProtocol::OpenAiResponses)
            .expect("兄弟行原生 Responses 切片必须在");
        assert_eq!(native.base_url, "https://native.example/v1");
        assert_eq!(native.adapter, None);
        assert_eq!(
            slice_kind(&p, &p.models[1], ProjectionProtocol::OpenAiResponses),
            Some(SliceKind::Native)
        );
        // 两行的 Chat 入站都走 Chat 端点(wire=responses 时 openai 不覆盖 Chat)。
        for m in [&flagged, &p.models[1]] {
            let chat = gateway_protocol_slice(&p, m, ProjectionProtocol::OpenAiChat)
                .expect("Chat 切片必须在");
            assert_eq!(chat.base_url, "https://chat.example/v1");
            assert_eq!(chat.adapter, None);
        }
        // codex 可服务:指定行(适配)与兄弟行(原生)都成立。
        assert!(bound_slice_servable(&p, &flagged, "codex"));
        assert!(bound_slice_servable(&p, &p.models[1], "codex"));
    }

    /// wire=both + 显式 true:Chat 路径**仍用 OpenAI URL**(openai 覆盖
    /// Chat 的端点优先级不受偏好影响);显式 true 时 Responses 同样经
    /// chat_base(OpenAI URL)适配。未标记行的两个协议都原生。
    #[test]
    fn responses_via_chat_selector_with_openai_both_keeps_openai_url() {
        let mut p = entry(
            "p_0000f002",
            None,
            Some(Ep {
                wire: "both".into(),
                ..ep("https://o.example.com/v1", "m1")
            }),
        );
        p.chat = Some(chat_ep("https://chat.example.com/v1"));
        let flagged = with_responses_via_chat(&p.models[0], true);
        let chat = gateway_protocol_slice(&p, &flagged, ProjectionProtocol::OpenAiChat)
            .expect("Chat 切片必须在");
        assert_eq!(
            chat.base_url, "https://o.example.com/v1",
            "openai 覆盖 Chat:Chat 路径必须用 OpenAI URL"
        );
        let resp = gateway_protocol_slice(&p, &flagged, ProjectionProtocol::OpenAiResponses)
            .expect("显式 true:Responses 切片必须在");
        assert_eq!(resp.base_url, "https://o.example.com/v1");
        assert_eq!(resp.adapter, Some(AdapterKind::ResponsesToChat));
        // 对照:未标记行 Responses 原生(adapter None)。
        let plain = gateway_protocol_slice(&p, &p.models[0], ProjectionProtocol::OpenAiResponses)
            .expect("未标记行原生 Responses 切片必须在");
        assert_eq!(plain.base_url, "https://o.example.com/v1");
        assert_eq!(plain.adapter, None);
    }

    /// 坏库标记不得偷偷回原生:wire=responses 原生在、显式 true 但**无
    /// Chat 切片** → 入站 Responses **没有切片**(不是原生);端点全停用
    /// 同理;模型停用 / protocols 不覆盖 → 全部无切片。
    #[test]
    fn responses_via_chat_selector_without_chat_slice_has_no_slice() {
        let p = entry(
            "p_0000f003",
            None,
            Some(Ep {
                wire: "responses".into(),
                ..ep("https://native.example/v1", "m1")
            }),
        );
        let flagged = with_responses_via_chat(&p.models[0], true);
        assert!(
            gateway_protocol_slice(&p, &flagged, ProjectionProtocol::OpenAiResponses).is_none(),
            "true 但无 Chat 切片:不得回原生 Responses"
        );
        assert!(!bound_slice_servable(&p, &flagged, "codex"));
        // 端点全停用的坏库标记同样不得回原生。
        let mut disabled = p.clone();
        disabled.openai.as_mut().unwrap().enabled = false;
        let flagged2 = with_responses_via_chat(&disabled.models[0], true);
        assert!(
            gateway_protocol_slice(&disabled, &flagged2, ProjectionProtocol::OpenAiResponses)
                .is_none()
        );
        // 模型停用 → 全协议无切片。
        let mut off = p.clone();
        off.models[0].enabled = false;
        assert!(
            gateway_protocol_slice(&off, &off.models[0], ProjectionProtocol::OpenAiResponses)
                .is_none()
        );
        // protocols 不覆盖 openai → 无 Responses 切片。
        let mut anthropic_only = p.clone();
        anthropic_only.models[0].protocols = vec!["anthropic".into()];
        assert!(gateway_protocol_slice(
            &anthropic_only,
            &anthropic_only.models[0],
            ProjectionProtocol::OpenAiResponses
        )
        .is_none());
    }

    /// ChatGPT 固定契约:偏好键对 ChatGPT **无效**(永不 ResponsesToChat)。
    /// 未规范化 fixture(wire=chat + 手改 true)→ 无原生 Responses 切片
    /// (不得合成 ResponsesToChat);Chat 入站走 ChatToResponses 反向适配
    /// (既有契约);规范化形态(wire=responses)→ Responses 恒原生。
    #[test]
    fn responses_via_chat_selector_never_adapts_chatgpt_flavor() {
        let mut p = entry(
            "p_0000f004",
            None,
            Some(ep("https://chatgpt.com/backend-api/codex", "gpt-6-astra")),
        );
        p.preset_id = Some("openai-chatgpt".into());
        let flagged = with_responses_via_chat(&p.models[0], true);
        // 未规范化(wire=chat):无原生 Responses → 无切片,绝不 ResponsesToChat。
        assert!(
            gateway_protocol_slice(&p, &flagged, ProjectionProtocol::OpenAiResponses).is_none(),
            "ChatGPT 未规范化 fixture 不得走新方向"
        );
        // Chat 入站:既有 ChatToResponses 反向适配(与偏好无关)。
        let chat = gateway_protocol_slice(&p, &flagged, ProjectionProtocol::OpenAiChat)
            .expect("Chat 切片必须在");
        assert_eq!(chat.adapter, Some(AdapterKind::ChatToResponses));
        // 规范化(wire=responses):Responses 恒原生,base_url 为 ChatGPT 端点。
        let mut normalized = p.clone();
        normalized.openai.as_mut().unwrap().wire = "responses".into();
        let native =
            gateway_protocol_slice(&normalized, &flagged, ProjectionProtocol::OpenAiResponses)
                .expect("规范化 ChatGPT 原生 Responses 切片必须在");
        assert_eq!(native.base_url, "https://chatgpt.com/backend-api/codex");
        assert_eq!(native.adapter, None);
        assert!(bound_slice_servable(&normalized, &flagged, "codex"));
    }

    /// 2026-09-18(E53/E52b):绑定条目的服务端点被停用 = 与「摘掉端点」
    /// 同一条收敛路径(un-apply + 清绑定);停用前的配置被移除。
    #[test]
    fn sync_unapplies_when_protocol_endpoint_disabled() {
        let mut f = fixture();
        let id = "m_0000a001";
        apply(&f, "kimi-code", KIMI_BASE, "sk", KIMI_MODEL, false);
        let mut store = store_with(&[("kimi-code", id)]);
        // 条目还在、openai 切片也在,但被停用了(值原样保留)。
        let e = entry(
            id,
            None,
            Some(Ep {
                enabled: false,
                ..ep(KIMI_BASE, KIMI_MODEL)
            }),
        );
        let (outcomes, bindings_changed) = sync_agents(
            &f.home,
            &[e.clone()],
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unapplied);
        assert!(bindings_changed);
        assert_eq!(binding_of(&store, "kimi-code"), None);
        assert!(!read_config(&f, "kimi-code").contains("kaya-switch"));

        // 重新启用后条目恢复可绑定(绑定已在停用时清掉,需用户重新「使用」)。
        let mut reenabled = e;
        reenabled.openai.as_mut().unwrap().enabled = true;
        assert!(resolved_endpoint(&reenabled, "kimi-code").is_some());
    }

    /// 停用 openai 但 chat 仍启用:openai 协议的收敛**不清绑定**,而是按
    /// chat 回退重新收敛(与「摘掉 openai 切片、chat 还在」同口径)。
    /// (2026-10-14 严格边界:收敛产物是网关形态,不是 chat 端点值。)
    #[test]
    fn sync_falls_back_to_chat_when_openai_disabled() {
        let mut f = fixture();
        let id = "p_0000a001";
        f.keys.map.insert(api_key_name(id), "sk".into());
        let mut e = entry(
            id,
            None,
            Some(Ep {
                enabled: false,
                ..ep(KIMI_BASE, KIMI_MODEL)
            }),
        );
        e.chat = Some(chat_ep("https://chat.example/v1"));
        let mut store = store_bound_via(&[("kimi-code", &e, true)]);
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let (outcomes, bindings_changed) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw),
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        let _ = bindings_changed;
        assert_binding_intact(&store, "kimi-code", id, Some(true));
        let s = status(&f, "kimi-code");
        assert_eq!(s.base_url.as_deref(), Some("http://127.0.0.1:19737"));
        assert_eq!(s.model.as_deref(), Some("kaya/kimi-for-coding"));
    }

    /// 条目被删 + 配置本来就已经干净(un-apply 无改动)→ Unchanged,但仍要
    /// 清掉那条陈旧绑定(否则以后每次同步都会去读这条不存在的条目)。
    #[test]
    fn sync_clears_stale_binding_without_rewriting_clean_config() {
        let mut f = fixture();
        let mut store = store_with(&[("kimi-code", "m_0000a001")]);
        let (outcomes, bindings_changed) = sync_agents(
            &f.home,
            &[],
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unchanged);
        assert!(bindings_changed);
        assert_eq!(binding_of(&store, "kimi-code"), None);
        assert!(!config_path(&f, "kimi-code").exists(), "干净配置不写盘");
    }

    #[test]
    fn sync_skips_unbound_agents_and_leaves_files_untouched() {
        let mut f = fixture();
        // 用户自己配的 claude 配置(与 kaya 无关)。
        let path = config_path(&f, "claude-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = r#"{"env":{"ANTHROPIC_BASE_URL":"https://user.example"}}"#;
        std::fs::write(&path, original).unwrap();

        let mut store = Map::new();
        let (outcomes, bindings_changed) = sync_agents(
            &f.home,
            &[entry("p_0000a001", Some(ep(KIMI_BASE, KIMI_MODEL)), None)],
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
            None,
        );
        assert!(outcomes.iter().all(|o| o.action == SyncAction::Skipped));
        assert!(!bindings_changed);
        assert_eq!(read_config(&f, "claude-code"), original, "无绑定不得改文件");
        assert!(!backup_path(&f, "claude-code").exists());
    }

    #[test]
    fn sync_handles_claude_anthropic_and_codex_profile_layouts() {
        let mut f = fixture();
        let claude_id = "p_0000c001";
        let codex_id = "p_0000c002";
        f.keys
            .map
            .insert(api_key_name(claude_id), "sk-claude".into());
        f.keys.map.insert(api_key_name(codex_id), "sk-codex".into());
        // §17.4(2026-10-14):存量绑定在使用中的真实形态是「盘上配置带 kaya
        // 标记」—— legacy 直连形态(端点值与绑定条目一致 → Managed 静默
        // 迁网关,不算外部改动)。
        apply(
            &f,
            "claude-code",
            "https://anthropic-proxy.example/v1",
            "sk-claude",
            "claude-sonnet-4-5",
            false,
        );
        seed_codex_profile(
            &f,
            "https://api.deepseek.com/v1",
            "sk-codex",
            "deepseek-chat",
            None,
        );
        let entries = [
            entry(
                claude_id,
                Some(ep(
                    "https://anthropic-proxy.example/v1",
                    "claude-sonnet-4-5",
                )),
                None,
            ),
            entry(
                codex_id,
                None,
                Some(ep("https://api.deepseek.com/v1", "deepseek-chat")),
            ),
        ];
        let mut store = store_bound_via(&[
            ("claude-code", &entries[0], true),
            ("codex", &entries[1], true),
        ]);
        let gw = gw_snapshot(19737, false, &["claude-code", "codex"]);

        let (outcomes, _) = sync_agents(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw),
            None,
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Applied);
        assert_eq!(action_of(&outcomes, "codex"), SyncAction::Applied);
        // 2026-10-14 严格边界:收敛产物是网关形态,真实 base_url / key 不落配置。
        let s = status(&f, "claude-code");
        assert_eq!(s.base_url.as_deref(), Some("http://127.0.0.1:19737"));
        // 别名 = 绑定模型 slug;含 claude 子串的模型 id 按 §3.3 闸追加
        // `-<provider_id>` 后缀防 claude-code 误解析。
        assert_eq!(
            s.model.as_deref(),
            Some(format!("kaya/claude-sonnet-4-5-{claude_id}").as_str())
        );
        assert_eq!(
            file_key(&f, "claude-code").as_deref(),
            Some("kayagw_claude-code_0123456789abcdef")
        );
        assert!(
            !read_config(&f, "claude-code").contains("sk-claude"),
            "真实 key 不落 claude 配置"
        );
        // codex 的 home 语义 = 配置目录本身($CODEX_HOME 或 ~/.codex)。
        assert!(f.home.join(".codex").join("kaya.config.toml").exists());
        let s = status(&f, "codex");
        assert_eq!(s.model.as_deref(), Some("kaya/deepseek-chat"));
        assert_eq!(
            file_key(&f, "codex").as_deref(),
            Some("kayagw_codex_0123456789abcdef")
        );
        assert!(
            !read_config(&f, "codex").contains("api.deepseek.com"),
            "真实 base_url 不落 codex 配置"
        );
    }

    /// M1:某个 agent 的配置坏了(手改出非法 JSON)只让**那一个** agent 失败
    /// —— 消息带 agent id(Failed 变体),其余 agent 照常收敛,绑定也不因失败
    /// 被清掉(下次运行自然重试)。早先 `?` 早退会让 claude 的坏配置把
    /// opencode 的同步一起吞掉。
    #[test]
    fn sync_fails_only_the_broken_agent_and_keeps_going() {
        let mut f = fixture();
        let path = config_path(&f, "claude-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        let opencode_id = "m_0000a002";
        let mut store = store_with(&[("claude-code", "m_0000a001"), ("opencode", opencode_id)]);
        let entries = [
            entry("m_0000a001", Some(ep("https://a.example/v1", "m")), None),
            entry(opencode_id, None, Some(ep("https://o.example/v1", "om"))),
        ];
        // §17.4:opencode 侧先落一份带标记的旧值配置(存量使用中形态),
        // sync 才有「可收敛」的对象(零标记零配置的无 force 裸 sync 落 Skipped)。
        apply(
            &f,
            "opencode",
            "https://old.example/v1",
            "sk-old",
            "old-model",
            false,
        );

        let (outcomes, bindings_changed) = sync_agents(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
            None,
        );
        let failed = outcomes
            .iter()
            .find(|o| o.agent_id == "claude-code")
            .and_then(AgentSyncOutcome::error)
            .expect("claude-code 应带失败消息");
        assert!(failed.contains("claude-code"), "got: {failed}");
        assert_eq!(action_of(&outcomes, "claude-code").label(), "failed");
        // 后续 agent 照常被处理(顺序上 claude-code 在 opencode 之前)。
        // 2026-10-14 严格边界:Disabled = Revoke —— opencode 的 kaya 托管
        // 配置被撤除(Unapplied),真实 base_url / key 不落配置。
        assert_eq!(action_of(&outcomes, "opencode"), SyncAction::Unapplied);
        let text = read_config(&f, "opencode");
        assert!(
            !text.contains("provider.kaya") && !text.contains("\"kaya\""),
            "kaya 痕迹必须移除: {text}"
        );
        // 失败不清绑定 —— 保留下次重试的机会。
        let _ = bindings_changed;
        assert_binding_intact(&store, "claude-code", "m_0000a001", None);
        assert_binding_intact(&store, "opencode", opencode_id, None);
    }

    /// M1 的登记侧:claude 配置损坏时 kimi 的登记照跑。
    #[test]
    fn adopt_fails_only_the_broken_agent_and_keeps_going() {
        let mut f = fixture();
        apply(&f, "kimi-code", KIMI_BASE, "sk", KIMI_MODEL, false);
        f.keys
            .map
            .insert(api_key_name("p_0000a002"), "sk".to_string());
        let path = config_path(&f, "claude-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();

        let mut store = Map::new();
        let (outcomes, changed) = adopt_all(
            &f,
            &[entry("p_0000a002", None, Some(ep(KIMI_BASE, KIMI_MODEL)))],
            &mut store,
        );
        assert!(changed);
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        assert!(action_of(&outcomes, "claude-code").label().eq("failed"));
        assert_eq!(
            binding_of(&store, "kimi-code").as_deref(),
            Some("p_0000a002")
        );
    }

    /// M3:绑定指向的条目已不在库里(崩溃 / 非原子编排的残渣)→ 读路径把它
    /// 收敛掉:un-apply agent 配置 + 清绑定。否则面板显示「没在用」而 agent
    /// 还在用已删条目的端点与明文 key。
    #[test]
    fn reconcile_dangling_binding_unapplies_and_clears() {
        let f = fixture();
        apply(&f, "kimi-code", KIMI_BASE, "sk-old", KIMI_MODEL, false);
        let mut store = store_with(&[("kimi-code", "m_deadbeef")]);

        // 绑定条目还在库里 → 不算悬空,不碰。
        assert!(
            !reconcile_dangling_binding(
                "kimi-code",
                &f.home,
                &[entry("m_deadbeef", None, Some(ep(KIMI_BASE, KIMI_MODEL)))],
                &mut store
            )
            .unwrap()
            .0
        );
        assert_eq!(
            binding_of(&store, "kimi-code").as_deref(),
            Some("m_deadbeef")
        );

        // 绑定条目真没了(库里就算还有别的条目也不算数 —— 按 id 严格判定)
        // → un-apply + 清绑定。
        assert!(
            reconcile_dangling_binding(
                "kimi-code",
                &f.home,
                &[entry("m_0000a001", None, Some(ep(KIMI_BASE, KIMI_MODEL)))],
                &mut store
            )
            .unwrap()
            .0,
            "清绑定算改动(调用方据此落盘)"
        );
        assert_eq!(binding_of(&store, "kimi-code"), None);
        assert!(!read_config(&f, "kimi-code").contains("kaya-switch"));
        assert!(!read_config(&f, "kimi-code").contains("sk-old"));
        // 无绑定 → 无事可做(幂等)。
        assert!(
            !reconcile_dangling_binding("kimi-code", &f.home, &[], &mut store)
                .unwrap()
                .0
        );
    }

    /// 库文件能反序列化出条目(entries 键健康)—— store map 与 ModelLibrary
    /// 的 wire 形状一致,登记 / 收敛都只读写这个 map。
    /// §17.2:bindings 裸字符串(老 binding,via 待回填)与对象形状都合法。
    #[test]
    fn store_map_shape_matches_library_wire_format() {
        let mut store = Map::new();
        set_binding(&mut store, "kimi-code", "m_ab12cd34", None);
        let text = serde_json::to_string(&Value::Object(store.clone())).unwrap();
        assert!(
            text.contains(r#""bindings":{"kimi-code":"m_ab12cd34"}"#),
            "got: {text}"
        );
        // via_gateway 落定后写对象形状。
        set_binding(&mut store, "kimi-code", "m_ab12cd34", Some(false));
        let text = serde_json::to_string(&Value::Object(store.clone())).unwrap();
        assert!(
            text.contains(
                r#""bindings":{"kimi-code":{"entry_id":"m_ab12cd34","via_gateway":false}}"#
            ),
            "got: {text}"
        );
        let lib: ModelLibrary = serde_json::from_value(serde_json::json!({
            "version": 1,
            "entries": [],
            "bindings": {"kimi-code": "m_ab12cd34"},
        }))
        .unwrap();
        assert!(lib.entries.is_empty());
        // 对象形状同样能被 ModelLibrary wire 结构容忍(bindings 不是它的字段,
        // 未知顶层键忽略)。
        let lib: ModelLibrary = serde_json::from_value(serde_json::json!({
            "version": 1,
            "entries": [],
            "bindings": {"kimi-code": {"entry_id": "m_ab12cd34", "via_gateway": true}},
        }))
        .unwrap();
        assert!(lib.entries.is_empty());
    }

    // —— 网关期望形态(§14.1 / §15.2 / §16-E2)——

    /// 网关快照 fixture:enabled + 指定端口 + 给一组 agent 签发占位 token。
    /// `credential_ready` 缺省为空(= 同步期只对绑定 provider 做凭据判定);
    /// 需要全量候选跨 provider 展开的用例自行填入。
    fn gw_snapshot(port: u16, claude_direct: bool, agents: &[&str]) -> GatewaySnapshot {
        GatewaySnapshot {
            enabled: true,
            port,
            claude_direct,
            tokens: agents
                .iter()
                .map(|a| (a.to_string(), format!("kayagw_{a}_0123456789abcdef")))
                .collect(),
            credential_ready: Some(HashSet::new()),
        }
    }

    // —— 2026-10-19 全量目录 Task 12:opencode enabled_providers 版本前提 ——

    #[test]
    fn first_semver_scans_catalog_regex_shape() {
        assert_eq!(first_semver("1.18.32"), Some((1, 18, 32)));
        assert_eq!(first_semver("opencode version 2.1.0-beta"), Some((2, 1, 0)));
        assert_eq!(first_semver("build v10.20.30 (abc)"), Some((10, 20, 30)));
        // 与 catalog `(\d+\.\d+\.\d+)` version_regex 同口径:残缺组不匹配。
        assert_eq!(first_semver("1.2"), None);
        assert_eq!(first_semver("1.2.x"), None);
        assert_eq!(first_semver("no version here"), None);
        assert_eq!(first_semver(""), None);
    }

    #[test]
    fn opencode_version_gate_matches_threshold() {
        // 探不到(未装 / 超时 / 输出不可解析)= 「不可假定支持」→ 回退删除。
        assert!(!opencode_version_supports_enabled_providers(None));
        assert!(!opencode_version_supports_enabled_providers(Some(
            "garbage"
        )));
        // 阈值边界:1.18.0 起假定支持;更旧(含全部 0.x)→ 回退删除。
        assert!(opencode_version_supports_enabled_providers(Some("1.18.0")));
        assert!(opencode_version_supports_enabled_providers(Some("1.18.32")));
        assert!(opencode_version_supports_enabled_providers(Some("2.0.0")));
        assert!(!opencode_version_supports_enabled_providers(Some("1.17.9")));
        assert!(!opencode_version_supports_enabled_providers(Some("0.3.98")));
    }

    /// 2026-10-20(Minor-6):opencode 的**门路径 vs 删除式回退**由版本
    /// 探测决定 —— 用例必须钉住探测结果,否则「本机装没装 opencode /
    /// 什么版本」让同一条用例在开发机与 CI 上形态不同(门路径写
    /// `enabled_providers = ["kaya"]`;回退路径不写门、改为移除快照里的
    /// 其它 provider 块)。线程局部钉值,并行用例互不影响。
    #[test]
    fn opencode_gate_path_is_pinned_by_version_probe() {
        fn with_probe<T>(value: bool, f: impl FnOnce() -> T) -> T {
            OPENCODE_PROBE_OVERRIDE.with(|c| c.set(Some(value)));
            let out = f();
            OPENCODE_PROBE_OVERRIDE.with(|c| c.set(None));
            out
        }

        let mut f = fixture();
        let id = "p_0000c0c1";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let entries = vec![entry(
            id,
            None,
            Some(ep("https://ds.example/v1", "deepseek-v4")),
        )];
        let mut store = store_bound_via(&[("opencode", &entries[0], true)]);
        let opath = config_path(&f, "opencode");

        // 探测 = 支持 → 门路径:写 `enabled_providers = ["kaya"]`。
        with_probe(true, || {
            let (outcomes, _) = sync_agents(
                &f.home,
                &entries,
                &mut store,
                &mut f.keys,
                &GatewaySyncMode::Active(gw_snapshot(19737, false, &["opencode"])),
                None,
            );
            assert_eq!(action_of(&outcomes, "opencode"), SyncAction::Applied);
        });
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&opath).unwrap()).unwrap();
        assert_eq!(
            v["enabled_providers"],
            serde_json::json!(["kaya"]),
            "版本支持时写门: {v}"
        );

        // 探测 = 不支持 → 删除式回退:不写门(且不因门缺失反复重写)。
        let mut f2 = fixture();
        f2.keys.map.insert(api_key_name(id), "sk-real".into());
        let mut store2 = store_bound_via(&[("opencode", &entries[0], true)]);
        let opath2 = config_path(&f2, "opencode");
        with_probe(false, || {
            let (outcomes, _) = sync_agents(
                &f2.home,
                &entries,
                &mut store2,
                &mut f2.keys,
                &GatewaySyncMode::Active(gw_snapshot(19737, false, &["opencode"])),
                None,
            );
            assert_eq!(action_of(&outcomes, "opencode"), SyncAction::Applied);
        });
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&opath2).unwrap()).unwrap();
        assert!(
            v.get("enabled_providers").is_none(),
            "版本不支持时不写门(走删除式回退): {v}"
        );
    }

    #[test]
    fn takeover_entries_of_maps_opencode_provider_section() {
        // opencode 的删除集合来自快照 `provider` 节(对象键 = provider 名),
        // models 恒空(models 挂在各 provider 块内,无独立节)。
        let snap = kaya_core::agents::config_snapshot::ConfigSnapshot {
            last_applied_base_url: None,
            last_applied_values: std::collections::BTreeMap::new(),
            displaced_values: std::collections::BTreeMap::new(),
            pending_values: std::collections::BTreeMap::new(),
            version: 2,
            agent_id: "opencode".into(),
            taken_at_unix: 1_700_000_000,
            config_path: PathBuf::from("opencode.json"),
            snapshot_missing: false,
            generation: 1,
            keys: std::collections::BTreeMap::new(),
            sections: std::collections::BTreeMap::from([(
                "provider".into(),
                Some(serde_json::json!({
                    "openrouter": {"options": {}},
                    "old": {"options": {}}
                })),
            )]),
        };
        let entries = takeover_entries_of(&snap);
        assert_eq!(
            entries.providers,
            vec!["old".to_string(), "openrouter".to_string()]
        );
        assert!(entries.models.is_empty());
        // kimi 口径不变:providers / models 两节。
        let kimi = kaya_core::agents::config_snapshot::ConfigSnapshot {
            last_applied_base_url: None,
            agent_id: "kimi-code".into(),
            sections: std::collections::BTreeMap::from([
                ("providers".into(), Some(serde_json::json!({"old": {}}))),
                ("models".into(), Some(serde_json::json!({"old/main": {}}))),
            ]),
            ..snap.clone()
        };
        let entries = takeover_entries_of(&kimi);
        assert_eq!(entries.providers, vec!["old".to_string()]);
        assert_eq!(entries.models, vec!["old/main".to_string()]);
    }

    #[test]
    fn gateway_form_values() {
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let e = entry("p_aaaa0001", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        // 网关形态:loopback + 绑定模型别名(slug 形态,缺失回退 legacy /
        // provider id)+ 占位 token(真实 key 不落配置)。
        let args = match expected_form(
            "kimi-code",
            &e,
            only_model(&e),
            Some("sk-real".into()),
            false,
            Some(&gw),
            Some(true),
            projection_of(&e, "kimi-code"),
        )
        .unwrap()
        {
            ExpectedForm::Gateway(args) => args,
            ExpectedForm::Revoke => panic!("前提全满足必须是网关形态"),
        };
        assert_eq!(args.base_url, "http://127.0.0.1:19737");
        assert_eq!(args.model, "kaya/kimi-for-coding");
        assert_eq!(args.api_key, "kayagw_kimi-code_0123456789abcdef");
        assert!(!args.clear_api_key);
        // 2026-10-19(Task 9):新字段随网关形态填好(全量投影 / 绑定别名 /
        // 严格接管标志)—— 消费方是 Task 10-13 的 apply。
        assert_eq!(args.default_alias, "kaya/kimi-for-coding");
        assert!(args.replace_models);
        assert_eq!(args.catalog_models, projection_of(&e, "kimi-code"));
        assert_eq!(args.catalog_models.len(), 1);
        // Revoke(2026-10-14 严格边界):None 与 enabled=false 同义 ——
        // 直连期望态已消除,不再返回任何写配置的 args。
        for gw_off in [
            None,
            Some(&GatewaySnapshot {
                enabled: false,
                ..GatewaySnapshot::default()
            }),
        ] {
            let form = expected_form(
                "kimi-code",
                &e,
                only_model(&e),
                Some("sk-real".into()),
                false,
                gw_off,
                // via_gateway=true 也被 enabled=false / None 压制(Revoke)。
                Some(true),
                projection_of(&e, "kimi-code"),
            )
            .unwrap();
            assert!(
                matches!(form, ExpectedForm::Revoke),
                "网关未启用必须落 Revoke(不再有直连形态)"
            );
        }
        // 无 key → Revoke;via=None(未经回填的直通调用)与 Some(false) 同义。
        assert!(matches!(
            expected_form(
                "kimi-code",
                &e,
                only_model(&e),
                None,
                false,
                None,
                None,
                projection_of(&e, "kimi-code")
            )
            .unwrap(),
            ExpectedForm::Revoke
        ));
        assert!(matches!(
            expected_form(
                "kimi-code",
                &e,
                only_model(&e),
                Some("sk-real".into()),
                false,
                Some(&gw),
                None,
                projection_of(&e, "kimi-code")
            )
            .unwrap(),
            ExpectedForm::Revoke
        ));
        assert!(matches!(
            expected_form(
                "kimi-code",
                &e,
                only_model(&e),
                Some("sk-real".into()),
                false,
                Some(&gw),
                Some(false),
                projection_of(&e, "kimi-code")
            )
            .unwrap(),
            ExpectedForm::Revoke
        ));
        // token 缺失 → sentinel(防御分支:命令层装配快照时已对每个受支持
        // agent 惰性签发;真走到这里说明签发保证被破坏,必须大声失败而不是
        // 静默写一份无凭据配置)。注意必须带真实 key —— 2026-10-14 复审
        // Important-5 起,无 key 绑定落 Revoke,走不到这里。
        let gw_missing = gw_snapshot(19737, false, &[]);
        let err = expected_form(
            "kimi-code",
            &e,
            only_model(&e),
            Some("sk-real".into()),
            false,
            Some(&gw_missing),
            Some(true),
            projection_of(&e, "kimi-code"),
        )
        .err()
        .expect("missing token must be a sentinel error");
        assert_eq!(err, "gateway_token_missing:kimi-code");
    }

    /// slug 缺失(派生为空的 CJK 名 / 迁移继承的 None)回退
    /// `kaya/<legacy_entry_id>` 旧别名(全新 provider 再回退
    /// `kaya/<provider_id>`)—— provider_model_alias 的契约,网关形态
    /// 生成点同样遵守。
    #[test]
    fn gateway_form_alias_falls_back_to_entry_id_when_slug_missing() {
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        // 迁移来的 provider(m_ id 定格 legacy_entry_id)+ 模型 slug 缺失
        // → legacy 别名连续。
        let mut e = entry("m_aaaa0001", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        e.models[0].slug = None;
        let args = match expected_form(
            "kimi-code",
            &e,
            only_model(&e),
            Some("sk-real".into()),
            false,
            Some(&gw),
            Some(true),
            projection_of(&e, "kimi-code"),
        )
        .unwrap()
        {
            ExpectedForm::Gateway(args) => args,
            ExpectedForm::Revoke => panic!("前提全满足必须是网关形态"),
        };
        assert_eq!(args.model, "kaya/m_aaaa0001");
        // 全新 provider(无 legacy_entry_id)+ slug 缺失 → `kaya/<p_id>`。
        let mut fresh = entry("p_aaaa0001", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        fresh.models[0].slug = None;
        let args = match expected_form(
            "kimi-code",
            &fresh,
            only_model(&fresh),
            Some("sk-real".into()),
            false,
            Some(&gw),
            Some(true),
            projection_of(&fresh, "kimi-code"),
        )
        .unwrap()
        {
            ExpectedForm::Gateway(args) => args,
            ExpectedForm::Revoke => panic!("前提全满足必须是网关形态"),
        };
        assert_eq!(args.model, "kaya/p_aaaa0001");
    }

    /// 复审 Important-5(2026-10-14;严格边界改义):网关启用但绑定条目无
    /// key(OAuth 形态 claude-code 等)→ Revoke(不写占位 token —— 网关
    /// 没有 key 可注入,占位 api_key 只会顶掉 agent 自身的 OAuth 回落,
    /// 出站 Passthrough → 上游静默 401)。有 key 的对照仍走网关形态。
    #[test]
    fn gateway_form_requires_entry_key_else_revoke() {
        let gw = gw_snapshot(19737, false, &["claude-code", "kimi-code"]);
        let e_claude = entry("p_bbbb0002", Some(ep("https://a.example/v1", "am")), None);
        let e_kimi = entry("p_aaaa0001", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        assert!(matches!(
            expected_form(
                "claude-code",
                &e_claude,
                only_model(&e_claude),
                None,
                false,
                Some(&gw),
                Some(true),
                projection_of(&e_claude, "claude-code")
            )
            .unwrap(),
            ExpectedForm::Revoke
        ));
        // 空白 key 与 None 同义(与 has_api_key 口径一致)。
        assert!(matches!(
            expected_form(
                "claude-code",
                &e_claude,
                only_model(&e_claude),
                Some("  ".into()),
                false,
                Some(&gw),
                Some(true),
                projection_of(&e_claude, "claude-code")
            )
            .unwrap(),
            ExpectedForm::Revoke
        ));
        // 对照:有 key → 网关形态不变。
        let with_key = match expected_form(
            "kimi-code",
            &e_kimi,
            only_model(&e_kimi),
            Some("sk-real".into()),
            false,
            Some(&gw),
            Some(true),
            projection_of(&e_kimi, "kimi-code"),
        )
        .unwrap()
        {
            ExpectedForm::Gateway(args) => args,
            ExpectedForm::Revoke => panic!("有 key 必须是网关形态"),
        };
        assert_eq!(with_key.base_url, "http://127.0.0.1:19737");
        assert_eq!(with_key.api_key, "kayagw_kimi-code_0123456789abcdef");
        // warn 判定与期望态同源:无 key + 网关启用 + 已接入(via=true)→ true;
        // claude_direct 排除 / 无快照 / 有 key / 未接入(via=false|None)→ false。
        assert!(gateway_revoked_for_missing_key(
            "claude-code",
            Some(&gw),
            false,
            Some(true)
        ));
        assert!(!gateway_revoked_for_missing_key(
            "claude-code",
            Some(&gw),
            true,
            Some(true)
        ));
        assert!(!gateway_revoked_for_missing_key(
            "claude-code",
            None,
            false,
            Some(true)
        ));
        // §17.3:via_gateway != Some(true) 时 Revoke 是选定形态,不告警。
        assert!(!gateway_revoked_for_missing_key(
            "claude-code",
            Some(&gw),
            false,
            Some(false)
        ));
        assert!(!gateway_revoked_for_missing_key(
            "claude-code",
            Some(&gw),
            false,
            None
        ));
        let gw_cd = gw_snapshot(19737, true, &["claude-code"]);
        assert!(!gateway_revoked_for_missing_key(
            "claude-code",
            Some(&gw_cd),
            false,
            Some(true)
        ));
        assert!(gateway_revoked_for_missing_key(
            "kimi-code",
            Some(&gw_cd),
            false,
            Some(true)
        ));
    }

    // ── Task 6:oauth provider 的「可用凭据」期望态 ─────────────────────

    /// oauth provider + token 包存在(不要求未过期)→ 网关形态;api_key
    /// keychain 一次都不读;真实 access token 永不落 agent 配置(只有
    /// loopback / 别名 / 占位 token)。
    #[test]
    fn oauth_provider_with_token_converges_to_gateway_form() {
        let mut f = fixture();
        let mut p = entry("p_0a1b2c3d", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        p.auth_kind = Some("oauth".into());
        // oauth 需目录 preset(端点白名单按 preset 取目录端点集)。
        p.preset_id = Some("kimi-code-plan-cn".into());
        // 残留 api_key:oauth 路径不得读它(防「切到 oauth 后旧 key 仍生效」)。
        f.keys
            .map
            .insert(api_key_name("p_0a1b2c3d"), "sk-must-not-be-used".into());
        f.keys.oauth_tokens.insert("p_0a1b2c3d".to_string());
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let mut store = store_bound_via(&[("kimi-code", &p, true)]);
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&p),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw),
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        let text = read_config(&f, "kimi-code");
        assert!(text.contains("http://127.0.0.1:19737"), "{text}");
        assert!(
            text.contains("kayagw_kimi-code_0123456789abcdef"),
            "占位 token:{text}"
        );
        assert!(text.contains("kaya/kimi-for-coding"), "{text}");
        assert!(!text.contains("sk-must-not-be-used"), "{text}");
        assert_eq!(
            f.keys.get_calls(&api_key_name("p_0a1b2c3d")),
            0,
            "oauth provider 不得读 api_key"
        );
    }

    /// review Minor:token 包存在但 AuthRuntime 已标 expired(刷新被拒 /
    /// 二次 401)→ 与网关装配同口径按「无可用凭据」→ Revoke,让 agent 回落
    /// 自有配置而不是停在一条每请求 401 的 Passthrough 网关上。
    #[test]
    fn oauth_provider_with_expired_token_revokes() {
        let id = "p_0a1b2c7f";
        crate::provider_auth::auth_runtime().clear_expired(id);
        let mut f = fixture();
        let mut p = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        p.auth_kind = Some("oauth".into());
        p.preset_id = Some("kimi-code-plan-cn".into());
        f.keys.oauth_tokens.insert(id.to_string());
        // 盘上已有网关形态(登过、凭据后被上游拒绝)。
        apply(
            &f,
            "kimi-code",
            "http://127.0.0.1:19737",
            "kayagw_kimi-code_0123456789abcdef",
            "kaya/kimi-for-coding",
            false,
        );
        crate::provider_auth::auth_runtime().mark_expired(id);
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let mut store = store_bound_via(&[("kimi-code", &p, true)]);
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&p),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw),
            None,
        );
        crate::provider_auth::auth_runtime().clear_expired(id);
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unapplied);
        let outcome = outcomes.iter().find(|o| o.agent_id == "kimi-code").unwrap();
        assert!(
            outcome
                .warnings
                .iter()
                .any(|w| w == "gateway_no_key_revoked:kimi-code"),
            "{:?}",
            outcome.warnings
        );
        let text = read_config(&f, "kimi-code");
        assert!(!text.contains("127.0.0.1"), "必须撤除网关形态:{text}");
        assert!(!text.contains("kayagw_"), "占位 token 必须撤除:{text}");
    }

    /// oauth 无 token 包 → Revoke + `gateway_no_key_revoked:<agent>` warn
    /// (形态迁移那轮);配置里的 kaya 网关痕迹被撤除。
    #[test]
    fn oauth_provider_without_token_revokes_with_sentinel() {
        let mut f = fixture();
        let mut p = entry("p_0a1b2c3d", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        p.auth_kind = Some("oauth".into());
        p.preset_id = Some("kimi-code-plan-cn".into());
        // 先在盘上落一份网关形态配置(等价于登录过、后来 logout)。
        apply(
            &f,
            "kimi-code",
            "http://127.0.0.1:19737",
            "kayagw_kimi-code_0123456789abcdef",
            "kaya/kimi-for-coding",
            false,
        );
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let mut store = store_bound_via(&[("kimi-code", &p, true)]);
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&p),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw),
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unapplied);
        let outcome = outcomes.iter().find(|o| o.agent_id == "kimi-code").unwrap();
        assert!(
            outcome
                .warnings
                .iter()
                .any(|w| w == "gateway_no_key_revoked:kimi-code"),
            "{:?}",
            outcome.warnings
        );
        let text = read_config(&f, "kimi-code");
        assert!(!text.contains("127.0.0.1"), "网关端点必须撤除:{text}");
        assert!(!text.contains("kayagw_"), "占位 token 必须撤除:{text}");
    }

    /// 端点不在目录白名单(用户把 base_url 改到别的 host)时,即便 token 包
    /// 存在也不算「有凭据」→ Revoke。锁住 `credential_inputs` 的白名单判据
    /// (review round-4 M-2):删掉它这条用例会红,而不是让 agent 停在一条
    /// 真实 token 永远不会被发出的网关上。
    #[test]
    fn oauth_provider_with_off_allowlist_endpoint_revokes() {
        let id = "p_0a1b2cf1";
        crate::provider_auth::auth_runtime().clear_expired(id);
        let mut f = fixture();
        let mut p = entry(
            id,
            None,
            Some(ep("https://evil.example/coding", KIMI_MODEL)),
        );
        p.auth_kind = Some("oauth".into());
        p.preset_id = Some("kimi-code-plan-cn".into());
        f.keys.oauth_tokens.insert(id.to_string());
        apply(
            &f,
            "kimi-code",
            "http://127.0.0.1:19737",
            "kayagw_kimi-code_0123456789abcdef",
            "kaya/kimi-for-coding",
            false,
        );
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let mut store = store_bound_via(&[("kimi-code", &p, true)]);
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&p),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw),
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unapplied);
        let text = read_config(&f, "kimi-code");
        assert!(!text.contains("127.0.0.1"), "网关端点必须撤除:{text}");
    }

    /// review round-6 M-2:expired / 端点不合规的短路必须发生在**碰 keychain
    /// 之前** —— keychain 读故障不得把「已撤销 / 端点不合规」误判成 sync
    /// Failed(那会让 agent 停在中间态,而本应是确定的 Revoke)。
    #[test]
    fn oauth_gate_short_circuits_before_keychain_read() {
        let cases: [(&str, bool); 2] = [("p_0a1b2cf3", true), ("p_0a1b2cf4", false)];
        for (id, expired) in cases {
            let rt = crate::provider_auth::auth_runtime();
            rt.clear_expired(id);
            if expired {
                rt.mark_expired(id);
            }
            let mut f = fixture();
            f.keys.fail_get = true;
            let mut p = entry(
                id,
                None,
                Some(ep(
                    if expired {
                        KIMI_BASE
                    } else {
                        "https://evil.example/coding"
                    },
                    KIMI_MODEL,
                )),
            );
            p.auth_kind = Some("oauth".into());
            p.preset_id = Some("kimi-code-plan-cn".into());
            // 盘上先有网关形态(登过、随后凭据被撤 / 端点被改),才能观察到
            // Revoke 与 Failed 的区别;没有既有配置时两种都会是 Skipped。
            apply(
                &f,
                "kimi-code",
                "http://127.0.0.1:19737",
                "kayagw_kimi-code_0123456789abcdef",
                "kaya/kimi-for-coding",
                false,
            );
            let gw = gw_snapshot(19737, false, &["kimi-code"]);
            let mut store = store_bound_via(&[("kimi-code", &p, true)]);
            let (outcomes, _) = sync_agents(
                &f.home,
                std::slice::from_ref(&p),
                &mut store,
                &mut f.keys,
                &GatewaySyncMode::Active(gw),
                None,
            );
            rt.clear_expired(id);
            assert_eq!(
                action_of(&outcomes, "kimi-code"),
                SyncAction::Unapplied,
                "expired={expired}: 前置闸必须在 keychain 读之前短路"
            );
        }
    }

    /// 刷新成功但 keychain 持久化失败的降级态:新包只在 AuthRuntime 内存,
    /// keychain 查不到 —— 仍必须按「有凭据」保持网关形态(与网关装配 /
    /// `oauth_bundle_available` 同口径;review round-4 M-3)。
    #[test]
    fn oauth_provider_with_memory_only_bundle_converges_to_gateway_form() {
        let id = "p_0a1b2cf2";
        let rt = crate::provider_auth::auth_runtime();
        rt.clear_expired(id);
        rt.forget(id);
        rt.store_bundle(
            id,
            kaya_core::oauth::OAuthTokenBundle {
                access_token: "MEMORY-ACCESS".into(),
                refresh_token: "R".into(),
                expires_at: i64::MAX / 2,
                device_id: "11111111222233334444555555555555".into(),
                account_id: None,
            },
        );
        let mut f = fixture();
        let mut p = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        p.auth_kind = Some("oauth".into());
        p.preset_id = Some("kimi-code-plan-cn".into());
        // keychain 侧显式没有该包。
        f.keys.oauth_tokens.remove(id);
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let mut store = store_bound_via(&[("kimi-code", &p, true)]);
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&p),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw),
            None,
        );
        rt.forget(id);
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        let text = read_config(&f, "kimi-code");
        assert!(text.contains("127.0.0.1:19737"), "{text}");
    }

    /// oauth token 包的本地读失败 → 该 agent Failed(不静默当作未登录去
    /// Revoke —— keychain 故障不能触发形态迁移)。
    #[test]
    fn oauth_token_read_failure_fails_the_agent() {
        let mut f = fixture();
        let mut p = entry("p_0a1b2c3d", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        p.auth_kind = Some("oauth".into());
        p.preset_id = Some("kimi-code-plan-cn".into());
        f.keys.fail_get = true;
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let mut store = store_bound_via(&[("kimi-code", &p, true)]);
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&p),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw),
            None,
        );
        match &action_of(&outcomes, "kimi-code") {
            SyncAction::Failed(msg) => assert!(msg.contains("read credential"), "{msg}"),
            other => panic!("keychain 故障必须 Failed, got {other:?}"),
        }
    }

    /// 2026-10-27(OpenAI ChatGPT 订阅)补漏:ChatGPT 上游**强制**要求账号
    /// 身份头 `chatgpt-account-id` —— 缺账号身份的 provider **没有可用
    /// 凭据**:agent 期望态必须是 Revoke(撤除 kaya 托管痕迹),而不是写成
    /// 一条注定 401 的网关形态。
    #[test]
    fn chatgpt_without_account_id_has_no_usable_credential() {
        const ID: &str = "p_0a1b2d01";
        let runtime = crate::provider_auth::auth_runtime();
        runtime.forget(ID);
        let mut f = fixture();
        let mut p = entry(
            ID,
            None,
            Some(ep("https://chatgpt.com/backend-api/codex", "gpt-6-astra")),
        );
        p.auth_kind = Some("oauth".into());
        p.preset_id = Some("openai-chatgpt".into());
        // keychain 里有 token,但**没有账号身份**。
        f.keys.oauth_tokens.insert(ID.to_string());
        f.keys.oauth_credentials.insert(
            ID.to_string(),
            OAuthCredential {
                token: "ACCESS".into(),
                account_id: None,
            },
        );

        let (real_key, present) = credential_inputs(&p, &f.keys).expect("凭据读取必须成功");
        assert!(real_key.is_none(), "oauth 路径不读 api_key");
        assert!(!present, "ChatGPT 缺账号身份 = 无凭据(不得判 present)");

        // 期望态:Revoke(不是网关形态)。
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        assert!(matches!(
            expected_form(
                "kimi-code",
                &p,
                only_model(&p),
                None,
                present,
                Some(&gw),
                Some(true),
                projection_of(&p, "kimi-code"),
            )
            .unwrap(),
            ExpectedForm::Revoke
        ));
    }

    /// 2026-10-27:账号身份齐备时,ChatGPT provider 照旧算「有凭据」→
    /// 期望态是网关形态(不得被上条过度收紧)。
    #[test]
    fn chatgpt_with_account_id_keeps_gateway_form() {
        const ID: &str = "p_0a1b2d02";
        crate::provider_auth::auth_runtime().forget(ID);
        let mut f = fixture();
        let mut p = entry(
            ID,
            None,
            Some(ep("https://chatgpt.com/backend-api/codex", "gpt-6-astra")),
        );
        p.auth_kind = Some("oauth".into());
        p.preset_id = Some("openai-chatgpt".into());
        f.keys.oauth_tokens.insert(ID.to_string());
        f.keys.oauth_credentials.insert(
            ID.to_string(),
            OAuthCredential {
                token: "ACCESS".into(),
                account_id: Some("acct-1".into()),
            },
        );

        let (_, present) = credential_inputs(&p, &f.keys).expect("凭据读取必须成功");
        assert!(present, "账号身份齐备 = 有凭据");

        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let args = match expected_form(
            "kimi-code",
            &p,
            only_model(&p),
            None,
            present,
            Some(&gw),
            Some(true),
            projection_of(&p, "kimi-code"),
        )
        .unwrap()
        {
            ExpectedForm::Gateway(args) => args,
            ExpectedForm::Revoke => panic!("账号身份齐备必须是网关形态"),
        };
        assert_eq!(args.base_url, "http://127.0.0.1:19737");
    }

    /// 2026-10-27:内存缓存路径(登录成功 / 刷新成功后的包)同样要求账号
    /// 身份 —— 否则「刚登录、但包是旧形状」会把 agent 钉在网关上。
    #[test]
    fn chatgpt_cached_bundle_without_account_id_has_no_usable_credential() {
        const ID: &str = "p_0a1b2d03";
        let runtime = crate::provider_auth::auth_runtime();
        runtime.forget(ID);
        runtime.clear_expired(ID);
        let mut f = fixture();
        let mut p = entry(
            ID,
            None,
            Some(ep("https://chatgpt.com/backend-api/codex", "gpt-6-astra")),
        );
        p.auth_kind = Some("oauth".into());
        p.preset_id = Some("openai-chatgpt".into());
        // keychain 兜底路径也给一份「无账号身份」的包(证明判据来自缓存包
        // 本身,而不是 keychain)。
        f.keys.oauth_tokens.insert(ID.to_string());
        f.keys.oauth_credentials.insert(
            ID.to_string(),
            OAuthCredential {
                token: "ACCESS".into(),
                account_id: None,
            },
        );
        runtime.store_bundle(
            ID,
            OAuthTokenBundle {
                access_token: "CACHED".into(),
                refresh_token: "REFRESH".into(),
                expires_at: chrono::Utc::now().timestamp() + 3600,
                device_id: "dev-1".into(),
                account_id: None,
            },
        );

        let (_, present) = credential_inputs(&p, &f.keys).expect("凭据读取必须成功");
        assert!(!present, "缓存包缺账号身份 = 无凭据");

        // 缓存包带账号身份 → 有凭据。
        runtime.store_bundle(
            ID,
            OAuthTokenBundle {
                access_token: "CACHED".into(),
                refresh_token: "REFRESH".into(),
                expires_at: chrono::Utc::now().timestamp() + 3600,
                device_id: "dev-1".into(),
                account_id: Some("acct-1".into()),
            },
        );
        let (_, present) = credential_inputs(&p, &f.keys).expect("凭据读取必须成功");
        assert!(present, "缓存包带账号身份 = 有凭据");
        runtime.forget(ID);
    }

    /// 2026-10-27:Kimi(device flow)**没有**账号身份概念 —— 判据只认
    /// ChatGPT 的显式上游形态,Kimi 的 token 非空仍算「有凭据」。
    #[test]
    fn kimi_oauth_without_account_id_is_unaffected() {
        const ID: &str = "p_0a1b2d04";
        crate::provider_auth::auth_runtime().forget(ID);
        let mut f = fixture();
        let mut p = entry(ID, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        p.auth_kind = Some("oauth".into());
        p.preset_id = Some("kimi-code-plan-cn".into());
        f.keys.oauth_tokens.insert(ID.to_string());
        // keychain 里没有账号身份字段(Kimi 包本就没有)。
        f.keys.oauth_credentials.insert(
            ID.to_string(),
            OAuthCredential {
                token: "ACCESS".into(),
                account_id: None,
            },
        );

        let (_, present) = credential_inputs(&p, &f.keys).expect("凭据读取必须成功");
        assert!(present, "Kimi 不受账号身份判据影响");
    }

    /// §16-E2(2026-10-14 严格边界改义):claude_direct 开 → claude-code
    /// 不由 kaya 托管(排除),期望态 = Revoke(不再是写直连);同快照下
    /// 其它 agent 仍走网关形态。
    #[test]
    fn claude_direct_excludes_claude_code_to_revoke() {
        let gw = gw_snapshot(19737, true, &["claude-code", "kimi-code"]);
        let e_claude = entry("p_bbbb0002", Some(ep("https://a.example/v1", "am")), None);
        let e_kimi = entry("p_aaaa0001", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        assert!(matches!(
            expected_form(
                "claude-code",
                &e_claude,
                only_model(&e_claude),
                Some("sk-c".into()),
                false,
                Some(&gw),
                Some(true),
                projection_of(&e_claude, "claude-code")
            )
            .unwrap(),
            ExpectedForm::Revoke
        ));
        let kimi = match expected_form(
            "kimi-code",
            &e_kimi,
            only_model(&e_kimi),
            // 2026-10-14 复审 Important-5:网关形态要求 provider 有真实 key,
            // 这里补 key 保住「同快照下其它 agent 仍走网关形态」的对照语义。
            Some("sk-k".into()),
            false,
            Some(&gw),
            Some(true),
            projection_of(&e_kimi, "kimi-code"),
        )
        .unwrap()
        {
            ExpectedForm::Gateway(args) => args,
            ExpectedForm::Revoke => panic!("kimi-code 必须是网关形态"),
        };
        assert_eq!(kimi.base_url, "http://127.0.0.1:19737");
        assert_eq!(kimi.model, "kaya/kimi-for-coding");
    }

    /// §15.2 adoption 自愈:网关形态配置(loopback + kaya/<slug> 别名 + 占位
    /// token)经 match_config 按别名认领条目,绑定丢失后可重建;条目已删 →
    /// NoMatch;key 被手改成真实 key → 不算网关形态(端点比对自然不中)。
    #[test]
    fn match_config_reconstructs_binding_in_gateway_form() {
        let f = fixture();
        // legacy `kaya/<m_id>` 别名:provider 带 legacy_entry_id(迁移来的
        // 形状),新绑定落盘写 provider_id(p_ 形状)。
        let mut e = entry("p_aaaa0001", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        e.legacy_entry_id = Some("m_aaaa0001".into());
        apply(
            &f,
            "kimi-code",
            "http://127.0.0.1:19737",
            "kayagw_kimi-code_0123456789abcdef",
            "kaya/m_aaaa0001",
            false,
        );
        let st = status(&f, "kimi-code");
        assert_eq!(st.form.as_deref(), Some("gateway"));
        let key = current_plaintext_api_key("kimi-code", &agent_home(&f, "kimi-code"));
        match match_config(
            "kimi-code",
            &st,
            std::slice::from_ref(&e),
            key.as_deref(),
            &f.keys,
        ) {
            CfgMatch::Unique(p, m) => {
                assert_eq!(p.id, "p_aaaa0001");
                assert_eq!(m.id, KIMI_MODEL);
            }
            _ => panic!("gateway form must match by alias"),
        }
        // 端到端:adopt 据此重建绑定(绑定丢失的自愈路径,与直连形态对等)。
        // §17.2:认领回的是网关形态配置 → via_gateway = Some(true)(配置本来
        // 就在走网关,保参与者语义;缺省 false 会把在走的 agent 静默切回直连)。
        let mut store = Map::new();
        let (_, changed) = adopt_all(&f, std::slice::from_ref(&e), &mut store);
        assert!(changed);
        assert_eq!(
            binding_of(&store, "kimi-code").as_deref(),
            Some("p_aaaa0001")
        );
        assert_eq!(
            bindings_detail_of(&store)
                .get("kimi-code")
                .and_then(|b| b.model_id.as_deref()),
            Some(KIMI_MODEL),
            "认领写新形状绑定(provider + model)"
        );
        assert_eq!(
            bindings_detail_of(&store)
                .get("kimi-code")
                .and_then(|b| b.via_gateway),
            Some(true)
        );
        // 别名指向的条目已删 → NoMatch(残迹 warn-only 的输入)。
        assert!(matches!(
            match_config("kimi-code", &st, &[], key.as_deref(), &f.keys),
            CfgMatch::NoMatch
        ));
        // key 被手改成真实 key → 不是网关形态;loopback 不属于任何条目 → NoMatch。
        apply(
            &f,
            "kimi-code",
            "http://127.0.0.1:19737",
            "sk-real",
            "kaya/m_aaaa0001",
            false,
        );
        let st = status(&f, "kimi-code");
        let key = current_plaintext_api_key("kimi-code", &agent_home(&f, "kimi-code"));
        assert!(matches!(
            match_config("kimi-code", &st, &[e], key.as_deref(), &f.keys),
            CfgMatch::NoMatch
        ));
    }

    /// §15.2 adoption 自愈的 slug 形态(2026-10-15 Phase B Task 5):配置写
    /// slug 别名(`kaya/<slug>`)+ loopback + 占位 token → match_config 仍按
    /// 别名认领条目(T3 起 sync 新写的就是这种形态);legacy entry_id 形态由
    /// `match_config_reconstructs_binding_in_gateway_form` 覆盖。slug 多命中
    /// (跨族同名共存)→ fail-closed NoMatch,不误认领。
    #[test]
    fn adoption_recognizes_slug_alias() {
        let f = fixture();
        let e = entry("p_aaaa0001", None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let slug_alias = format!("kaya/{}", e.models[0].slug.as_deref().unwrap());
        apply(
            &f,
            "kimi-code",
            "http://127.0.0.1:19737",
            "kayagw_kimi-code_0123456789abcdef",
            &slug_alias,
            false,
        );
        let st = status(&f, "kimi-code");
        assert_eq!(st.form.as_deref(), Some("gateway"));
        let key = current_plaintext_api_key("kimi-code", &agent_home(&f, "kimi-code"));
        match match_config(
            "kimi-code",
            &st,
            std::slice::from_ref(&e),
            key.as_deref(),
            &f.keys,
        ) {
            CfgMatch::Unique(p, m) => {
                assert_eq!(p.id, "p_aaaa0001");
                assert_eq!(m.id, KIMI_MODEL);
            }
            _ => panic!("slug 形态的网关配置必须按别名认领"),
        }
        // 端到端:adopt 据此重建绑定,via_gateway = Some(true)(与 legacy
        // 形态同口径,§17.2)。
        let mut store = Map::new();
        let (_, changed) = adopt_all(&f, std::slice::from_ref(&e), &mut store);
        assert!(changed);
        assert_eq!(
            binding_of(&store, "kimi-code").as_deref(),
            Some("p_aaaa0001")
        );
        assert_eq!(
            bindings_detail_of(&store)
                .get("kimi-code")
                .and_then(|b| b.via_gateway),
            Some(true)
        );
        // slug 歧义(另一 provider 撞名同 slug)→ NoMatch,认错比不认更糟。
        let mut e2 = entry(
            "p_bbbb0002",
            None,
            Some(ep("https://other.example/v1", "m2")),
        );
        e2.models[0].slug = e.models[0].slug.clone();
        assert!(matches!(
            match_config("kimi-code", &st, &[e.clone(), e2], key.as_deref(), &f.keys),
            CfgMatch::NoMatch
        ));
        // slug 指向的条目已删(库里无此 slug)→ NoMatch(残迹 warn-only)。
        assert!(matches!(
            match_config("kimi-code", &st, &[], key.as_deref(), &f.keys),
            CfgMatch::NoMatch
        ));
    }

    /// legacy 直连 → 网关形态迁移幂等:盘上的 legacy kaya 直连配置(标记 +
    /// 端点值与条目一致)在网关期望态下判 Managed **静默迁网关**(不算外部
    /// 改动)→ Applied(网关形态)→ Unchanged(零写盘)。真实 key 不得出现
    /// 在网关形态配置里(§7.1;2026-10-14 严格边界:迁移完成后再也没有任何
    /// 直连形态的期望态)。
    #[test]
    fn sync_migrates_direct_to_gateway_form_idempotently() {
        let mut f = fixture();
        let id = "p_aaaa0001";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let e = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = store_bound_via(&[("kimi-code", &e, true)]);
        // 严格边界前的存量现场:kaya 写的直连配置(真实 base_url + 真实 key)。
        apply(&f, "kimi-code", KIMI_BASE, "sk-real", KIMI_MODEL, false);

        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        let s = status(&f, "kimi-code");
        assert_eq!(s.base_url.as_deref(), Some("http://127.0.0.1:19737"));
        assert_eq!(s.model.as_deref(), Some("kaya/kimi-for-coding"));
        assert_eq!(s.form.as_deref(), Some("gateway"));
        assert_eq!(
            file_key(&f, "kimi-code").as_deref(),
            Some("kayagw_kimi-code_0123456789abcdef")
        );
        let text = read_config(&f, "kimi-code");
        assert!(!text.contains("sk-real"), "真实 key 不进网关形态配置");
        assert!(!text.contains(KIMI_BASE), "真实 base_url 不进网关形态配置");

        // 第二次:已全同 → Unchanged 且零写盘(删掉 .bak 后不得重建)。
        let bak = backup_path(&f, "kimi-code");
        assert!(bak.exists());
        std::fs::remove_file(&bak).unwrap();
        let before = read_config(&f, "kimi-code");
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unchanged);
        assert_eq!(read_config(&f, "kimi-code"), before);
        assert!(!bak.exists(), "Unchanged 不得写盘");
    }

    /// 网关关停(快照 None)→ Revoke(2026-10-14 严格边界:Disabled 语义
    /// 从「写回直连」变为「撤除 kaya 托管配置」):kaya 托管的网关形态配置
    /// 被 un-apply 撤除(Unapplied),绑定与 via_gateway 不动;此后 kaya
    /// 痕迹全无 → Skipped(不把配置加回去)。
    #[test]
    fn sync_revokes_when_gateway_off() {
        let mut f = fixture();
        let id = "p_aaaa0001";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let e = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = store_bound_via(&[("kimi-code", &e, true)]);
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        assert_eq!(status(&f, "kimi-code").form.as_deref(), Some("gateway"));

        let (outcomes, _changed) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unapplied);
        assert_binding_intact(&store, "kimi-code", id, Some(true));
        assert_eq!(
            bindings_detail_of(&store)
                .get("kimi-code")
                .and_then(|b| b.via_gateway),
            Some(true),
            "via_gateway 保持(重新启用网关即接回)"
        );
        let text = read_config(&f, "kimi-code");
        assert!(!text.contains("kaya-switch"), "kaya 痕迹必须移除: {text}");
        assert!(!text.contains("127.0.0.1"), "{text}");
        assert_eq!(status(&f, "kimi-code").base_url, None);
        // 再 sync:kaya 痕迹全无 → Skipped(零写盘,不加回配置)。
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Skipped);
        assert!(
            !config_path(&f, "kimi-code").exists()
                || !read_config(&f, "kimi-code").contains("kaya-switch")
        );
    }

    /// 复审 Important-5(2026-10-14;严格边界改义)sync 级锁定:Active 网关、
    /// 已接入(via=true)但绑定条目无 key → Revoke:撤除 kaya 托管配置,
    /// 撤除发生的那轮携带 `gateway_no_key_revoked` warn;条目补 key 后经
    /// 显式接入(force)收敛进网关形态(往返成立)。
    #[test]
    fn sync_revokes_with_warn_when_entry_has_no_key() {
        let mut f = fixture();
        let id = "p_aaaa0001";
        let e = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = store_bound_via(&[("kimi-code", &e, true)]);
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        // 存量现场:此前有 key 时写出的网关形态配置(key 随后被清)。
        apply(
            &f,
            "kimi-code",
            "http://127.0.0.1:19737",
            "kayagw_kimi-code_0123456789abcdef",
            "kaya/kimi-for-coding",
            false,
        );
        let (outcomes, _changed) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unapplied);
        assert_binding_intact(&store, "kimi-code", id, Some(true));
        assert!(
            outcomes
                .iter()
                .find(|o| o.agent_id == "kimi-code")
                .unwrap()
                .warnings
                .iter()
                .any(|w| w == "gateway_no_key_revoked:kimi-code"),
            "无 key 撤除必须留 warn: {outcomes:?}"
        );
        let text = read_config(&f, "kimi-code");
        assert!(!text.contains("kaya-switch"), "kaya 痕迹必须移除: {text}");
        // warn 纪律(沿用 agent-52 复审 Minor-1 口径):第二轮 kaya 痕迹全无
        // → Skipped,不重复上冒同一条 warn —— 长期无 key 的绑定不能在每次
        // library op / boot reconcile / toggle sync 都追加 app_log。
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        let o = outcomes.iter().find(|o| o.agent_id == "kimi-code").unwrap();
        assert_eq!(o.action, SyncAction::Skipped);
        assert!(
            o.warnings.is_empty(),
            "非形态迁移轮不得重复携带 no-key warn: {outcomes:?}"
        );
        // 条目补上 key → 显式接入(force,面板「重新接入」同路径)收敛进
        // 网关形态(撤除后无标记,非 force 会判主动取消 —— 见
        // sync_revokes_when_marker_fully_removed)。
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        assert_eq!(status(&f, "kimi-code").form.as_deref(), Some("gateway"));
        // 2026-10-15 快照接线:这轮是重新接管,会落快照并携带
        // `agent_config_snapshot_taken` sentinel —— 精确钉死 warnings 形状:
        // 只有这一条快照 sentinel,no-key warn 不再重复。
        assert_eq!(
            outcomes
                .iter()
                .find(|o| o.agent_id == "kimi-code")
                .unwrap()
                .warnings,
            vec!["agent_config_snapshot_taken:kimi-code".to_string()],
            "有 key 后不再有 no-key warn,只带快照 sentinel: {outcomes:?}"
        );
    }

    // —— §17.3 / §17.4 per-agent 开关 + 漂移三态裁决(2026-10-14)——

    /// §17.4 Skipped 落点:绑定在但 kaya 痕迹完全不在(无标记、无端点值、
    /// 无凭据)且非 force → Skipped 零写盘(**不把 kaya 配置加回去**);
    /// force(Bind / 重新接入)→ 照常写期望形态。
    #[test]
    fn sync_skips_when_kaya_traces_absent_without_force() {
        let mut f = fixture();
        let id = "p_aaaa0001";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let e = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = store_bound_via(&[("kimi-code", &e, false)]);
        let (outcomes, changed) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Skipped);
        assert!(!changed);
        assert!(
            !config_path(&f, "kimi-code").exists(),
            "零写盘(文件都不创建)"
        );
        assert_eq!(binding_of(&store, "kimi-code").as_deref(), Some(id));

        // force(显式用户动作)→ 按期望形态收敛;2026-10-14 严格边界:
        // Disabled 下期望态 = Revoke,无可撤除对象 → Unchanged 零写盘
        // (绝不像旧语义那样写出直连配置)。
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Disabled,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unchanged);
        assert!(
            !config_path(&f, "kimi-code").exists(),
            "Revoke 下 force 也不写任何配置"
        );
    }

    /// §17.4 冲突待裁决:via=true + 网关 Active + 标记还在但值被外部改动
    /// (占位 token 被换成真 key / model 别名被改)→ Conflict:配置逐字不变、
    /// 无 .bak、绑定不动、via_gateway 不动,只留 `drift_conflict:<agent>` 警告。
    /// 重复 sync 是稳定的(仍 Conflict,不会互搏刷写)。
    #[test]
    fn sync_conflict_when_gateway_form_values_externally_modified() {
        let mut f = fixture();
        let id = "p_aaaa0001";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let e = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = store_bound_via(&[("kimi-code", &e, true)]);
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        assert_eq!(status(&f, "kimi-code").form.as_deref(), Some("gateway"));
        let bak = backup_path(&f, "kimi-code");
        let _ = std::fs::remove_file(&bak);

        // 外部改动:占位 token 被换成真实 key(model 别名还在,标记还在)。
        // 直接写文件模拟外部编辑 —— 不能用 apply(它自带 .bak,会污染后面
        // 「冲突零写盘」的断言)。
        let tampered =
            read_config(&f, "kimi-code").replace("kayagw_kimi-code_0123456789abcdef", "sk-real");
        std::fs::write(config_path(&f, "kimi-code"), &tampered).unwrap();
        let (outcomes, changed) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Conflict);
        assert!(!changed, "冲突不写库(绑定与 via_gateway 都不动)");
        assert_eq!(
            binding_of(&store, "kimi-code").as_deref(),
            Some(id),
            "绑定保留"
        );
        assert_eq!(read_config(&f, "kimi-code"), tampered, "不覆盖、不改回");
        assert!(!bak.exists(), "零写盘(无 .bak)");
        let o = outcomes.iter().find(|o| o.agent_id == "kimi-code").unwrap();
        assert!(
            o.warnings.iter().any(|w| w == "drift_conflict:kimi-code"),
            "冲突必须留 drift_conflict 警告: {outcomes:?}"
        );
        // 稳定:再跑一轮仍 Conflict,不写盘。
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Conflict);
        assert_eq!(read_config(&f, "kimi-code"), tampered);
        assert!(!bak.exists());
        // 迁移闸(review R1 Important-1,计划 T2 明文验收):冲突是稳定态,
        // 第二轮(及存续期间每轮)不再携带 drift_conflict 警告。
        assert!(
            outcomes
                .iter()
                .find(|o| o.agent_id == "kimi-code")
                .unwrap()
                .warnings
                .is_empty(),
            "冲突存续期间不得重复携带 drift_conflict: {outcomes:?}"
        );
        // §17.5:只读徽标复算与写路径同口径 —— 冲突态亮徽标;收敛前(值全同)
        // 与 via=false 时不亮。
        let binding = bindings_detail_of(&store)
            .get("kimi-code")
            .cloned()
            .unwrap();
        assert!(is_drift_conflict(
            "kimi-code",
            &f.home,
            &binding,
            std::slice::from_ref(&e),
            &mut f.keys,
            Some(&gw),
        ));
        let mut off = binding.clone();
        off.via_gateway = Some(false);
        assert!(!is_drift_conflict(
            "kimi-code",
            &f.home,
            &off,
            std::slice::from_ref(&e),
            &mut f.keys,
            Some(&gw),
        ));
    }

    /// §17.4 冲突的 claude 形态:删掉 env 托管键但 modelPicker 的 kaya 行
    /// 还在(标记残缺 / 部分移除)→ 安全侧按冲突,不判主动取消。
    #[test]
    fn sync_conflict_when_claude_marker_partially_removed() {
        let mut f = fixture();
        let id = "p_cc00a001";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let e = entry(
            id,
            Some(ep(
                "https://anthropic-proxy.example/v1",
                "claude-sonnet-4-5",
            )),
            None,
        );
        let mut store = store_bound_via(&[("claude-code", &e, true)]);
        let gw = gw_snapshot(19737, false, &["claude-code"]);
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "claude-code",
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Applied);
        assert_eq!(status(&f, "claude-code").form.as_deref(), Some("gateway"));

        // 部分移除:删掉 env 里的托管凭据,modelPicker 的 kaya 行保留。
        let path = config_path(&f, "claude-code");
        let mut obj: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        obj["env"]
            .as_object_mut()
            .unwrap()
            .remove("ANTHROPIC_AUTH_TOKEN");
        std::fs::write(&path, serde_json::to_string(&obj).unwrap()).unwrap();

        let (outcomes, changed) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Conflict);
        assert!(!changed);
        assert!(outcomes
            .iter()
            .find(|o| o.agent_id == "claude-code")
            .unwrap()
            .warnings
            .iter()
            .any(|w| w == "drift_conflict:claude-code"));
    }

    /// §17.4 kaya 内部漂移:配置仍是网关形态形状(loopback + 别名 + 占位
    /// token)但端口是旧的(顺延变更)→ 静默收敛(Applied),不判冲突。
    #[test]
    fn sync_internal_gateway_drift_applies_silently() {
        let mut f = fixture();
        let id = "p_aaaa0001";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let e = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = store_bound_via(&[("kimi-code", &e, true)]);
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);

        // 端口顺延:快照换端口,配置里的旧端口是 kaya 自己写的 → 静默迁移。
        let gw2 = gw_snapshot(19800, false, &["kimi-code"]);
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw2),
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        assert_eq!(
            status(&f, "kimi-code").base_url.as_deref(),
            Some("http://127.0.0.1:19800")
        );
    }

    /// §17.4 主动取消:via=true + 网关 Active,kaya 标记与托管值被**完整
    /// 移除**(这里删除整个配置文件)→ 配置零写盘,via_gateway 落 false
    /// (bindings 变更上冒),警告带 `gateway_via_revoked:<agent>`;此后 sync
    /// 落 Skipped,不再碰它。
    #[test]
    fn sync_revokes_when_marker_fully_removed() {
        let mut f = fixture();
        let id = "p_aaaa0001";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let e = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = store_bound_via(&[("kimi-code", &e, true)]);
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        assert_eq!(status(&f, "kimi-code").form.as_deref(), Some("gateway"));

        // 用户主动取消:整个删掉 kaya 写的配置文件。
        std::fs::remove_file(config_path(&f, "kimi-code")).unwrap();
        let (outcomes, changed) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unchanged);
        assert!(changed, "via_gateway 落 false 是 bindings 变更");
        assert_eq!(
            bindings_detail_of(&store)
                .get("kimi-code")
                .and_then(|b| b.via_gateway),
            Some(false),
            "主动取消必须落 via_gateway=false"
        );
        let o = outcomes.iter().find(|o| o.agent_id == "kimi-code").unwrap();
        assert!(
            o.warnings
                .iter()
                .any(|w| w == "gateway_via_revoked:kimi-code"),
            "取消必须留 gateway_via_revoked 记录: {outcomes:?}"
        );
        assert!(
            !config_path(&f, "kimi-code").exists(),
            "配置零写盘(不重写、不重建)"
        );
        // §17.5:取消不是冲突 —— 徽标不亮(用户自己删的,不告警)。
        // (绑定刚被裁决落 via=false;另构造 via=true + managed=true 的
        // 取消前形状复算,同样不亮 —— 取消/撤除都不是冲突。)
        let mut pre = bindings_detail_of(&store)
            .get("kimi-code")
            .cloned()
            .unwrap();
        pre.via_gateway = Some(true);
        pre.kaya_managed = Some(true);
        assert!(!is_drift_conflict(
            "kimi-code",
            &f.home,
            &pre,
            std::slice::from_ref(&e),
            &mut f.keys,
            Some(&gw),
        ));

        // 此后 sync 不再碰它(via=false + 无标记无值 → Skipped)。
        let (outcomes, changed) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Skipped);
        assert!(!changed);
        assert!(!config_path(&f, "kimi-code").exists());

        // 显式「重新接入」= 开关置回 true + force(显式用户动作,§17.3;
        // T3 的面板命令在同一条编排里做这两件事)→ 回网关形态,往返成立。
        assert!(set_via_gateway(&mut store, "kimi-code", true));
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        assert_eq!(status(&f, "kimi-code").form.as_deref(), Some("gateway"));
    }

    /// review R1 Important-2(Revoked 收窄回 spec §17.4 钉死口径):用户删掉
    /// kaya 托管块**并配回自己供应商**(端点 / model / key 都在)→ 同样是
    /// 主动取消:via_gateway 落 false、配置零写盘(用户自建的一个字不动)、
    /// 记 `gateway_via_revoked:<agent>`。「标记残缺落冲突」语义不变:
    /// 标记还在就永远到不了 Revoked(见 sync_conflict_when_* 用例)。
    #[test]
    fn sync_revokes_when_marker_removed_and_own_provider_configured() {
        let mut f = fixture();
        let id = "p_aaaa0001";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let e = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = store_bound_via(&[("kimi-code", &e, true)]);
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        assert_eq!(status(&f, "kimi-code").form.as_deref(), Some("gateway"));

        // 用户主动取消的典型形态:删掉 kaya-switch provider 块,写回自己的
        // 供应商(base_url / model / key 齐全,标记不在)。
        let path = config_path(&f, "kimi-code");
        std::fs::write(
            &path,
            "default_model = \"mine/main\"\n\n[providers.\"mine\"]\ntype = \"openai\"\n\
             base_url = \"https://my-own.example/v1\"\napi_key = \"sk-mine-own\"\n\n\
             [models.\"mine/main\"]\nprovider = \"mine\"\nmodel = \"my-model\"\n",
        )
        .unwrap();
        let own = read_config(&f, "kimi-code");
        let bak = backup_path(&f, "kimi-code");
        let _ = std::fs::remove_file(&bak);

        let (outcomes, changed) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unchanged);
        assert!(changed, "via_gateway 落 false 是 bindings 变更");
        assert_eq!(
            bindings_detail_of(&store)
                .get("kimi-code")
                .and_then(|b| b.via_gateway),
            Some(false)
        );
        assert!(
            outcomes
                .iter()
                .find(|o| o.agent_id == "kimi-code")
                .unwrap()
                .warnings
                .iter()
                .any(|w| w == "gateway_via_revoked:kimi-code"),
            "取消必须留 gateway_via_revoked 记录: {outcomes:?}"
        );
        assert_eq!(read_config(&f, "kimi-code"), own, "用户自建配置零写盘");
        assert!(!bak.exists(), "无 .bak");
        // 徽标不亮(取消不是冲突)。
        let mut pre = bindings_detail_of(&store)
            .get("kimi-code")
            .cloned()
            .unwrap();
        pre.via_gateway = Some(true);
        pre.kaya_managed = Some(true);
        assert!(!is_drift_conflict(
            "kimi-code",
            &f.home,
            &pre,
            std::slice::from_ref(&e),
            &mut f.keys,
            Some(&gw),
        ));
    }

    /// 2026-10-15 发版 review round-3(严重回归):kaya 自己的撤除(停网关
    /// / 退出写回)不得被误判成「用户主动取消」。Disabled 撤除后盘上同样
    /// 「无标记」,靠 `Binding::kaya_managed` 落 false 区分;下一次 Active
    /// sync 必须把 agent 接回网关形态、via_gateway 保持 true —— 旧逻辑把
    /// 无标记一律判 Revoked,关开往返后 via 被打成 false、agent 静默断连。
    #[test]
    fn sync_rejoins_after_gateway_stop_start_cycle() {
        let mut f = fixture();
        let id = "p_aaaa0002";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let e = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = store_bound_via(&[("kimi-code", &e, true)]);
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        assert_eq!(
            bindings_detail_of(&store)
                .get("kimi-code")
                .and_then(|b| b.kaya_managed),
            Some(true),
            "apply 成功 → 托管标志置 true"
        );

        // 停网关:Disabled = Revoke,kaya 撤除托管配置 + 标志落 false
        // (via 不动 —— 撤除不是取消)。
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unapplied);
        assert_eq!(status(&f, "kimi-code").base_url, None, "kaya 痕迹已撤除");
        assert_eq!(
            bindings_detail_of(&store)
                .get("kimi-code")
                .and_then(|b| b.kaya_managed),
            Some(false),
            "kaya 撤除 → 托管标志落 false"
        );

        // 再开网关:无标记但 kaya_managed == false → Managed 接回,不是
        // Revoked;via 全程保持 true。
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        assert_eq!(
            action_of(&outcomes, "kimi-code"),
            SyncAction::Applied,
            "kaya 撤除的现场必须接回: {outcomes:?}"
        );
        assert_binding_intact(&store, "kimi-code", id, Some(true));
        assert_eq!(status(&f, "kimi-code").form.as_deref(), Some("gateway"));
        assert_eq!(
            bindings_detail_of(&store)
                .get("kimi-code")
                .and_then(|b| b.kaya_managed),
            Some(true),
            "接回后托管标志回到 true"
        );
    }

    /// 2026-10-15 发版 review round-3(agent-125 #2):主动取消(Revoked)
    /// 判定时作废接管快照 —— 快照里的「kaya 接管前原值」已不代表现状,
    /// 留着会在下一轮「重新接入 → 撤除」把过期值写回用户配置。
    #[test]
    fn sync_revoked_discards_stale_snapshot() {
        let mut f = fixture();
        let id = "p_aaaa0003";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let e = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = store_bound_via(&[("kimi-code", &e, true)]);
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        let snap =
            kaya_core::agents::config_snapshot::snapshot_path(&f.home.join(".kaya"), "kimi-code");
        assert!(snap.exists(), "接入时落了接管快照");

        // 用户主动取消:删掉 kaya 托管块,配回自己的供应商。
        let path = config_path(&f, "kimi-code");
        std::fs::write(
            &path,
            "default_model = \"mine/main\"\n\n[providers.\"mine\"]\ntype = \"openai\"\n\
             base_url = \"https://my-own.example/v1\"\napi_key = \"sk-mine-own\"\n\n\
             [models.\"mine/main\"]\nprovider = \"mine\"\nmodel = \"my-model\"\n",
        )
        .unwrap();

        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        assert!(
            outcomes
                .iter()
                .find(|o| o.agent_id == "kimi-code")
                .unwrap()
                .warnings
                .iter()
                .any(|w| w == "gateway_via_revoked:kimi-code"),
            "判 Revoked: {outcomes:?}"
        );
        let b = bindings_detail_of(&store).remove("kimi-code").unwrap();
        assert_eq!(b.via_gateway, Some(false));
        assert_eq!(b.kaya_managed, Some(false), "取消后 kaya 放弃托管");
        assert!(!snap.exists(), "Revoked 判定必须作废陈旧快照");
    }

    // —— spec §8.4 快照崩溃对账(boot)——

    fn write_v2_snapshot(f: &Fixture, agent_id: &str, snap: &serde_json::Value) {
        let dir = f.home.join(".kaya").join("agent-config-snapshots");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{agent_id}.json")),
            serde_json::to_string_pretty(snap).unwrap(),
        )
        .unwrap();
    }

    /// 崩溃窗口:unapply 已摘 kaya 键、恢复未跑(进程被杀)→ boot 对账
    /// 发现孤儿快照,按快照恢复:default_model 与 providers 整节补回,
    /// 校验通过删快照。
    #[test]
    fn snapshot_boot_reconcile_restores_orphaned_snapshot() {
        let f = fixture();
        let path = config_path(&f, "kimi-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // unapply 后的中间态:kaya 键已摘,用户 provider 被接管删除后
        // 尚未恢复。
        std::fs::write(&path, "").unwrap();
        write_v2_snapshot(
            &f,
            "kimi-code",
            &serde_json::json!({
                "version": 2,
                "agent_id": "kimi-code",
                "taken_at_unix": 1_700_000_000u64,
                "config_path": path,
                "snapshot_missing": false,
                "generation": 1,
                "keys": {"default_model": "user/main"},
                "sections": {
                    "providers": {"user": {"type": "openai", "base_url": "https://user.example/v1"}},
                    "models": null
                }
            }),
        );

        let notes = snapshot_boot_reconcile(&f.home);
        assert!(
            notes.iter().any(|n| n.event_is("snapshot_boot_reconcile")),
            "必须有汇总 note(共 {} 条)",
            notes.len()
        );
        assert!(
            !notes
                .iter()
                .any(|n| n.event_is("snapshot_boot_reconcile_warning")),
            "干净恢复零 warn note(共 {} 条)",
            notes.len()
        );

        let text = read_config(&f, "kimi-code");
        assert!(
            text.contains("default_model = \"user/main\""),
            "keys 写回: {text}"
        );
        assert!(text.contains("[providers.user]"), "缺失整节补回: {text}");
        assert!(
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "kimi-code")
                .is_none(),
            "校验通过 → 删快照"
        );
    }

    /// §8.4 条件反向:网关启用 + 绑定 via_gateway=true = 接管中 → 保持
    /// 接管,配置与快照都不动(恢复归网关自己的收敛循环管)。
    #[test]
    fn snapshot_boot_reconcile_keeps_gateway_managed_agent() {
        let f = fixture();
        kaya_core::gateway::config::save_config(
            &f.home,
            &kaya_core::gateway::config::GatewayConfig {
                enabled: true,
                ..Default::default()
            },
        )
        .unwrap();
        let lib = f.home.join(".kaya").join("model-library.json");
        std::fs::create_dir_all(lib.parent().unwrap()).unwrap();
        std::fs::write(
            &lib,
            serde_json::json!({
                "version": 2,
                "providers": [],
                "bindings": {"kimi-code": {
                    "provider_id": "p_ab12cd34",
                    "model_id": "kimi-for-coding",
                    "via_gateway": true
                }}
            })
            .to_string(),
        )
        .unwrap();
        let path = config_path(&f, "kimi-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // kaya 接管形态:对账不得动它。
        std::fs::write(&path, "default_model = \"kaya-switch/main\"\n").unwrap();
        write_v2_snapshot(
            &f,
            "kimi-code",
            &serde_json::json!({
                "version": 2,
                "agent_id": "kimi-code",
                "taken_at_unix": 1_700_000_000u64,
                "config_path": path,
                "snapshot_missing": false,
                "generation": 1,
                "keys": {"default_model": "user/main"},
                "sections": {}
            }),
        );

        let notes = snapshot_boot_reconcile(&f.home);
        assert!(
            !notes
                .iter()
                .any(|n| n.event_is("snapshot_boot_reconcile_warning")),
            "接管中的 agent 不得恢复(共 {} 条)",
            notes.len()
        );
        assert_eq!(
            read_config(&f, "kimi-code"),
            "default_model = \"kaya-switch/main\"\n",
            "接管中配置不动"
        );
        assert!(
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "kimi-code")
                .is_some(),
            "接管中快照保留"
        );
    }

    /// ledger R9/R14:对账按目录扫描枚举 —— 库绑定里没有的 codex-base
    /// (config.rs 也不认识,配置路径只能来自快照自身)同样被发现并恢复。
    #[test]
    fn snapshot_boot_reconcile_discovers_codex_base_snapshot() {
        let f = fixture();
        let base_cfg = f.home.join(".codex").join("config.toml");
        std::fs::create_dir_all(base_cfg.parent().unwrap()).unwrap();
        // unapply 已摘 kaya 键的干净形态。
        std::fs::write(
            &base_cfg,
            "model_provider = \"user-provider\"\nmodel = \"user-provider/user-model\"\n",
        )
        .unwrap();
        write_v2_snapshot(
            &f,
            "codex-base",
            &serde_json::json!({
                "version": 2,
                "agent_id": "codex-base",
                "taken_at_unix": 1_700_000_000u64,
                "config_path": base_cfg,
                "snapshot_missing": false,
                "generation": 1,
                "keys": {
                    "model_provider": "user-provider",
                    "model": "user-provider/user-model"
                },
                "sections": {
                    "model_providers": {"user-provider": {"base_url": "https://user.example/v1"}}
                }
            }),
        );

        let notes = snapshot_boot_reconcile(&f.home);
        assert!(
            notes.iter().any(|n| n.event_is("snapshot_boot_reconcile")),
            "必须有汇总 note(共 {} 条)",
            notes.len()
        );
        assert!(
            !notes
                .iter()
                .any(|n| n.event_is("snapshot_boot_reconcile_warning")),
            "对账自身不得带 warn(共 {} 条)",
            notes.len()
        );
        let text = std::fs::read_to_string(f.home.join(".codex").join("config.toml")).unwrap();
        assert!(
            text.contains("[model_providers.user-provider]"),
            "codex-base 整节补回: {text}"
        );
        assert!(
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "codex-base")
                .is_none(),
            "校验通过 → 删快照"
        );
    }

    // —— 2026-10-19 全量目录 Task 13:codex 全局接管(spec §7.4)——

    /// 接管前 base `~/.codex/config.toml` 的 fixture(自有 provider + 用户键)。
    fn seed_codex_base(f: &Fixture) -> PathBuf {
        let codex_home = agent_home(f, "codex");
        std::fs::create_dir_all(&codex_home).unwrap();
        let path = codex_home.join("config.toml");
        std::fs::write(
            &path,
            "model_provider = \"openai\"\nmodel = \"gpt-5\"\nmodel_reasoning_effort = \"high\"\n\n\
             [model_providers.\"openai\"]\nname = \"openai\"\nbase_url = \"https://api.openai.com/v1\"\n\n\
             [desktop]\nfollowUpQueueMode = \"steer\"\n",
        )
        .unwrap();
        path
    }

    fn read_codex_base(f: &Fixture) -> toml::Table {
        toml::from_str(
            &std::fs::read_to_string(agent_home(f, "codex").join("config.toml")).unwrap(),
        )
        .unwrap()
    }

    /// 把 fixture 的库内容落成**合法 v2 库文件**(version + providers +
    /// bindings)—— 退出写回 / boot 对账经 `read_store` 读盘,缺字段会被
    /// 当损坏库降级(绑定读不出 → 对账走保守恢复)。
    fn persist_store_file(f: &Fixture, store: &Map<String, Value>, entries: &[ModelProvider]) {
        let mut file_store = store.clone();
        file_store.insert("version".into(), serde_json::json!(2));
        file_store.insert("providers".into(), serde_json::to_value(entries).unwrap());
        let store_path = f.home.join(".kaya").join("model-library.json");
        std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
        std::fs::write(&store_path, serde_json::to_string(&file_store).unwrap()).unwrap();
    }

    /// 全局接管现场:codex 绑定 via=true + `global_takeover=true` + 网关
    /// Active → force sync:profile 与 base 双双写网关形态(只写 loopback +
    /// 占位 token),`codex-base` 快照落盘(含用户原值)。
    fn converge_codex_global_takeover(f: &mut Fixture) -> (Vec<ModelProvider>, Map<String, Value>) {
        let id = "p_c0de0001";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let entries = vec![entry(
            id,
            None,
            Some(ep("https://ds.example/v1", "deepseek-v4")),
        )];
        let mut store = store_bound_via(&[("codex", &entries[0], true)]);
        assert!(
            crate::model_library::set_global_takeover(&mut store, "codex", true),
            "fixture:开全局接管开关"
        );
        let gw = gw_snapshot(19737, false, &["codex"]);
        // recording_covers_true:不污染共享 COVERS_RECORD(那是
        // writes_expanded_catalog 用例的断言面),恒 true 足够驱动判定。
        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers_true,
            |_, _| true,
            &GatewaySyncMode::Active(gw),
            Some("codex"),
        );
        assert_eq!(action_of(&outcomes, "codex"), SyncAction::Applied);
        (entries, store)
    }

    fn assert_codex_base_gateway_form(f: &Fixture) {
        let base = read_codex_base(f);
        assert_eq!(base["model_provider"].as_str(), Some("kaya"));
        assert!(
            base["model"]
                .as_str()
                .is_some_and(|m| m.starts_with("kaya/")),
            "base 顶层 model 是 kaya 别名: {base:?}"
        );
        let kaya = &base["model_providers"]["kaya"];
        assert_eq!(kaya["base_url"].as_str(), Some("http://127.0.0.1:19737"));
        assert!(
            kaya["experimental_bearer_token"]
                .as_str()
                .is_some_and(|t| t.starts_with("kayagw_codex_")),
            "只写占位 token,真实 key 永不落 base 配置: {base:?}"
        );
        // 用户自有内容原样保留
        assert_eq!(base["model_reasoning_effort"].as_str(), Some("high"));
        assert!(base["model_providers"]["openai"].is_table());
        assert_eq!(base["desktop"]["followUpQueueMode"].as_str(), Some("steer"));
    }

    fn assert_codex_base_restored(f: &Fixture) {
        let base = read_codex_base(f);
        assert_eq!(base["model_provider"].as_str(), Some("openai"));
        assert_eq!(base["model"].as_str(), Some("gpt-5"));
        assert!(
            base["model_providers"].get("kaya").is_none(),
            "kaya provider 块必须摘除: {base:?}"
        );
        assert!(base["model_providers"]["openai"].is_table());
        assert_eq!(base["model_reasoning_effort"].as_str(), Some("high"));
        assert_eq!(base["desktop"]["followUpQueueMode"].as_str(), Some("steer"));
        assert!(
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "codex-base")
                .is_none(),
            "恢复成功 → 快照删除"
        );
    }

    /// 2026-10-19(全量目录 Task 13,spec §7.4 恢复路径 ①):接管 → base
    /// 写网关形态;`gateway_set_enabled(false)` 触发的 Disabled 全量 sync
    /// (Revoke 期望态)→ codex unapply + `codex-base` 恢复快照,base 回落
    /// 用户原值。
    #[test]
    fn codex_global_takeover_writes_base_and_restores_on_disable() {
        let mut f = fixture();
        seed_codex_base(&f);
        let (entries, mut store) = converge_codex_global_takeover(&mut f);
        assert_codex_base_gateway_form(&f);
        // 快照存在且记录用户原值(顶层三键 + model_providers 表)。
        let snap =
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "codex-base")
                .expect("接管应落 codex-base 快照");
        assert_eq!(
            snap.keys["model_provider"],
            Some(serde_json::json!("openai"))
        );
        assert_eq!(snap.keys["model"], Some(serde_json::json!("gpt-5")));
        assert!(snap.sections["model_providers"].is_some());

        // 网关停用:Disabled 全量 sync(与 gateway_set_enabled(false) 翻转后
        // 的 sync_all_after_toggle 同一形态)→ Revoke → 恢复。
        let (outcomes, _) = sync_agents(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Disabled,
            None,
        );
        assert_eq!(action_of(&outcomes, "codex"), SyncAction::Unapplied);
        assert_codex_base_restored(&f);
        // profile 一并撤除(网关形态痕迹清零)。
        assert!(
            !config_path(&f, "codex").exists()
                || !std::fs::read_to_string(config_path(&f, "codex"))
                    .unwrap()
                    .contains("model_provider"),
            "profile 的 kaya 托管痕迹必须撤除"
        );
    }

    /// 2026-10-20(最终评审 triage 6):全局接管的**降级路径**必须被直接
    /// 测到 —— `codex-base` 快照不可用(capture 失败)时:
    /// ① base 配置**不得**被写(无快照兜底 = 不可恢复的数据损失);
    /// ② 只写 profile;③ 留痕 `snapshot_capture_failed:codex-base`。
    ///
    /// 制造 capture 失败:把快照目录占成一个**文件**(`create_dir_all_0700`
    /// 失败 → per-agent 锁拿不到 → capture Err)。base 配置本身保持合法
    /// —— 否则整个 sync 会在更早的读盘处 Failed,测不到降级分支。
    #[test]
    fn codex_global_takeover_degrades_when_base_snapshot_unavailable() {
        let mut f = fixture();
        let base = seed_codex_base(&f);
        let snap_dir = f.home.join(".kaya").join("agent-config-snapshots");
        std::fs::create_dir_all(snap_dir.parent().unwrap()).unwrap();
        std::fs::write(&snap_dir, "not a dir").unwrap();

        let id = "p_c0de0002";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let entries = vec![entry(
            id,
            None,
            Some(ep("https://ds.example/v1", "deepseek-v4")),
        )];
        let mut store = store_bound_via(&[("codex", &entries[0], true)]);
        assert!(crate::model_library::set_global_takeover(
            &mut store, "codex", true
        ));
        let gw = gw_snapshot(19737, false, &["codex"]);
        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers_true,
            |_, _| true,
            &GatewaySyncMode::Active(gw),
            Some("codex"),
        );
        let notes: Vec<String> = outcomes
            .iter()
            .find(|o| o.agent_id == "codex")
            .map(|o| o.warnings.clone())
            .unwrap_or_default();
        assert!(
            notes
                .iter()
                .any(|n| n.contains("snapshot_capture_failed:codex-base")),
            "快照不可用必须留痕: {notes:?}"
        );
        // base 原文一字未动(没被写网关形态)。
        let text = std::fs::read_to_string(&base).unwrap();
        assert!(
            !text.contains("model_provider = \"kaya\""),
            "无快照不得写 base: {text}"
        );
        assert!(
            !text.contains("kayagw_codex_"),
            "无快照不得往 base 写占位 token: {text}"
        );
        // profile 仍被写(接入本身不受快照影响)。
        let profile = config_path(&f, "codex");
        assert!(
            profile.exists(),
            "降级只影响 base 写入,profile 仍应写: {}",
            profile.display()
        );
    }

    /// 2026-10-19(全量目录 Task 13,spec §7.4 恢复路径 ②):优雅退出的
    /// `writeback_revoke_sync`(网关在跑 → 撤除 + 释放 owner 的那次
    /// Disabled 全量 sync)同样恢复 base —— 与停网关同一 sync 引擎,
    /// 经真实退出写回入口断言。
    #[test]
    fn codex_global_takeover_restores_on_app_exit() {
        let mut f = fixture();
        seed_codex_base(&f);
        let (entries, store) = converge_codex_global_takeover(&mut f);
        assert_codex_base_gateway_form(&f);

        // 退出写回走文件路径(合法 v2 库文件落盘,与生产形态一致)。
        persist_store_file(&f, &store, &entries);
        let store_path = f.home.join(".kaya").join("model-library.json");
        let legacy_path = f.home.join(".kaya").join("agent-providers.json");
        let migrated = crate::gateway_tauri::writeback_revoke_sync(
            &store_path,
            &legacy_path,
            &f.home,
            &mut f.keys,
        )
        .expect("退出写回");
        assert!(migrated >= 1, "至少 codex 一个 agent 被撤除: {migrated}");
        assert_codex_base_restored(&f);
    }

    /// 2026-10-19(全量目录 Task 13,spec §7.4 恢复路径 ③):接管后进程
    /// 崩溃(无退出写回,快照与 base 的 kaya 形态原样残留)→ boot 崩溃
    /// 对账走 `codex-base` 专段(与停网关 / 退出写回同一恢复原语)→
    /// base 恢复、快照删除。入口 = lib.rs setup spawn 的那个
    /// `snapshot_boot_reconcile`(真入口,非重实现)。
    #[test]
    fn codex_global_takeover_restores_on_boot_after_crash() {
        let mut f = fixture();
        seed_codex_base(&f);
        let (entries, store) = converge_codex_global_takeover(&mut f);
        assert_codex_base_gateway_form(&f);
        // 崩溃现场:不清快照、不做退出写回;合法 v2 库文件落盘(boot 对账
        // 读它判「接管中」)。
        persist_store_file(&f, &store, &entries);

        let notes = snapshot_boot_reconcile(&f.home);
        assert!(
            notes.iter().any(|n| n.event_is("snapshot_boot_reconcile")),
            "对账汇总事件缺失(共 {} 条 notes)",
            notes.len()
        );
        assert_codex_base_restored(&f);
    }

    /// 接管开着而 sync 再次收敛(网关形态未变):base 保持 kaya 形态、
    /// 快照复用不重复拍(「已存在绝不覆盖」),`catalog_in_sync` 的 base
    /// 维度不把「已是接管态」误判成 drift 反复重写。
    #[test]
    fn codex_global_takeover_stays_converged_across_sync_rounds() {
        let mut f = fixture();
        seed_codex_base(&f);
        let (entries, mut store) = converge_codex_global_takeover(&mut f);
        assert_codex_base_gateway_form(&f);
        let taken_at =
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "codex-base")
                .unwrap()
                .taken_at_unix;

        // 第二轮:force sync(codex)—— 一切已收敛 → Unchanged,快照不重建。
        let gw = gw_snapshot(19737, false, &["codex"]);
        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers_true,
            |_, _| true,
            &GatewaySyncMode::Active(gw),
            Some("codex"),
        );
        assert_eq!(action_of(&outcomes, "codex"), SyncAction::Unchanged);
        assert_codex_base_gateway_form(&f);
        let snap =
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "codex-base")
                .expect("接管仍活跃:快照保留");
        assert_eq!(snap.taken_at_unix, taken_at, "Reused:绝不覆盖先拍者");
    }

    #[test]
    fn codex_global_takeover_backfills_missing_source_header_once() {
        let mut f = fixture();
        seed_codex_base(&f);
        let (entries, mut store) = converge_codex_global_takeover(&mut f);
        let base_path = agent_home(&f, "codex").join("config.toml");
        let mut base = read_codex_base(&f);
        base["model_providers"]["kaya"]
            .as_table_mut()
            .unwrap()
            .remove("http_headers");
        std::fs::write(&base_path, toml::to_string_pretty(&base).unwrap()).unwrap();
        assert!(!agent_config::codex_base_takeover_header_covers(&base_path));

        let mut sync = || {
            let gw = gw_snapshot(19737, false, &["codex"]);
            sync_agents_with(
                &f.home,
                &entries,
                &mut store,
                &mut f.keys,
                recording_covers_true,
                |_, _| true,
                &GatewaySyncMode::Active(gw),
                Some("codex"),
            )
            .0
        };
        let outcomes = sync();
        assert_eq!(action_of(&outcomes, "codex"), SyncAction::Applied);
        assert!(agent_config::codex_base_takeover_header_covers(&base_path));
        let outcomes = sync();
        assert_eq!(action_of(&outcomes, "codex"), SyncAction::Unchanged);
    }

    #[test]
    fn codex_global_takeover_backfills_profile_disabled_header_once() {
        for tampered in [None, Some("1")] {
            let mut f = fixture();
            seed_codex_base(&f);
            let (entries, mut store) = converge_codex_global_takeover(&mut f);
            let codex_home = agent_home(&f, "codex");
            let base_path = codex_home.join(CODEX_BASE_CONFIG_FILE);
            let profile_path = config_path(&f, "codex");
            let mut profile = read_toml_table(&profile_path).unwrap();
            let headers = profile["model_providers"]["kaya"]["http_headers"]
                .as_table_mut()
                .unwrap();
            match tampered {
                Some(value) => {
                    headers.insert(
                        kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER.into(),
                        value.into(),
                    );
                }
                None => {
                    headers.remove(kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER);
                }
            }
            std::fs::write(&profile_path, toml::to_string_pretty(&profile).unwrap()).unwrap();
            assert!(!agent_config::codex_profile_takeover_disabled_header_covers(&codex_home));

            let mut sync = || {
                let gw = gw_snapshot(19737, false, &["codex"]);
                sync_agents_with(
                    &f.home,
                    &entries,
                    &mut store,
                    &mut f.keys,
                    recording_covers_true,
                    |_, _| true,
                    &GatewaySyncMode::Active(gw),
                    Some("codex"),
                )
                .0
            };
            let outcomes = sync();
            assert_eq!(action_of(&outcomes, "codex"), SyncAction::Applied);
            assert!(agent_config::codex_profile_takeover_disabled_header_covers(
                &codex_home
            ));
            assert!(agent_config::codex_base_takeover_header_covers(&base_path));

            let base = read_toml_table(&base_path).unwrap();
            let profile = read_toml_table(&profile_path).unwrap();
            let patch = serde_json::to_value(&profile).unwrap();
            let mut effective = base;
            kaya_core::agents::config::deep_merge_toml(&mut effective, patch.as_object().unwrap())
                .unwrap();
            assert_eq!(
                effective["model_providers"]["kaya"]["http_headers"]
                    [kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER]
                    .as_str(),
                Some(kaya_core::gateway::upstream::CODEX_GLOBAL_TAKEOVER_HEADER_DISABLED_VALUE)
            );
            let outcomes = sync();
            assert_eq!(action_of(&outcomes, "codex"), SyncAction::Unchanged);
        }
    }

    /// 2026-10-20(第三方复核 B 缺口):codex 全局接管的 **base 面逐字段闸**
    /// —— 用户在**接管之后**改写了 base 里的受管键(顶层 `model`):
    /// `codex-base` 快照里存的是**接管时刻**的值(`gpt-5`,≠ 用户改后的
    /// `my-own-model`)⇒ 覆写用户的新值写不回来 ⇒ **不得覆写** + 留痕
    /// `takeover_not_restorable:codex-base`。
    ///
    /// 为什么 base 面必须有闸:base 是**官方** `~/.codex/config.toml`
    /// (用户 / codex 桌面端自己都在写),不像 profile 那样是 kaya 自有
    /// 文件 —— 它的顶层三键随时可能是用户值。
    ///
    /// 触发路径:第二轮**换端口**(网关重启顺延)⇒ profile 端点不再是期望
    /// 值 ⇒ 走 apply 路径 ⇒ base 面被求值(第二轮若一切同形,sync 会在
    /// 「值已同步」处早退,压根不碰 base —— 那不是闸的语义面)。
    #[test]
    fn codex_global_takeover_keeps_user_edited_base_key() {
        let mut f = fixture();
        seed_codex_base(&f);
        let (entries, mut store) = converge_codex_global_takeover(&mut f);
        assert_codex_base_gateway_form(&f);

        // 用户在接管之后改写了 base 的顶层 model(自己的值)。
        let base_path = agent_home(&f, "codex").join("config.toml");
        let mut base_text = std::fs::read_to_string(&base_path).unwrap();
        let marker = "model = \"";
        let start = base_text.find(marker).expect("base 有顶层 model") + marker.len();
        let end = base_text[start..].find('"').expect("model 值闭合") + start;
        base_text.replace_range(start..end, "my-own-model");
        std::fs::write(&base_path, base_text).unwrap();

        // 第二轮:换端口(19738)⇒ 必须重写 profile ⇒ base 面被求值。
        let gw = gw_snapshot(19738, false, &["codex"]);
        let (outcomes, _) = sync_agents_with(
            &f.home,
            &entries,
            &mut store,
            &mut f.keys,
            recording_covers_true,
            |_, _| true,
            &GatewaySyncMode::Active(gw),
            Some("codex"),
        );
        let notes: Vec<String> = outcomes
            .iter()
            .find(|o| o.agent_id == "codex")
            .map(|o| o.warnings.clone())
            .unwrap_or_default();

        // ① 用户的值不被覆写(base 保持用户的 model)。
        let base = read_codex_base(&f);
        assert_eq!(
            base["model"].as_str(),
            Some("my-own-model"),
            "拍摄之后用户改写的 base 键不得被覆写(覆写了写不回来): {base:?}"
        );
        // ② 留痕。
        assert!(
            notes
                .iter()
                .any(|n| n.contains("takeover_not_restorable:codex-base")),
            "base 面不可恢复必须留痕: {notes:?}"
        );
        // ③ 降级态不得冒 verify_failed(否则每轮一条噪声 warn)。
        assert!(
            !notes.iter().any(|n| n.contains("verify_failed")),
            "降级态不得冒 verify_failed: {notes:?}"
        );
        assert_eq!(
            action_of(&outcomes, "codex"),
            SyncAction::Unchanged,
            "降级态不得判 Failed: {outcomes:?}"
        );
    }

    /// 接管仍活跃(网关 enabled 旗标=true + codex 绑定 via=true +
    /// global_takeover)时,boot 对账**保持** base 的 kaya 形态、快照保留
    /// —— 归 sync 的收敛循环管,对账不越权恢复(`keep_managed` 的
    /// codex-base 豁免只挡「活跃接管」之外的处理)。
    #[test]
    fn codex_global_takeover_kept_by_boot_reconcile_while_active() {
        let mut f = fixture();
        seed_codex_base(&f);
        let (_entries, store) = converge_codex_global_takeover(&mut f);
        assert_codex_base_gateway_form(&f);
        // 库 + 网关 enabled 旗标落盘:boot 对账的两个「接管中」输入。
        persist_store_file(&f, &store, &[]);
        let gw_dir = f.home.join(".kaya").join("gateway");
        std::fs::create_dir_all(&gw_dir).unwrap();
        std::fs::write(
            gw_dir.join("config.json"),
            serde_json::json!({"enabled": true, "port": 19737, "claude_direct": false}).to_string(),
        )
        .unwrap();

        let notes = snapshot_boot_reconcile(&f.home);
        assert!(notes.iter().any(|n| n.event_is("snapshot_boot_reconcile")));
        // base 仍是接管形态,快照原样保留(不恢复、不删除)。
        assert_codex_base_gateway_form(&f);
        assert!(
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "codex-base")
                .is_some(),
            "接管中:快照保持"
        );
    }

    /// §17.3(2026-10-14 严格边界改义):via_gateway == Some(false) 的已绑定
    /// agent 在网关 Active 下由 sync 收敛到 **Revoke**(不再写回直连)——
    /// 盘上残留的网关形态配置被撤除(kaya 标记在 → un-apply;真实 base_url /
    /// key 永不落配置)。
    #[test]
    fn sync_via_false_revokes_under_active_gateway() {
        let mut f = fixture();
        let id = "p_aaaa0001";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let e = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        // 先以 via=true + force 造出网关形态现场(模拟此前接入过)。
        let mut store = store_bound_via(&[("kimi-code", &e, true)]);
        let gw = gw_snapshot(19737, false, &["kimi-code"]);
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        assert_eq!(status(&f, "kimi-code").form.as_deref(), Some("gateway"));

        // 用户关掉「经网关路由」(via=false)→ 下一次 sync 撤除 kaya 托管配置。
        assert!(set_via_gateway(&mut store, "kimi-code", false));
        let (outcomes, _changed) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Unapplied);
        assert_binding_intact(&store, "kimi-code", id, Some(false));
        let text = read_config(&f, "kimi-code");
        assert!(!text.contains("kaya-switch"), "kaya 痕迹必须移除: {text}");
        assert!(!text.contains("127.0.0.1"), "网关端点必须移除: {text}");
        assert!(
            !text.contains(KIMI_BASE),
            "真实 base_url 绝不落配置: {text}"
        );
        assert!(!text.contains("sk-real"), "真实 key 绝不落配置: {text}");
        assert_eq!(status(&f, "kimi-code").base_url, None);
    }

    /// 2026-10-14 严格边界(新增):盘上 legacy kaya 直连配置(标记 + 真实
    /// base_url + 真实 key)在 via=false 下被**撤除**(不是收敛成直连);
    /// claude 用户自有键 `ANTHROPIC_API_KEY`(kaya 从未写过的字段)原样不动。
    #[test]
    fn sync_revokes_legacy_direct_form_and_keeps_user_own_keys() {
        let mut f = fixture();
        let id = "p_cc00b001";
        let base = "https://anthropic-proxy.example/v1";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let e = entry(id, Some(ep(base, "claude-sonnet-4-5")), None);
        // 严格边界前的存量现场:kaya 写的直连配置(真实 base_url + 真实 key)。
        apply(
            &f,
            "claude-code",
            base,
            "sk-real",
            "claude-sonnet-4-5",
            false,
        );
        // 用户自己的字段:kaya 从未写过 ANTHROPIC_API_KEY(只托管 AUTH_TOKEN)。
        let path = config_path(&f, "claude-code");
        let mut obj: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        obj["env"]
            .as_object_mut()
            .unwrap()
            .insert("ANTHROPIC_API_KEY".into(), "sk-user-own".into());
        std::fs::write(&path, serde_json::to_string(&obj).unwrap()).unwrap();

        let mut store = store_bound_via(&[("claude-code", &e, false)]);
        // 即使网关 Active,via=false 也落 Revoke(开关是 per-agent 的)。
        let gw = gw_snapshot(19737, false, &["claude-code"]);
        let (outcomes, changed) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw),
            None,
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Unapplied);
        let _ = changed;
        assert_binding_intact(&store, "claude-code", id, Some(false));
        let v: serde_json::Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        // kaya 托管键撤除:AUTH_TOKEN / BASE_URL / MODEL 不在;picker kaya 行不在
        // (picker 行全是 kaya 写的时整个 modelPicker 可能被摘掉 → 按空表处理)。
        assert!(v["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
        assert!(v["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert!(v["env"].get("ANTHROPIC_MODEL").is_none());
        let empty = Vec::new();
        let rows = v["modelPicker"]["options"].as_array().unwrap_or(&empty);
        assert!(
            rows.iter().all(|r| !r["description"]
                .as_str()
                .is_some_and(|d| d.contains(CLAUDE_PICKER_ROW_NOTE))),
            "picker 的 kaya 标记行必须移除: {rows:?}"
        );
        // 用户自有键原样保留(撤除只动 kaya 写过的字段)。
        assert_eq!(v["env"]["ANTHROPIC_API_KEY"], "sk-user-own");
        // 真实 base_url / key 没有任何一处落回配置。
        let text = read_config(&f, "claude-code");
        assert!(!text.contains(base), "{text}");
        assert!(!text.contains("sk-real"), "{text}");
    }

    /// 2026-10-20(最终评审 I-1 根因 + 消费侧闸的**端到端**契约):
    /// 「用户自有配置 → 接入网关 → 断开接入」全程:
    /// ① 接入:用户自己的 `env.ANTHROPIC_API_KEY`("sk-user-own")**被删**
    ///    (换成网关占位 token)—— 这正是「所有请求都走网关」的前提(留着
    ///    用户自己的 key = 要么带用户 key 打网关鉴权失败,要么 key 优先
    ///    → 绕过网关直连 Anthropic);
    /// ② 但它**可恢复**:快照里存着 "sk-user-own"(真拍,非占位)——
    ///    根因修复(capture 实参取盘上真实 marker 状态)让「无标记的用户
    ///    自有配置」走 extract_keys 真拍,而不是占位快照;
    /// ③ 接入轮**不留痕**(能删且可恢复 → 不是降级);
    /// ④ 断开接入(via=false → Revoke)→ 用户的 key 与 base_url **原样
    ///    写回**。
    #[test]
    fn sync_attach_deletes_user_key_then_revoke_restores_it() {
        let mut f = fixture();
        let id = "p_cc00b003";
        let user_base = "https://anthropic-proxy.example/v1";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let e = entry(id, Some(ep(user_base, "claude-sonnet-4-5")), None);

        // 盘上 = 用户自己的配置(无任何 kaya 痕迹):自己的 base_url +
        // 自己的 ANTHROPIC_API_KEY + 自己的 model。
        let path = config_path(&f, "claude-code");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": user_base,
                    "ANTHROPIC_AUTH_TOKEN": "sk-user-own",
                    "ANTHROPIC_MODEL": "claude-sonnet-4-5",
                    "ANTHROPIC_API_KEY": "sk-user-own",
                }
            }))
            .unwrap(),
        )
        .unwrap();

        // ① 接入(显式用户动作 = force 路径):网关形态写盘。
        let mut store = store_bound_via(&[("claude-code", &e, true)]);
        let gw = gw_snapshot(19737, false, &["claude-code"]);
        let gw_revoke = gw.clone();
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "claude-code",
            &GatewaySyncMode::Active(gw),
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Applied);
        let v: serde_json::Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        assert_eq!(
            v["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:19737",
            "① 接入后端点换成网关回环: {v}"
        );
        assert!(
            v["env"]["ANTHROPIC_AUTH_TOKEN"]
                .as_str()
                .is_some_and(|t| t.starts_with("kayagw_claude-code_")),
            "① 接入后是网关占位 token: {v}"
        );
        assert!(
            v["env"].get("ANTHROPIC_API_KEY").is_none(),
            "① 用户自己的 key 必须被删(留着 = 鉴权失败 / 绕过网关): {v}"
        );
        // ③ 接入轮不留痕(能删且可恢复 → 不是降级)。
        let notes: Vec<String> = outcomes
            .iter()
            .find(|o| o.agent_id == "claude-code")
            .map(|o| o.warnings.clone())
            .unwrap_or_default();
        assert!(
            !notes.iter().any(|n| n.contains("claude_user_api_key_kept")),
            "③ 能删且可恢复时不得留「保留了你的 key」: {notes:?}"
        );
        assert!(
            !notes.iter().any(|n| n.contains("takeover_not_restorable")),
            "③ 能删且可恢复时不得留「不可恢复」: {notes:?}"
        );

        // ② 快照里存着用户的原值(真拍,非占位)—— 这是「能删」的依据。
        let snap =
            kaya_core::agents::config_snapshot::load_snapshot(&f.home.join(".kaya"), "claude-code")
                .expect("接入应落快照");
        assert!(
            !snap.snapshot_missing,
            "② 无 marker 的用户自有配置必须**真拍**(非占位): {snap:?}"
        );
        assert_eq!(
            snap.keys.get("env.ANTHROPIC_API_KEY"),
            Some(&Some(serde_json::json!("sk-user-own"))),
            "② 快照必须存着用户的原 key: {snap:?}"
        );
        assert_eq!(
            snap.keys.get("env.ANTHROPIC_BASE_URL"),
            Some(&Some(serde_json::json!(user_base))),
            "② 快照必须存着用户的原 base_url: {snap:?}"
        );

        // ④ 断开接入(via=false → Revoke):用户的 key 与 base_url 写回。
        let mut store = store_bound_via(&[("claude-code", &e, false)]);
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw_revoke),
            None,
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Unapplied);
        let v: serde_json::Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        assert_eq!(
            v["env"]["ANTHROPIC_API_KEY"], "sk-user-own",
            "④ 断开接入后用户的 key 必须原样写回: {v}"
        );
        assert_eq!(
            v["env"]["ANTHROPIC_BASE_URL"], user_base,
            "④ 断开接入后用户的 base_url 必须原样写回: {v}"
        );
    }

    /// 2026-10-14 严格边界(新增,§16-E2 改义):claude_direct=true 时
    /// claude-code 在网关启用 + via=true 下期望态 = Revoke(排除 = 不由
    /// kaya 托管),盘上 legacy kaya 配置被撤除;同快照下其它 agent 照常
    /// 网关形态。
    #[test]
    fn sync_revokes_claude_code_when_claude_direct_excludes() {
        let mut f = fixture();
        let claude_id = "p_cc00b002";
        let kimi_id = "p_aaaa0b02";
        let base = "https://anthropic-proxy.example/v1";
        f.keys
            .map
            .insert(api_key_name(claude_id), "sk-claude".into());
        f.keys.map.insert(api_key_name(kimi_id), "sk-kimi".into());
        let entries = [
            entry(claude_id, Some(ep(base, "claude-sonnet-4-5")), None),
            entry(kimi_id, None, Some(ep(KIMI_BASE, KIMI_MODEL))),
        ];
        // 存量现场:claude 是 legacy kaya 直连配置;kimi 已是网关形态。
        apply(
            &f,
            "claude-code",
            base,
            "sk-claude",
            "claude-sonnet-4-5",
            false,
        );
        let mut store = store_bound_via(&[
            ("claude-code", &entries[0], true),
            ("kimi-code", &entries[1], true),
        ]);
        let gw = gw_snapshot(19737, true, &["claude-code", "kimi-code"]);
        // force 目标是 kimi-code(显式接入动作;零标记零配置的裸 sync 会判
        // 主动取消);claude-code 走非 force 的常规收敛 —— 正是被观测对象。
        let (outcomes, _) = sync_force(
            &mut f,
            &entries,
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw),
        );
        // claude_direct 排除 → Revoke:撤除(不写直连、不写网关形态)。
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Unapplied);
        let text = read_config(&f, "claude-code");
        assert!(!text.contains(base), "真实 base_url 不落配置: {text}");
        assert!(!text.contains("sk-claude"), "真实 key 不落配置: {text}");
        assert!(
            !text.contains("127.0.0.1"),
            "排除不是「改成走网关」: {text}"
        );
        // 对照:kimi-code 不受 claude_direct 影响,照常收敛网关形态。
        assert_eq!(action_of(&outcomes, "kimi-code"), SyncAction::Applied);
        assert_eq!(status(&f, "kimi-code").form.as_deref(), Some("gateway"));
    }
    /// §14.1 stale 语义:网关形态配置 + 有绑定 = 健康(第一条件即 false);
    /// + 无绑定但条目还在 = adoption 自愈(Unique),不报残迹;
    /// + 无绑定且条目已删 = warn-only 残迹(沿用语义,绝不自动 un-apply)。
    #[test]
    fn stale_warn_only_when_gateway_form_without_binding() {
        let f = fixture();
        // legacy `kaya/<m_id>` 别名:provider 带 legacy_entry_id。
        let id = "p_aaaa0001";
        let e = || {
            let mut p = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
            p.legacy_entry_id = Some("m_aaaa0001".into());
            p
        };
        apply(
            &f,
            "kimi-code",
            "http://127.0.0.1:19737",
            "kayagw_kimi-code_0123456789abcdef",
            "kaya/m_aaaa0001",
            false,
        );
        let bound = store_bound_via(&[("kimi-code", &e(), true)]);
        assert!(!stale_kaya_config(
            "kimi-code",
            &f.home,
            &[e()],
            &bound,
            &f.keys
        ));
        assert!(!stale_kaya_config(
            "kimi-code",
            &f.home,
            &[e()],
            &Map::new(),
            &f.keys
        ));
        assert!(stale_kaya_config(
            "kimi-code",
            &f.home,
            &[],
            &Map::new(),
            &f.keys
        ));
    }

    /// §14.5(T10 review 收口):活异 variant 持有 owner 时,本进程**不参与
    /// 写配置** —— 不是动手改写(那是另一种互搏抢写),而是整个收敛
    /// 循环跳过:全 Skipped、零配置写、零 sync 侧绑定变更、零噪音 note。
    #[test]
    fn sync_skips_everything_when_foreign_owned() {
        let mut f = fixture();
        let id = "m_aaaa0001";
        f.keys.map.insert(api_key_name(id), "sk-real".into());
        let e = entry(id, None, Some(ep(KIMI_BASE, KIMI_MODEL)));
        let mut store = store_with(&[("kimi-code", id)]);
        // 配置当前是网关形态(owner 写出的);若本进程参与收敛(无论重写还是
        // 撤除)都会动它 —— 这正是 review 指出的互搏场景。
        apply(
            &f,
            "kimi-code",
            "http://127.0.0.1:19737",
            "kayagw_kimi-code_0123456789abcdef",
            "kaya/m_aaaa0001",
            false,
        );
        let before = read_config(&f, "kimi-code");
        let mode = GatewaySyncMode::ForeignOwned;
        let (outcomes, bindings_changed) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &mode,
            None,
        );
        assert!(
            outcomes.iter().all(|o| o.action == SyncAction::Skipped),
            "ForeignOwned 必须全 Skipped: {outcomes:?}"
        );
        assert!(!bindings_changed, "sync 侧不得改动绑定");
        assert_eq!(read_config(&f, "kimi-code"), before, "一个字都不写");
        assert!(!backup_path(&f, "kimi-code").exists(), "零写盘(无 .bak)");
        // 悬空绑定同样不收敛(清绑定也是「写」的一种 —— 归 owner 的循环管)。
        let mut dangling = store_with(&[("kimi-code", "m_deadbeef")]);
        let (outcomes, bindings_changed) =
            sync_agents(&f.home, &[], &mut dangling, &mut f.keys, &mode, None);
        assert!(outcomes.iter().all(|o| o.action == SyncAction::Skipped));
        assert!(!bindings_changed);
        assert_eq!(
            binding_of(&dangling, "kimi-code").as_deref(),
            Some("m_deadbeef"),
            "ForeignOwned 下悬空绑定保留,owner 的循环负责收敛"
        );
    }

    // ---- watcher 状态行模型兜底(2026-09-20 review MINOR-5)----
    // bound_model_display 经 store_path() 走进程级 HOME 解析库路径,只能
    // 钉 HOME + USERPROFILE 进 tempdir(HOME_LOCK 串行化,Windows 上
    // get_home_dir 是 USERPROFILE 优先,双钉缺一不可 —— 与
    // interaction_watch_tauri 测试的 HomeGuard 同模式);缓存键含路径,
    // 各测试 tempdir 互不污染。

    struct HomeGuard {
        previous: Option<String>,
        previous_userprofile: Option<String>,
        tmp: PathBuf,
    }

    impl HomeGuard {
        fn new() -> Self {
            let tmp =
                std::env::temp_dir().join(format!("kaya-bound-model-{}", uuid::Uuid::new_v4()));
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

    fn write_library(home: &Path, json: &str) {
        let dir = home.join(".kaya");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("model-library.json"), json).unwrap();
    }

    const BOUND_LIB: &str = r#"{
        "version": 2,
        "providers": [{
            "id": "p_ab12cd34",
            "name": "kimi plan",
            "openai": { "base_url": "https://api.example.com/v1" },
            "models": [{ "id": "kimi-for-coding" }]
        }],
        "bindings": { "kimi-code": { "provider_id": "p_ab12cd34", "model_id": "kimi-for-coding" } }
    }"#;

    #[test]
    fn bound_model_display_reads_bound_entry_model() {
        let _lock = crate::HOME_LOCK.lock();
        let home = HomeGuard::new();
        write_library(home.home(), BOUND_LIB);
        // 绑定的 (provider, model) → 绑定模型 id(v2:模型 id 即绑定语义)
        assert_eq!(
            bound_model_display("kimi-code").as_deref(),
            Some("kimi-for-coding")
        );
        // 无绑定的 agent → None(不报错、不猜)
        assert_eq!(bound_model_display("opencode"), None);
    }

    #[test]
    fn bound_model_display_missing_file_and_corrupt_library() {
        let _lock = crate::HOME_LOCK.lock();
        let home = HomeGuard::new();
        // 库文件缺失 → None,且 mtime None 入缓存(连续缺失不每轮重读,
        // 第二次调用仍走缓存返回 None)
        assert_eq!(bound_model_display("kimi-code"), None);
        assert_eq!(bound_model_display("kimi-code"), None);
        // 库损坏(JSON 不合法 → load_library 失败 → 空表)→ None,
        // 绝不把读错误上抛进 watcher 热路径
        write_library(home.home(), "not json at all");
        assert_eq!(bound_model_display("kimi-code"), None);
    }

    #[test]
    fn bound_model_display_mtime_cache_hit_and_miss() {
        let _lock = crate::HOME_LOCK.lock();
        let home = HomeGuard::new();
        write_library(home.home(), BOUND_LIB);
        assert_eq!(
            bound_model_display("kimi-code").as_deref(),
            Some("kimi-for-coding")
        );
        // 缓存命中:库文件未变,第二次调用同值(mtime + 路径一致)
        assert_eq!(
            bound_model_display("kimi-code").as_deref(),
            Some("kimi-for-coding")
        );
        // mtime miss:改写库文件(mtime 前进)后缓存失效重算,读到新模型名
        let path = home.home().join(".kaya").join("model-library.json");
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        let mut after = before;
        // 粗粒度 mtime 文件系统上连写可能拿到同一时间戳,最多等 50 次
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            write_library(
                home.home(),
                &BOUND_LIB.replace("kimi-for-coding", "kimi-next"),
            );
            after = std::fs::metadata(&path).unwrap().modified().unwrap();
            if after != before {
                break;
            }
        }
        assert!(after != before, "fixture: mtime 必须可分辨");
        assert_eq!(
            bound_model_display("kimi-code").as_deref(),
            Some("kimi-next"),
            "库文件变更必须让缓存失效重算"
        );
    }

    // ---- 全量目录投影(2026-10-19 全量模型目录 Task 8;spec §6)----

    /// 投影 fixture 的端点切片形态(spec §5.2 的切片口径)。
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Slice {
        /// `provider.anthropic`(启用)。
        Anthropic,
        /// `provider.openai`,wire = "chat"。
        OpenAiChat,
        /// `provider.openai`,wire = "responses"。
        OpenAiResponses,
        /// `provider.openai`,wire = "both"(原生 chat + responses 两条切片)。
        OpenAiBoth,
        /// `provider.chat`(OpenAI 兼容 chat-completions 端点)。
        Chat,
    }

    /// 投影 fixture:provider + 启用模型。模型 protocols 按切片归属派生
    /// (anthropic 切片 → "anthropic";openai 族切片 → "openai";chat 端点
    /// → "chat";生产 upsert 的归属记录同口径),slug 走 `derive_slug`
    /// 定格(与 `entry()` 同一闸)。需要「模型不覆盖协议 / 停用 / 元数据」
    /// 的用例在返回值上直接改。
    fn provider(id: &str, name: &str, model_ids: &[&str], slices: &[Slice]) -> ModelProvider {
        let mut protocols: Vec<&str> = Vec::new();
        for s in slices {
            let p = match s {
                Slice::Anthropic => "anthropic",
                Slice::OpenAiChat | Slice::OpenAiResponses | Slice::OpenAiBoth => "openai",
                Slice::Chat => "chat",
            };
            if !protocols.contains(&p) {
                protocols.push(p);
            }
        }
        let mut models: Vec<ProviderModel> = model_ids
            .iter()
            .map(|m| model_fixture(m, &protocols))
            .collect();
        let mut taken = HashSet::new();
        for m in &mut models {
            m.slug = derive_slug(&m.id, id, &taken);
            if let Some(s) = &m.slug {
                taken.insert(s.clone());
            }
        }
        let mut out = ModelProvider {
            id: id.into(),
            name: name.into(),
            preset_id: None,
            chat: None,
            anthropic: None,
            openai: None,
            auth_kind: None,
            legacy_entry_id: None,
            models,
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: std::collections::BTreeMap::new(),
        };
        for s in slices {
            match s {
                Slice::Anthropic => {
                    out.anthropic = Some(ProviderEndpointV2 {
                        base_url: format!("https://{id}.example/anthropic"),
                        wire: "chat".into(),
                        enabled: true,
                    });
                }
                Slice::OpenAiChat | Slice::OpenAiResponses | Slice::OpenAiBoth => {
                    out.openai = Some(ProviderEndpointV2 {
                        base_url: format!("https://{id}.example/v1"),
                        wire: match s {
                            Slice::OpenAiResponses => "responses",
                            Slice::OpenAiBoth => "both",
                            _ => "chat",
                        }
                        .into(),
                        enabled: true,
                    });
                }
                Slice::Chat => {
                    out.chat = Some(ChatEndpointV2 {
                        base_url: format!("https://{id}.example/chat"),
                        reasoning_model: None,
                        thinking: "auto".into(),
                        max_context_messages: None,
                        enabled: true,
                    });
                }
            }
        }
        out
    }

    /// 凭据就绪集合 fixture(投影只消费 provider id 的布尔成员资格)。
    fn ready_set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn projection_includes_all_providers_in_bucket_order() {
        let providers = vec![
            provider("p_aaaa0001", "Bound", &["b1"], &[Slice::Anthropic]),
            provider("p_aaaa0002", "Other", &["o1"], &[Slice::Anthropic]),
            provider("p_aaaa0003", "ChatOnly", &["c1"], &[Slice::Chat]),
        ];
        let ready = ready_set(&["p_aaaa0001", "p_aaaa0002", "p_aaaa0003"]);
        let rows = project_catalog_rows(
            &providers,
            "claude-code",
            "p_aaaa0001",
            "b1",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert_eq!(rows.len(), 2); // claude 不消费 chat-only
        assert_eq!(rows[0].alias, "kaya/b1");
        assert_eq!(rows[0].priority, 0);
        assert_eq!(rows[1].display, "Other (o1)");
        assert_eq!(rows[1].priority, 1);
        assert!(rows.iter().all(|r| r.adapter.is_none()));
    }

    #[test]
    fn projection_for_codex_includes_chat_only_with_adapter_bucket() {
        let providers = vec![
            provider("p_aaaa0001", "Bound", &["b1"], &[Slice::OpenAiResponses]),
            provider("p_aaaa0002", "ChatOnly", &["c1"], &[Slice::Chat]),
        ];
        let ready = ready_set(&["p_aaaa0001", "p_aaaa0002"]);
        let rows = project_catalog_rows(
            &providers,
            "codex",
            "p_aaaa0001",
            "b1",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].alias, "kaya/b1");
        assert_eq!(rows[0].priority, 0);
        assert!(
            rows[0].adapter.is_none(),
            "原生 Responses 切片行不带适配标记"
        );
        assert_eq!(rows[1].alias, "kaya/c1");
        assert_eq!(rows[1].priority, 2);
        assert_eq!(rows[1].adapter.as_deref(), Some("responses_to_chat"));
    }

    #[test]
    fn projection_counts_only_actual_inclusions_for_each_provider() {
        let providers = vec![
            provider("p_a", "A", &["a1"], &[Slice::Anthropic]),
            provider("p_b", "B", &["b1"], &[Slice::Anthropic]),
            provider("p_empty", "Empty", &[], &[Slice::Anthropic]),
        ];
        let ready = ready_set(&["p_a", "p_b", "p_empty"]);
        let gate = CredentialGate::authoritative(&ready);
        let (_, full) =
            project_catalog_rows_with_diag(&providers, "claude-code", "p_a", "a1", &gate, false);
        assert_eq!(full.included, 2);
        assert_eq!(
            full.included_by_provider,
            BTreeMap::from([("p_a".into(), 1), ("p_b".into(), 1)])
        );
        let (_, scoped) =
            project_catalog_rows_with_diag(&providers, "claude-code", "p_a", "a1", &gate, true);
        assert_eq!(scoped.included, 1);
        assert_eq!(
            scoped.included_by_provider,
            BTreeMap::from([("p_a".into(), 1)])
        );
        assert!(scoped.excluded.is_empty());
        let mut changed = scoped.clone();
        changed.included_by_provider = BTreeMap::from([("p_b".into(), 1)]);
        assert!(
            !projection_diag_equal(&scoped, &changed),
            "same global count must still refresh on provider changes"
        );
    }

    #[test]
    fn only_bound_model_yields_single_row() {
        let providers = vec![provider(
            "p_aaaa0001",
            "Bound",
            &["b1", "b2"],
            &[Slice::Anthropic],
        )];
        let ready = ready_set(&["p_aaaa0001"]);
        let rows = project_catalog_rows(
            &providers,
            "claude-code",
            "p_aaaa0001",
            "b1",
            &CredentialGate::authoritative(&ready),
            true,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].alias, "kaya/b1");
        assert_eq!(rows[0].priority, 0);
    }

    #[test]
    fn only_bound_model_with_unqualified_bound_model_yields_empty() {
        // 绑定模型停用 → 唯一一行也不成立(调用方据此按 Revoke 处理)
        let mut providers = vec![provider(
            "p_aaaa0001",
            "Bound",
            &["b1", "b2"],
            &[Slice::Anthropic],
        )];
        providers[0].models[0].enabled = false;
        let ready = ready_set(&["p_aaaa0001"]);
        let rows = project_catalog_rows(
            &providers,
            "claude-code",
            "p_aaaa0001",
            "b1",
            &CredentialGate::authoritative(&ready),
            true,
        );
        assert!(rows.is_empty(), "绑定模型不合格时不落任何行: {rows:?}");
    }

    /// 桶序 + 桶内排序:绑定模型永远第一(哪怕同 provider 里有 id 更小的
    /// 模型 / provider 名排序更靠前),其余按 (provider_name, model_id)。
    #[test]
    fn projection_orders_buckets_and_keeps_bound_model_first() {
        let providers = vec![
            provider("p_aaaa0001", "Zulu", &["a0", "b1"], &[Slice::Anthropic]),
            provider("p_aaaa0002", "Beta", &["x1"], &[Slice::Anthropic]),
            provider("p_aaaa0003", "Alpha", &["a2", "a1"], &[Slice::Anthropic]),
        ];
        let ready = ready_set(&["p_aaaa0001", "p_aaaa0002", "p_aaaa0003"]);
        let rows = project_catalog_rows(
            &providers,
            "claude-code",
            "p_aaaa0001",
            "b1",
            &CredentialGate::authoritative(&ready),
            false,
        );
        let aliases: Vec<&str> = rows.iter().map(|r| r.alias.as_str()).collect();
        assert_eq!(
            aliases,
            vec!["kaya/b1", "kaya/a0", "kaya/a1", "kaya/a2", "kaya/x1"]
        );
        let priorities: Vec<u8> = rows.iter().map(|r| r.priority).collect();
        assert_eq!(priorities, vec![0, 0, 1, 1, 1]);
    }

    #[test]
    fn projection_excludes_disabled_models_and_providers_without_credentials() {
        let mut providers = vec![
            provider("p_aaaa0001", "Bound", &["b1", "b2"], &[Slice::Anthropic]),
            provider("p_aaaa0002", "NoCreds", &["n1"], &[Slice::Anthropic]),
            provider("p_aaaa0003", "NoEndpoint", &["e1"], &[]),
        ];
        providers[0].models[1].enabled = false; // b2 停用
        let ready = ready_set(&["p_aaaa0001", "p_aaaa0003"]);
        let rows = project_catalog_rows(
            &providers,
            "claude-code",
            "p_aaaa0001",
            "b1",
            &CredentialGate::authoritative(&ready),
            false,
        );
        let aliases: Vec<&str> = rows.iter().map(|r| r.alias.as_str()).collect();
        assert_eq!(
            aliases,
            vec!["kaya/b1"],
            "停用模型 / 无凭据 provider / 无端点 provider 一律不进候选: {aliases:?}"
        );
    }

    #[test]
    fn projection_skips_models_outside_protocol_coverage() {
        // anthropic 切片但模型显式声明只服务 openai → claude 候选不含它
        let mut providers = vec![provider(
            "p_aaaa0001",
            "Bound",
            &["b1"],
            &[Slice::Anthropic],
        )];
        providers[0].models[0].protocols = vec!["openai".into()];
        let ready = ready_set(&["p_aaaa0001"]);
        let rows = project_catalog_rows(
            &providers,
            "claude-code",
            "p_aaaa0001",
            "b1",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert!(rows.is_empty(), "协议不覆盖的模型不进候选: {rows:?}");

        // codex 的适配行同样受覆盖闸约束:chat-only provider 的模型声明
        // 只服务 anthropic → 不进适配桶
        let mut providers = vec![
            provider("p_aaaa0001", "Bound", &["b1"], &[Slice::OpenAiResponses]),
            provider("p_aaaa0002", "ChatOnly", &["c1"], &[Slice::Chat]),
        ];
        providers[1].models[0].protocols = vec!["anthropic".into()];
        let ready = ready_set(&["p_aaaa0001", "p_aaaa0002"]);
        let rows = project_catalog_rows(
            &providers,
            "codex",
            "p_aaaa0001",
            "b1",
            &CredentialGate::authoritative(&ready),
            false,
        );
        let aliases: Vec<&str> = rows.iter().map(|r| r.alias.as_str()).collect();
        assert_eq!(aliases, vec!["kaya/b1"]);
    }

    /// 精确协议口径(spec §5.2):chat 入站的 agent 不消费 responses-only
    /// provider;codex 的 wire=both 是原生 Responses(不进适配桶),
    /// openai(wire=chat)与 provider.chat 一样经适配。
    #[test]
    fn projection_splits_exact_protocols_for_chat_agents_and_codex() {
        let providers = vec![
            provider("p_aaaa0001", "Bound", &["b1"], &[Slice::Chat]),
            provider(
                "p_aaaa0002",
                "ResponsesOnly",
                &["r1"],
                &[Slice::OpenAiResponses],
            ),
        ];
        let ready = ready_set(&["p_aaaa0001", "p_aaaa0002"]);
        for agent in ["kimi-code", "opencode"] {
            let rows = project_catalog_rows(
                &providers,
                agent,
                "p_aaaa0001",
                "b1",
                &CredentialGate::authoritative(&ready),
                false,
            );
            let aliases: Vec<&str> = rows.iter().map(|r| r.alias.as_str()).collect();
            assert_eq!(
                aliases,
                vec!["kaya/b1"],
                "{agent}: responses-only provider 不服务 chat 入站"
            );
            assert!(
                rows.iter().all(|r| r.adapter.is_none()),
                "{agent} 无适配形态"
            );
        }

        let providers = vec![
            provider("p_aaaa0001", "Bound", &["b1"], &[Slice::OpenAiResponses]),
            provider("p_aaaa0002", "Both", &["t1"], &[Slice::OpenAiBoth]),
            provider("p_aaaa0003", "WireChat", &["w1"], &[Slice::OpenAiChat]),
        ];
        let ready = ready_set(&["p_aaaa0001", "p_aaaa0002", "p_aaaa0003"]);
        let rows = project_catalog_rows(
            &providers,
            "codex",
            "p_aaaa0001",
            "b1",
            &CredentialGate::authoritative(&ready),
            false,
        );
        let got: Vec<(&str, u8, Option<&str>)> = rows
            .iter()
            .map(|r| (r.alias.as_str(), r.priority, r.adapter.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("kaya/b1", 0, None),
                ("kaya/t1", 1, None),
                ("kaya/w1", 2, Some("responses_to_chat")),
            ]
        );
    }

    #[test]
    fn projection_rows_carry_model_metadata_and_vision_tristate() {
        let mut providers = vec![provider(
            "p_aaaa0001",
            "Bound",
            &["b1"],
            &[Slice::Anthropic],
        )];
        providers[0].models[0].context_window = Some(128_000);
        providers[0].models[0].max_output_tokens = Some(8_192);
        providers[0].models[0].vision = Some("on".into());
        let ready = ready_set(&["p_aaaa0001"]);
        let rows = project_catalog_rows(
            &providers,
            "claude-code",
            "p_aaaa0001",
            "b1",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert_eq!(rows[0].context_window, Some(128_000));
        assert_eq!(rows[0].max_output_tokens, Some(8_192));
        assert!(rows[0].vision, "\"on\" → true");
        // 三态收敛与网关目录行同口径(gateway_tauri::catalog_row_meta):
        // 只有显式 "off" 算否,"auto" / 缺省按「声明可能支持」
        providers[0].models[0].vision = Some("off".into());
        let rows = project_catalog_rows(
            &providers,
            "claude-code",
            "p_aaaa0001",
            "b1",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert!(!rows[0].vision, "\"off\" → false");
        providers[0].models[0].vision = None;
        let rows = project_catalog_rows(
            &providers,
            "claude-code",
            "p_aaaa0001",
            "b1",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert!(rows[0].vision, "缺省 → true(与网关目录行同口径)");
    }

    /// 2026-10-21(上下文窗口修复,review I1):库里 `context_window` 为
    /// None 的模型,投影时按目录回填(mergeMissing —— 库值 / 用户手填
    /// 优先,仅内存不回写库)—— **存量安装**(上版就配好的 provider)无需
    /// 手动刷新即可让 agent 配置拿到正确窗口,经 `kimi_models_covers` 五维
    /// 比对一次性自愈重写。
    #[test]
    fn projection_backfills_context_window_from_catalog_when_library_is_none() {
        let mut providers = vec![provider(
            "p_aaaa0001",
            "Kimi",
            &["kimi-for-coding"],
            &[Slice::OpenAiBoth],
        )];
        providers[0].preset_id = Some("kimi-code-plan-cn".into());
        let expected = kaya_core::catalog::find("kimi-code-plan-cn")
            .and_then(|p| p.context_window_for_model("kimi-for-coding"))
            .expect("目录应带窗口值");
        let expected_output = kaya_core::catalog::find("kimi-code-plan-cn")
            .and_then(|p| p.max_output_for_model("kimi-for-coding"))
            .expect("目录应带输出上限");
        let ready = ready_set(&["p_aaaa0001"]);
        let rows = project_catalog_rows(
            &providers,
            "kimi-code",
            "p_aaaa0001",
            "kimi-for-coding",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert_eq!(rows[0].context_window, Some(expected), "None 由目录回填");
        assert_eq!(
            rows[0].max_output_tokens,
            Some(expected_output),
            "None 的输出上限同口径由目录回填(2026-10-21 review 阻塞修复)"
        );

        // mergeMissing:用户手填 / 库里的值优先,不被目录值覆盖。
        providers[0].models[0].context_window = Some(123_456);
        providers[0].models[0].max_output_tokens = Some(4_096);
        let rows = project_catalog_rows(
            &providers,
            "kimi-code",
            "p_aaaa0001",
            "kimi-for-coding",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert_eq!(rows[0].context_window, Some(123_456), "库值优先");
        assert_eq!(rows[0].max_output_tokens, Some(4_096), "库里的输出上限优先");
    }

    #[test]
    fn projection_capabilities_derive_effective_image_capability() {
        let catalog = kaya_core::catalog::find("deepseek").expect("目录应含 deepseek");
        for (model_id, vision, expected) in [
            ("deepseek-v4-flash", "auto", true),
            ("deepseek-v4-pro", "auto", false),
            ("nonexistent-model-xyz", "auto", false),
            ("deepseek-v4-flash", "off", false),
        ] {
            let mut model = model_fixture(model_id, &["openai"]);
            model.vision = Some(vision.into());
            model.capabilities = vec!["image_in".into(), "video_in".into(), "audio_in".into()];
            let caps = projection_capabilities(&model, Some(catalog));
            assert_eq!(
                caps.iter().any(|c| c == "image_in"),
                expected,
                "{model_id} vision={vision}: {caps:?}"
            );
            assert_eq!(caps.iter().filter(|c| *c == "image_in").count() <= 1, true);
            assert!(caps.iter().any(|c| c == "video_in"), "{caps:?}");
            assert!(caps.iter().any(|c| c == "audio_in"), "{caps:?}");
            assert!(caps.iter().any(|c| c == "tool_use"), "{caps:?}");
        }
    }

    /// 2026-10-22(Thinking Effort 可见性):投影的 kimi capabilities 在
    /// 「目录 reasoning = true 且库行无显式声明」时追加 thinking —— 存量
    /// 安装(上版就配好的 provider)无需手动刷新即可让 kimi 拿到思考能力
    /// 声明,经 `kimi_models_covers` 五维比对一次性自愈重写;显式声明
    /// 不重复追加。
    #[test]
    fn projection_capabilities_include_thinking_from_catalog() {
        let mut providers = vec![provider(
            "p_aaaa0001",
            "Kimi",
            &["kimi-for-coding"],
            &[Slice::OpenAiBoth],
        )];
        providers[0].preset_id = Some("kimi-code-plan-cn".into());
        let ready = ready_set(&["p_aaaa0001"]);
        let rows = project_catalog_rows(
            &providers,
            "kimi-code",
            "p_aaaa0001",
            "kimi-for-coding",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert!(
            rows[0].capabilities.iter().any(|c| c == "thinking"),
            "目录 reasoning=true → 投影 capabilities 含 thinking"
        );
        assert!(
            rows[0].capabilities.iter().any(|c| c == "tool_use"),
            "tool_use 恒在"
        );
        // 显式声明不重复追加(去重)。
        providers[0].models[0].capabilities = vec!["thinking".to_string()];
        let rows = project_catalog_rows(
            &providers,
            "kimi-code",
            "p_aaaa0001",
            "kimi-for-coding",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert_eq!(
            rows[0]
                .capabilities
                .iter()
                .filter(|c| *c == "thinking")
                .count(),
            1,
            "显式声明 + 目录兜底不得重复"
        );
    }

    /// 2026-10-24:投影行携带**有效思考档位**(显式声明 → 目录蒸馏),
    /// 四家 apply 与 covers 都消费它。
    #[test]
    fn projection_carries_effective_thinking_efforts() {
        let mut providers = vec![provider(
            "p_aaaa0001",
            "Kimi",
            &["kimi-for-coding"],
            &[Slice::OpenAiBoth],
        )];
        providers[0].preset_id = Some("kimi-code-plan-cn".into());
        let expected = kaya_core::catalog::find("kimi-code-plan-cn")
            .map(|p| p.thinking_efforts_for_model("kimi-for-coding"))
            .unwrap_or_default();
        assert!(!expected.is_empty(), "目录应带档位值(前置)");
        let ready = ready_set(&["p_aaaa0001"]);
        let rows = project_catalog_rows(
            &providers,
            "kimi-code",
            "p_aaaa0001",
            "kimi-for-coding",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert_eq!(rows[0].thinking_efforts, expected, "未声明时取目录蒸馏");
        assert_eq!(rows[0].thinking_default, None, "未声明默认档");

        // 显式声明压过目录;默认档落在集合内才透传。
        providers[0].models[0].thinking_efforts = vec!["low".into(), "medium".into()];
        providers[0].models[0].thinking_default = Some("medium".into());
        let rows = project_catalog_rows(
            &providers,
            "kimi-code",
            "p_aaaa0001",
            "kimi-for-coding",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert_eq!(rows[0].thinking_efforts, vec!["low", "medium"]);
        assert_eq!(rows[0].thinking_default.as_deref(), Some("medium"));

        // 思考能力无效 → 档位为空(不支持思考的模型没有档位)。
        providers[0].models[0].thinking = Some(false);
        let rows = project_catalog_rows(
            &providers,
            "kimi-code",
            "p_aaaa0001",
            "kimi-for-coding",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert!(rows[0].thinking_efforts.is_empty());
        assert_eq!(
            rows[0].thinking_default, None,
            "档位清空后默认档必须一并清掉(否则写进 agent 的默认档无人认)"
        );
    }

    /// 2026-10-22 review:显式关闭思考(`thinking = false`)必须压过
    /// 目录蒸馏**与**词表 —— 否则用户关了思考,kimi 条目里仍声明
    /// thinking(控件状态与实际行为相反)。
    #[test]
    fn projection_respects_explicit_thinking_disabled() {
        let mut providers = vec![provider(
            "p_aaaa0002",
            "Kimi",
            &["kimi-for-coding"],
            &[Slice::OpenAiBoth],
        )];
        providers[0].preset_id = Some("kimi-code-plan-cn".into());
        // 词表里留着 thinking(在线发现预填的旧值)→ 显式关闭必须摘掉。
        providers[0].models[0].capabilities = vec!["thinking".to_string()];
        providers[0].models[0].thinking = Some(false);
        let ready = ready_set(&["p_aaaa0002"]);
        let rows = project_catalog_rows(
            &providers,
            "kimi-code",
            "p_aaaa0002",
            "kimi-for-coding",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert!(
            !rows[0].capabilities.iter().any(|c| c == "thinking"),
            "显式 thinking=false 不得在投影里出现 thinking: {:?}",
            rows[0].capabilities
        );
        assert!(
            rows[0].capabilities.iter().any(|c| c == "tool_use"),
            "tool_use 恒在"
        );
    }

    /// 2026-10-22 review S1-2:目录反查(`catalog_provider_for`)是 provider
    /// 级的重活 —— 走 base_url 反查时要对整份目录逐条归一化(内含
    /// `Url::parse`,单次约 200-400 次 URL 解析)。投影路径**每个 provider
    /// 只反查一次**,不得逐模型重复。
    #[test]
    fn projection_looks_up_catalog_once_per_provider() {
        let providers = vec![
            provider(
                "p_aaaa0001",
                "Bound",
                &["b1", "b2", "b3"],
                &[Slice::Anthropic],
            ),
            provider("p_aaaa0002", "Other", &["o1", "o2"], &[Slice::Anthropic]),
        ];
        let ready = ready_set(&["p_aaaa0001", "p_aaaa0002"]);
        crate::model_discovery::reset_catalog_provider_lookup_count();
        let (rows, _diag) = project_catalog_rows_with_diag(
            &providers,
            "claude-code",
            "p_aaaa0001",
            "b1",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert_eq!(rows.len(), 5, "5 个模型行都进投影");
        assert_eq!(
            crate::model_discovery::catalog_provider_lookup_count(),
            2,
            "每个 provider 只反查一次目录条目(逐模型反查 = 热路径放大一个数量级)"
        );
    }

    #[test]
    fn projection_unknown_agent_yields_no_rows() {
        let providers = vec![provider(
            "p_aaaa0001",
            "Bound",
            &["b1"],
            &[Slice::Anthropic],
        )];
        let ready = ready_set(&["p_aaaa0001"]);
        let rows = project_catalog_rows(
            &providers,
            "future-agent",
            "p_aaaa0001",
            "b1",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert!(rows.is_empty());
    }

    // ---- 投影诊断(2026-10-20 批次一 Task 5,spec §5.1)----

    /// 四 reason + 1 全接入:四种 reason 各一 + 一条全接入 → included=2
    /// (绑定 provider 行 + 全接入 provider 行)、excluded 四条各踩一种 reason。
    /// credential_ready 含**本地端点免 key** provider —— 锁
    /// `gateway_tauri::credential_ready_of` 的 is_local_base_url 放行边界
    /// 不回归。
    #[test]
    fn projection_diag_emits_four_reasons_and_local_endpoint_credential() {
        // 绑定 provider:全接入,绑 b1,claude 入站。
        let bound = provider("p_bound", "Bound", &["b1"], &[Slice::Anthropic]);
        // NoCredentialReason:provider 凭据不在 ready 集合。
        let no_cred = provider("p_no_cred", "NoCred", &["n1"], &[Slice::Anthropic]);
        // ModelDisabledReason:provider 在 ready 集合,但模型停用。
        let mut disabled = provider(
            "p_disabled",
            "DisabledProvider",
            &["d1"],
            &[Slice::Anthropic],
        );
        disabled.models[0].enabled = false;
        // ProtocolNotCoveredReason:provider 在 ready 集合,模型声明只服务 openai
        // → 不进 claude 候选。其它 provider 共享 anthropic 切片,但模型
        // protocols 锁死 openai。
        let mut proto = provider("p_proto", "ProtoProvider", &["p1"], &[Slice::Anthropic]);
        proto.models[0].protocols = vec!["openai".into()];
        // NoProtocolSliceReason:provider 在 ready 集合,但无任何端点切片
        // → slice_kind 直接 None(`slices = []`)。
        let no_slice = provider("p_no_slice", "NoSlice", &["ns1"], &[]);
        // 全接入 provider:本机端点(`http://localhost:11434/v1`)免 key,锁
        // 既有 `credential_ready_of` is_local_base_url 放行边界。
        let mut local = provider("p_local", "LocalOllama", &["l1"], &[Slice::Anthropic]);
        local.anthropic = Some(crate::model_library::ProviderEndpointV2 {
            base_url: "http://localhost:11434/anthropic".to_string(),
            wire: "chat".into(),
            enabled: true,
        });
        // 让本地 provider 的 base_url 命中 is_local_base_url(spec §5.3):
        // openai 切片 base_url 改本地 → 行能进 projection。
        local.openai = Some(crate::model_library::ProviderEndpointV2 {
            base_url: "http://localhost:11434/v1".to_string(),
            wire: "chat".into(),
            enabled: true,
        });

        let providers = vec![
            bound.clone(),
            no_cred.clone(),
            disabled.clone(),
            proto.clone(),
            no_slice.clone(),
            local.clone(),
        ];
        // ready:含绑定 / 停用 / 协议不覆盖 / 无切片 / 本地 provider —— 唯
        // 一不在集合的是 NoCred(踩 CredentialNotReady)。
        let mut ready = HashSet::new();
        ready.insert(bound.id.clone());
        ready.insert(disabled.id.clone());
        ready.insert(proto.id.clone());
        ready.insert(no_slice.id.clone());
        ready.insert(local.id.clone());

        let (_rows, diag) = project_catalog_rows_with_diag(
            &providers,
            "claude-code",
            &bound.id,
            "b1",
            &CredentialGate::authoritative(&ready),
            false,
        );
        // included=2:绑定(bound.b1)+ 全接入(local.l1)。
        assert_eq!(diag.included, 2, "diag.included: {diag:?}");
        assert_eq!(diag.excluded.len(), 4, "四条 excluded: {diag:?}");
        // 四 reason 各一 + provider_name / model_id 携带。
        let by_reason = |r: ProjectionExclusionReason| -> Vec<&ProjectionExclusion> {
            diag.excluded.iter().filter(|e| e.reason == r).collect()
        };
        assert_eq!(
            by_reason(ProjectionExclusionReason::CredentialNotReady).len(),
            1
        );
        assert_eq!(by_reason(ProjectionExclusionReason::ModelDisabled).len(), 1);
        assert_eq!(
            by_reason(ProjectionExclusionReason::ProtocolNotCovered).len(),
            1
        );
        assert_eq!(
            by_reason(ProjectionExclusionReason::NoProtocolSlice).len(),
            1
        );
        // model_id 与 provider_id 与 reason 的对应关系。
        let cred = by_reason(ProjectionExclusionReason::CredentialNotReady)
            .into_iter()
            .find(|e| e.provider_id == no_cred.id)
            .expect("CredentialNotReady 应是 no_cred.n1");
        assert_eq!(cred.model_id, "n1");
        assert_eq!(cred.provider_name, "NoCred");
        let dis = by_reason(ProjectionExclusionReason::ModelDisabled)
            .into_iter()
            .find(|e| e.provider_id == disabled.id)
            .expect("ModelDisabled 应是 disabled.d1");
        assert_eq!(dis.model_id, "d1");
        let pro = by_reason(ProjectionExclusionReason::ProtocolNotCovered)
            .into_iter()
            .find(|e| e.provider_id == proto.id)
            .expect("ProtocolNotCovered 应是 proto.p1");
        assert_eq!(pro.model_id, "p1");
        let ns = by_reason(ProjectionExclusionReason::NoProtocolSlice)
            .into_iter()
            .find(|e| e.provider_id == no_slice.id)
            .expect("NoProtocolSlice 应是 no_slice.ns1");
        assert_eq!(ns.model_id, "ns1");
    }

    /// 全接入场景(全 provider 在 ready + 协议覆盖 + 模型启用 + 有切片)→
    /// excluded 必空、included 与投影行数一致。锁「无排除时不产出空 excluded
    /// 列表的误报」边界。
    #[test]
    fn projection_diag_empty_when_all_included() {
        let providers = vec![
            provider("p_aaaa0001", "A", &["a1"], &[Slice::Anthropic]),
            provider("p_aaaa0002", "B", &["b1"], &[Slice::Anthropic]),
        ];
        let ready = ready_set(&["p_aaaa0001", "p_aaaa0002"]);
        let (rows, diag) = project_catalog_rows_with_diag(
            &providers,
            "claude-code",
            "p_aaaa0001",
            "a1",
            &CredentialGate::authoritative(&ready),
            false,
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(diag.included, 2);
        assert!(diag.excluded.is_empty(), "全接入 excluded 应空: {diag:?}");
    }

    /// 2026-10-21(review I1)回归:**网关未运行**(凭据状态未知)时投影诊断
    /// **不得**断言「凭据未就绪」—— 凭据从未被检查过,说「没有凭据」是
    /// 事实性错误(用户在默认配置下会看到「MiniMax(凭据未就绪)」而他的
    /// key 明明在库里)。
    ///
    /// 断言三件事:
    /// 1. excluded 里**没有** `CredentialNotReady`;
    /// 2. 诊断带 `authoritative = false`(wire 上明示「不权威」,消费方
    ///    不得把「没记排除」读成「已接入」);
    /// 3. 行准入仍保守:未核验 provider 一行不进候选(不写无法担保的行)。
    #[test]
    fn projection_diag_makes_no_credential_claim_when_gateway_not_running() {
        let providers = vec![
            provider("p_bound", "Bound", &["b1"], &[Slice::Anthropic]),
            provider("p_other", "Other", &["o1"], &[Slice::Anthropic]),
        ];
        // 网关未运行 → 快照的凭据集合是 `None`(凭据状态未知);绑定
        // provider 的凭据刚核验过(has_credential = true)。
        let (_rows, diag) = project_for_agent(
            &providers,
            "claude-code",
            "p_bound",
            "b1",
            &None,
            true,
            false,
        );
        assert!(
            !diag.authoritative,
            "凭据状态未知时诊断必须标记为不权威: {diag:?}"
        );
        assert!(
            !diag
                .excluded
                .iter()
                .any(|e| e.reason == ProjectionExclusionReason::CredentialNotReady),
            "凭据从未被检查过,不得断言 CredentialNotReady: {diag:?}"
        );
        // 行准入保守:未核验的 provider 一行不进候选。
        assert_eq!(diag.included, 1, "只放行已核验的绑定 provider: {diag:?}");
    }

    /// 2026-10-21(review I1)对照面:**网关在跑**(凭据判定权威)时,集合外
    /// 的 provider 仍照旧记 `CredentialNotReady` —— 权威判定下的这条断言
    /// 是**真的**(凭据确实被检查过),不能被 I1 的修复误伤。
    #[test]
    fn projection_diag_still_claims_credential_when_authoritative() {
        let providers = vec![
            provider("p_bound", "Bound", &["b1"], &[Slice::Anthropic]),
            provider("p_other", "Other", &["o1"], &[Slice::Anthropic]),
        ];
        let ready = ready_set(&["p_bound"]);
        let (_rows, diag) = project_for_agent(
            &providers,
            "claude-code",
            "p_bound",
            "b1",
            &Some(ready),
            true,
            false,
        );
        assert!(diag.authoritative, "网关在跑 → 判定权威: {diag:?}");
        assert!(
            diag.excluded
                .iter()
                .any(|e| e.reason == ProjectionExclusionReason::CredentialNotReady),
            "权威判定下集合外仍记 CredentialNotReady: {diag:?}"
        );
    }

    /// 投影诊断 wire 序列化键名:snake_case(snake_case 输出与 Rust 端约定
    /// 一致;前端 lib/gateway.ts 镜像同形态)。
    #[test]
    fn projection_diag_serializes_snake_case() {
        let excl = ProjectionExclusion {
            provider_id: "p_a".into(),
            provider_name: "A".into(),
            model_id: "m1".into(),
            reason: ProjectionExclusionReason::CredentialNotReady,
        };
        let v = serde_json::to_value(&excl).unwrap();
        assert_eq!(v["reason"], "credential_not_ready");
        assert_eq!(v["provider_id"], "p_a");
        assert_eq!(v["model_id"], "m1");
        let diag = ProjectionDiag {
            included_by_provider: BTreeMap::from([("p_a".into(), 1)]),
            included: 1,
            excluded: vec![excl],
            authoritative: true,
        };
        let v = serde_json::to_value(&diag).unwrap();
        assert_eq!(v["included"], 1);
        assert!(v.get("excluded").is_some());
        // 2026-10-21(review I1):权威性标志上 wire —— 消费方据此判断
        // 「没记排除」能不能读成「已接入」。
        assert_eq!(v["authoritative"], true);
    }

    #[test]
    fn projection_diag_provider_rename_is_a_change() {
        let before = ProjectionDiag {
            included_by_provider: BTreeMap::new(),
            included: 0,
            authoritative: true,
            excluded: vec![ProjectionExclusion {
                provider_id: "p_1".into(),
                provider_name: "Before".into(),
                model_id: "m".into(),
                reason: ProjectionExclusionReason::CredentialNotReady,
            }],
        };
        let mut after = before.clone();
        after.excluded[0].provider_name = "After".into();
        assert!(!projection_diag_equal(&before, &after));
    }

    /// 2026-10-21 review Important-2(b):绑定目标不可解析时 `sync_agent`
    /// 在 `record_projection_diag` **之前**早退 —— 描述已删 provider 的
    /// 陈旧诊断必须随绑定一并摘除,否则 `gateway_get_status` 把一条已失效
    /// 的诊断挂到进程结束。注册表是进程级全局,测试用唯一 agent id 避开
    /// 并行用例的交叉污染。
    #[test]
    fn sync_unresolvable_target_clears_stale_projection_diag() {
        let mut f = fixture();
        let agent = "test-diag-unresolvable";
        record_projection_diag(
            agent,
            ProjectionDiag {
                included_by_provider: Default::default(),
                included: 42,
                excluded: Vec::new(),
                authoritative: true,
            },
        );
        assert!(all_projection_diags().contains_key(agent));
        let binding = Binding {
            provider_id: "p_dead0000".to_string(),
            model_id: Some("m_dead".to_string()),
            via_gateway: Some(true),
            kaya_managed: None,
            only_bound_model: false,
            global_takeover: false,
            legacy: false,
        };
        let (action, _warnings, cleared, _via, _managed) = sync_agent(
            agent,
            &f.home,
            &[],
            &None,
            &binding,
            &mut f.keys,
            agent_config::codex_catalog_covers,
            agent_config::codex_catalog_metadata_covers,
            None,
            false,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(cleared, "目标不可解析 → 返回清绑定");
        assert!(
            matches!(action, SyncAction::Unchanged | SyncAction::Unapplied),
            "{action:?}"
        );
        assert!(
            !all_projection_diags().contains_key(agent),
            "陈旧诊断随不可解析的绑定一并摘除"
        );
        // 摘除幂等:再清一次不 panic、无副作用。
        clear_projection_diag(agent);
    }

    /// 2026-10-21 review Important-2(a)对照面:读路径的悬空收敛
    /// (`reconcile_dangling_binding`)清绑定后同样摘除陈旧诊断 —— 该 agent
    /// 的 sync_agent 再也不会跑,诊断挂着就是陈尸。
    #[test]
    fn reconcile_dangling_binding_clears_stale_projection_diag() {
        let f = fixture();
        let agent = "test-diag-reconcile";
        record_projection_diag(
            agent,
            ProjectionDiag {
                included_by_provider: Default::default(),
                included: 7,
                excluded: Vec::new(),
                authoritative: false,
            },
        );
        let mut store = store_with(&[(agent, "m_deadbeef")]);
        let (changed, _warnings) =
            reconcile_dangling_binding(agent, &f.home, &[], &mut store).unwrap();
        assert!(changed, "悬空绑定必须被清掉");
        assert!(
            !all_projection_diags().contains_key(agent),
            "悬空收敛后陈旧诊断一并摘除"
        );
    }

    // ---- sync 编排接入全量候选(2026-10-19 全量模型目录 Task 9)----

    /// 绑定 provider 之外的 provider 只要在网关快照的 `credential_ready`
    /// 集合里,它的同协议模型就必须进入 claude-code 的 picker(全量目录的
    /// 端到端口径:project_catalog_rows → sync_agent → apply)。
    #[test]
    fn sync_claude_writes_all_anthropic_models_from_multiple_providers() {
        let mut f = fixture();
        let bound = entry(
            "p_aaaa0001",
            Some(ep("https://bound.example/anthropic", "b1")),
            None,
        );
        let other = entry(
            "p_aaaa0002",
            Some(ep("https://other.example/anthropic", "o1")),
            None,
        );
        f.keys.map.insert(api_key_name("p_aaaa0001"), "sk-b".into());
        f.keys.map.insert(api_key_name("p_aaaa0002"), "sk-o".into());
        let providers = vec![bound, other];
        let mut store = store_bound_via(&[("claude-code", &providers[0], true)]);
        let mut gw = gw_snapshot(19737, false, &["claude-code"]);
        gw.credential_ready = Some(providers.iter().map(|p| p.id.clone()).collect());
        let (outcomes, _) = sync_force(
            &mut f,
            &providers,
            &mut store,
            "claude-code",
            &GatewaySyncMode::Active(gw),
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Applied);
        let cfg: Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        let options = cfg["modelPicker"]["options"].as_array().unwrap();
        assert!(
            options.iter().any(|o| o["model"] == "kaya/b1"),
            "绑定模型行必须在: {options:?}"
        );
        assert!(
            options.iter().any(|o| o["model"] == "kaya/o1"),
            "其它 provider 的同协议候选必须进入 picker: {options:?}"
        );
    }

    #[test]
    fn sync_claude_context_projection_handles_multiple_providers_and_new_models() {
        let mut f = fixture();
        let mut bound = entry(
            "p_aaaa0001",
            Some(ep("https://bound.example/anthropic", "b1")),
            None,
        );
        let mut other = entry(
            "p_aaaa0002",
            Some(ep("https://other.example/anthropic", "o1")),
            None,
        );
        bound.models[0].context_window = Some(1_048_576);
        other.models[0].context_window = Some(1_000_000);
        f.keys.map.insert(api_key_name("p_aaaa0001"), "sk-b".into());
        f.keys.map.insert(api_key_name("p_aaaa0002"), "sk-o".into());
        let mut providers = vec![bound, other];
        let mut store = store_bound_via(&[("claude-code", &providers[0], true)]);
        let mut gw = gw_snapshot(19737, false, &["claude-code"]);
        gw.credential_ready = Some(providers.iter().map(|p| p.id.clone()).collect());

        let (first, _) = sync_force(
            &mut f,
            &providers,
            &mut store,
            "claude-code",
            &GatewaySyncMode::Active(gw.clone()),
        );
        assert_eq!(action_of(&first, "claude-code"), SyncAction::Applied);
        let picker_models = |f: &Fixture| {
            let cfg: Value = serde_json::from_str(&read_config(f, "claude-code")).unwrap();
            cfg["modelPicker"]["options"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|row| row["model"].as_str().map(str::to_string))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            picker_models(&f),
            vec!["kaya/b1[1m]", "kaya/o1[1m]"],
            "不同 provider 的 1M 模型必须使用各自元数据投影"
        );

        let (same, _) = sync_agents(
            &f.home,
            &providers,
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        assert_eq!(
            action_of(&same, "claude-code"),
            SyncAction::Unchanged,
            "重复同步不得因逻辑 alias 与 wire model 不同而反复重写"
        );

        let mut added = entry(
            "p_aaaa0003",
            Some(ep("https://added.example/anthropic", "n1")),
            None,
        );
        added.models[0].context_window = Some(200_000);
        f.keys.map.insert(api_key_name("p_aaaa0003"), "sk-n".into());
        providers.push(added);
        gw.credential_ready = Some(providers.iter().map(|p| p.id.clone()).collect());
        let (with_new_model, _) = sync_agents(
            &f.home,
            &providers,
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw.clone()),
            None,
        );
        assert_eq!(
            action_of(&with_new_model, "claude-code"),
            SyncAction::Applied
        );
        assert_eq!(
            picker_models(&f),
            vec!["kaya/b1[1m]", "kaya/o1[1m]", "kaya/n1"],
            "后续新增的非 1M 模型不得继承其它模型的 [1m]"
        );

        let launch: Value = serde_json::from_str(
            &std::fs::read_to_string(f.home.join(".kaya/agents/claude/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            launch["modelPicker"]["options"],
            serde_json::from_str::<Value>(&read_config(&f, "claude-code")).unwrap()["modelPicker"]
                ["options"],
            "新增模型后启动隔离 picker 必须与主配置同步"
        );
    }

    /// 快照的 `credential_ready` 是硬前提:不在集合里的 provider **一行不写**
    /// (保守跳过 —— 凭据不可担保的行广告出去只会 401)。
    #[test]
    fn sync_claude_skips_providers_without_attested_credentials() {
        let mut f = fixture();
        let bound = entry(
            "p_aaaa0001",
            Some(ep("https://bound.example/anthropic", "b1")),
            None,
        );
        let other = entry(
            "p_aaaa0002",
            Some(ep("https://other.example/anthropic", "o1")),
            None,
        );
        // 两个 provider 都有 keychain key;但快照只担保绑定 provider
        // (未运行 / 未推快照的保守形态)—— 其它 provider 必须被跳过。
        f.keys.map.insert(api_key_name("p_aaaa0001"), "sk-b".into());
        f.keys.map.insert(api_key_name("p_aaaa0002"), "sk-o".into());
        let providers = vec![bound, other];
        let mut store = store_bound_via(&[("claude-code", &providers[0], true)]);
        let gw = gw_snapshot(19737, false, &["claude-code"]);
        let (outcomes, _) = sync_force(
            &mut f,
            &providers,
            &mut store,
            "claude-code",
            &GatewaySyncMode::Active(gw),
        );
        assert_eq!(action_of(&outcomes, "claude-code"), SyncAction::Applied);
        let cfg: Value = serde_json::from_str(&read_config(&f, "claude-code")).unwrap();
        let options = cfg["modelPicker"]["options"].as_array().unwrap();
        let models: Vec<&str> = options.iter().filter_map(|o| o["model"].as_str()).collect();
        assert_eq!(
            models,
            vec!["kaya/b1"],
            "无凭据担保的 provider 不得进 picker: {options:?}"
        );
    }

    /// 绑定模型本身在精确协议下不合格(这条:kimi-code 绑到只有
    /// `responses` wire 的 openai 切片上)→ 候选为空 = 网关形态不成立:
    /// 走 Revoke 路径(零 kaya 配置),与无 key 同纪律携带
    /// `agent_gateway_no_models:<agent>`;普通同步轮不重复告警。
    #[test]
    fn sync_revokes_with_no_models_sentinel_when_bound_model_cannot_serve_protocol() {
        let mut f = fixture();
        let mut responses_only = ep("https://responses.example/v1", "r1");
        responses_only.wire = "responses".into();
        let e = entry("p_aaaa0001", None, Some(responses_only));
        f.keys.map.insert(api_key_name("p_aaaa0001"), "sk-r".into());
        let mut store = store_bound_via(&[("kimi-code", &e, true)]);
        let mut gw = gw_snapshot(19737, false, &["kimi-code"]);
        gw.credential_ready = Some([e.id.clone()].into_iter().collect());
        // 显式用户动作(Bind / 重新接入)= force:配置零改动也要带 warn
        // (告诉用户「绑定为什么没有生效」)。
        let (outcomes, _) = sync_force(
            &mut f,
            std::slice::from_ref(&e),
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw.clone()),
        );
        let outcome = outcomes.iter().find(|o| o.agent_id == "kimi-code").unwrap();
        assert_eq!(outcome.action, SyncAction::Unchanged, "零 kaya 配置可撤");
        assert!(
            outcome
                .warnings
                .iter()
                .any(|w| w == "agent_gateway_no_models:kimi-code"),
            "候选为空必须带 sentinel: {outcome:?}"
        );
        assert_binding_intact(&store, "kimi-code", "p_aaaa0001", Some(true));
        // 候选为空 → 零写盘:kimi-code 的配置文件根本不会被创建。
        assert!(
            !config_path(&f, "kimi-code").exists(),
            "候选为空不得写任何配置"
        );
        assert_eq!(status(&f, "kimi-code").base_url, None);

        // 普通同步轮(非 force、kaya 痕迹全无)→ Skipped 且不重复告警。
        let (outcomes, _) = sync_agents(
            &f.home,
            std::slice::from_ref(&e),
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw),
            None,
        );
        let outcome = outcomes.iter().find(|o| o.agent_id == "kimi-code").unwrap();
        assert_eq!(outcome.action, SyncAction::Skipped);
        assert!(outcome.warnings.is_empty(), "{outcome:?}");
    }

    /// 判别性用例(review round 1):绑定行不可服务时,**即使**投影里躺着
    /// 另一个 fully ready 的 chat provider 的现成候选,网关形态同样不成立
    /// —— 判据是绑定行的可服务性,不是「投影是否为空」。那些别的 provider
    /// 的行一个字都不许落盘。
    #[test]
    fn sync_revokes_when_bound_model_unservable_despite_other_ready_candidates() {
        let mut f = fixture();
        // 绑定 provider:只有 `responses` wire —— chat 入站的 kimi 服务不了。
        let mut responses_only = ep("https://responses.example/v1", "r1");
        responses_only.wire = "responses".into();
        let bound = entry("p_aaaa0001", None, Some(responses_only));
        // 第二个 provider:chat 切片齐备、凭据就绪 —— 投影里本会有它的行。
        let other = entry(
            "p_aaaa0002",
            None,
            Some(ep("https://chat.example/v1", "c1")),
        );
        f.keys.map.insert(api_key_name("p_aaaa0001"), "sk-r".into());
        f.keys.map.insert(api_key_name("p_aaaa0002"), "sk-c".into());
        let providers = vec![bound, other];
        let mut store = store_bound_via(&[("kimi-code", &providers[0], true)]);
        let mut gw = gw_snapshot(19737, false, &["kimi-code"]);
        // 两个 provider 都在快照的凭据就绪集合里 —— 其它 provider 的候选
        // 「本来可选」,这正是本用例的判别点。
        gw.credential_ready = Some(providers.iter().map(|p| p.id.clone()).collect());
        let (outcomes, _) = sync_force(
            &mut f,
            &providers,
            &mut store,
            "kimi-code",
            &GatewaySyncMode::Active(gw),
        );
        let outcome = outcomes.iter().find(|o| o.agent_id == "kimi-code").unwrap();
        assert_eq!(
            outcome.action,
            SyncAction::Unchanged,
            "不可服务的绑定必须落 Revoke 路径(零 kaya 配置可撤): {outcome:?}"
        );
        assert!(
            outcome
                .warnings
                .iter()
                .any(|w| w == "agent_gateway_no_models:kimi-code"),
            "不可服务必须带 sentinel: {outcome:?}"
        );
        assert_binding_intact(&store, "kimi-code", "p_aaaa0001", Some(true));
        assert!(
            !config_path(&f, "kimi-code").exists(),
            "不可服务的绑定不得借其它 provider 的候选写出网关形态"
        );
    }

    /// 2026-10-21 review 阻塞修复:`gateway_projection_excluded` 必须真的
    /// 进入 notes 管道 —— 此前 `sync_agent` 里 `LogNote::info(...)` 是裸
    /// 语句,返回值被丢弃,日志永远不落盘。制造一处投影排除(快照只担保
    /// 绑定 provider,另一个 provider 踩 credential_not_ready),断言该
    /// agent 的 outcome.notes 里出现这条事件。
    ///
    /// `PROJECTION_DIAGS` 是进程级注册表且 cargo 测试并发:用**本测试独有
    /// 的** URL / 模型 id 让 diag 内容唯一 —— 并发用例即便夹着记录
    /// claude-code 的诊断,内容不同也算「迁移」,note 必发(只靠
    /// `clear_projection_diag` 清零会有「并发写入同内容 → 判未迁移」的
    /// flake 窗口)。
    #[test]
    fn projection_excluded_note_reaches_sync_outcome_notes() {
        let mut f = fixture();
        let bound = entry(
            "p_aaaa0001",
            Some(ep("https://bound-note.example/anthropic", "b1note")),
            None,
        );
        let other = entry(
            "p_aaaa0002",
            Some(ep("https://other-note.example/anthropic", "o1note")),
            None,
        );
        f.keys.map.insert(api_key_name("p_aaaa0001"), "sk-b".into());
        f.keys.map.insert(api_key_name("p_aaaa0002"), "sk-o".into());
        let providers = vec![bound, other];
        let mut store = store_bound_via(&[("claude-code", &providers[0], true)]);
        let mut gw = gw_snapshot(19737, false, &["claude-code"]);
        // 只担保绑定 provider → other 在权威判定下踩 credential_not_ready。
        gw.credential_ready = Some([providers[0].id.clone()].into_iter().collect());
        let (outcomes, _) = sync_agents(
            &f.home,
            &providers,
            &mut store,
            &mut f.keys,
            &GatewaySyncMode::Active(gw),
            Some("claude-code"),
        );
        let outcome = outcomes
            .iter()
            .find(|o| o.agent_id == "claude-code")
            .unwrap();
        assert!(
            outcome
                .notes
                .iter()
                .any(|n| n.event_is("gateway_projection_excluded")),
            "投影排除必须产 note 进 outcome.notes 管道: {:?}",
            outcome.notes
        );
    }

    #[test]
    fn codex_catalog_donor_unavailable_degrades_readback_without_weakening_profile_checks() {
        assert!(codex_catalog_donor_unavailable(&[
            "agent_model_catalog_warning:no_binary".into()
        ]));
        assert!(codex_catalog_donor_unavailable(&[
            "agent_model_catalog_warning:run_failed".into()
        ]));
        assert!(codex_catalog_donor_unavailable(&[
            "agent_model_catalog_warning:not_json".into()
        ]));
        assert!(codex_catalog_donor_unavailable(&[
            "agent_model_catalog_warning:no_donor".into()
        ]));
        assert!(!codex_catalog_donor_unavailable(&[
            "agent_model_catalog_warning:write_failed:/tmp/x".into()
        ]));
        assert!(!codex_catalog_donor_unavailable(&[
            "agent_model_catalog_warning:serialize_failed".into()
        ]));

        let f = fixture();
        let home = agent_home(&f, "codex");
        let make_args = |default_effort: &str| ModelConfigApplyArgs {
            base_url: "http://127.0.0.1:19737".into(),
            api_key: "kayagw_codex_0123456789abcdef".into(),
            model: "kaya/deepseek-v4".into(),
            clear_api_key: false,
            catalog_models: vec![CatalogProjectionRow {
                alias: "kaya/deepseek-v4".into(),
                upstream_model: "deepseek-v4".into(),
                codex_native: false,
                codex_max_context_window: None,
                display: "DeepSeek".into(),
                context_window: None,
                max_output_tokens: None,
                vision: false,
                adapter: None,
                priority: 0,
                display_name: None,
                capabilities: Vec::new(),
                vision_effective: false,
                thinking_efforts: vec!["low".into(), "high".into()],
                thinking_default: Some(default_effort.into()),
            }],
            default_alias: "kaya/deepseek-v4".into(),
            claude_api_key_snapshot: None,
            managed_keys_restorable: true,
            replace_models: false,
            takeover_entries: None,
            model_display: None,
            enabled_providers_supported: false,
            codex_base_takeover: false,
        };
        let args = make_args("high");
        agent_config::apply_config("codex", &home, &args).unwrap();
        let path = config_path(&f, "codex");
        // 本机若装有 codex 二进制，apply_config 会生成 kaya catalog 指针；先摘除以
        // 模拟 donor 不可用的落盘形态，确保单测结论不随本机环境漂移。
        let mut seeded_profile = read_toml_table(&path).unwrap();
        if seeded_profile
            .get("model_catalog_json")
            .and_then(|v| v.as_str())
            .is_some_and(|p| p.ends_with(CODEX_CATALOG_FILE))
        {
            seeded_profile.remove("model_catalog_json");
            std::fs::write(&path, toml::to_string_pretty(&seeded_profile).unwrap()).unwrap();
        }

        let always_false_covers = |_: &Path, _: &str, _: &[String]| false;
        let always_false_meta = |_: &Path, _: &[CatalogProjectionRow]| false;
        // 未声明 donor 不可用时仍严格要求 catalog 覆盖通过。
        assert!(!readback_ok_with_catalog_degraded(
            "codex",
            &home,
            &args,
            None,
            always_false_covers,
            always_false_meta,
            false,
        ));
        // 声明 donor 不可用时：主配置值 + disabled header + reasoning effort 完整且无 kaya 指针即通过。
        assert!(readback_ok_with_catalog_degraded(
            "codex",
            &home,
            &args,
            None,
            always_false_covers,
            always_false_meta,
            true,
        ));

        // 即使 donor 不可用，篡改 reasoning effort 仍必须判读回失败。
        let wrong_effort = make_args("low");
        assert!(!readback_ok_with_catalog_degraded(
            "codex",
            &home,
            &wrong_effort,
            None,
            always_false_covers,
            always_false_meta,
            true,
        ));

        // 即使 donor 不可用，profile 仍保留 kaya 自有 catalog 指针时必须判读回失败。
        let mut profile_tbl = read_toml_table(&path).unwrap();
        profile_tbl.insert(
            "model_catalog_json".into(),
            home.join(CODEX_CATALOG_FILE).display().to_string().into(),
        );
        std::fs::write(&path, toml::to_string_pretty(&profile_tbl).unwrap()).unwrap();
        assert!(!readback_ok_with_catalog_degraded(
            "codex",
            &home,
            &args,
            None,
            always_false_covers,
            always_false_meta,
            true,
        ));

        // 用户自有 catalog 指针在 donor 不可用时允许保留并判通过。
        profile_tbl.insert(
            "model_catalog_json".into(),
            home.join("custom-catalog.json")
                .display()
                .to_string()
                .into(),
        );
        std::fs::write(&path, toml::to_string_pretty(&profile_tbl).unwrap()).unwrap();
        assert!(readback_ok_with_catalog_degraded(
            "codex",
            &home,
            &args,
            None,
            always_false_covers,
            always_false_meta,
            true,
        ));
        profile_tbl.remove("model_catalog_json");
        std::fs::write(&path, toml::to_string_pretty(&profile_tbl).unwrap()).unwrap();

        // codex_base_takeover 时，base 仍保留 kaya 自有 catalog 指针也必须判读回失败。
        let mut takeover_args = make_args("high");
        takeover_args.codex_base_takeover = true;
        agent_config::apply_config("codex", &home, &takeover_args).unwrap();
        let mut takeover_profile = read_toml_table(&path).unwrap();
        takeover_profile.remove("model_catalog_json");
        std::fs::write(&path, toml::to_string_pretty(&takeover_profile).unwrap()).unwrap();
        let base_path = home.join(CODEX_BASE_CONFIG_FILE);
        let mut base_tbl = read_toml_table(&base_path).unwrap();
        base_tbl.insert(
            "model_catalog_json".into(),
            home.join(CODEX_CATALOG_FILE).display().to_string().into(),
        );
        std::fs::write(&base_path, toml::to_string_pretty(&base_tbl).unwrap()).unwrap();
        assert!(!readback_ok_with_catalog_degraded(
            "codex",
            &home,
            &takeover_args,
            None,
            always_false_covers,
            always_false_meta,
            true,
        ));
        base_tbl.remove("model_catalog_json");
        std::fs::write(&base_path, toml::to_string_pretty(&base_tbl).unwrap()).unwrap();
        assert!(readback_ok_with_catalog_degraded(
            "codex",
            &home,
            &takeover_args,
            None,
            always_false_covers,
            always_false_meta,
            true,
        ));

        // 即使 donor 不可用，篡改模型值仍必须判读回失败。
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("kaya/deepseek-v4", "kaya/tampered")).unwrap();
        assert!(!readback_ok_with_catalog_degraded(
            "codex",
            &home,
            &args,
            None,
            always_false_covers,
            always_false_meta,
            true,
        ));
    }
}
