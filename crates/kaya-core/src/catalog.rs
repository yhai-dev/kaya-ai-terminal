//! 供应商目录:models.dev 蒸馏快照(`data/provider_catalog.json`,Task 1
//! 生成)+ 本地覆盖层(`data/provider_catalog_overlay.toml`,手工维护)
//! 的编译期内嵌合并视图。
//!
//! 合并规则(OnceLock 惰性一次合并,全程内存态):
//!   - overlay 与蒸馏同 id:endpoints 按协议增补/覆盖、models 追加去重
//!     (同 id 的模型行:写了的键覆盖、未写的不动 —— 2026-10-21 起模型行
//!     支持 `context_window` 覆盖,这是「按端点人工核实」层)、featured /
//!     auth_kinds / website / oauth / extra_headers(按键)覆盖
//!     (name / family 不参与同 id 合并,见 apply_overlay 注释);
//!   - overlay 独有 id(ollama / custom / openai / anthropic / openrouter
//!     等 models.dev 无蒸馏条目的):整条新增,name / family 必须来自 overlay;
//!   - overlay `hidden = true`:黑名单,从 `catalog()` 摘除(即使蒸馏有)。
//!
//! 蒸馏条目无 overlay 时,endpoints 由 family 派生(openai 族:chat + openai
//! 同 api;anthropic 族:anthropic = api),保证三协议视图对全部目录条目完整。
//!
//! 上下文窗口(`CatalogModel.context_window`,2026-10-21):蒸馏自 models.dev
//! 的 `limit.context`,可被 overlay 的同键手工值覆盖(渠道真实值优先)。
//! 查表只在 **provider 级**进行(不设跨 provider 兜底 —— 同一模型 id 在
//! 不同部署的窗口差很多,跨 provider 猜会写错值):`normalize_model_id` /
//! `context_window_for_model`。
//!
//! 输出上限(`CatalogModel.max_output_tokens`,2026-10-21 review 阻塞修复):
//! 蒸馏自 models.dev 的 `limit.output`,合并 / 查表口径与 context_window
//! 完全相同(`max_output_for_model`)。opencode 的 `limit.output` 是
//! **必填键**(schema 要求 limit 存在时 output 必填),没有数据源时下游
//! 只能写 0 —— 会被当 max_tokens clamp / auto-compact 预算掐死生成。
//!
//! 思考能力(`CatalogModel.thinking`,2026-10-22):蒸馏自 models.dev 的
//! `reasoning === true`(其余形态一律省略,缺省 = 未知/不支持)。查表口径
//! 与 context_window 相同(`thinking_for_model`,provider 级、精确 →
//! 归一化),但返回**布尔**而非 Option —— 「未知」与「不支持」对下游
//! (目录行「思考」徽标 / 配置优化事实底座)同为不显示,无需区分;overlay
//! 同 id 模型行写了的键覆盖蒸馏值(人工核实层对思考能力同样生效)。
//!
//! 能力与档位(2026-10-23,同一份 models.dev 快照的三组新字段):
//!   - `thinking_efforts`:蒸馏自 `reasoning_options` 里 `type === "effort"`
//!     的 values(固定词表 minimal / low / medium / high / xhigh / max / ultra,
//!     `none` / `default` 是开关语义,丢弃);空 = **未知**。
//!   - `input_modalities`:蒸馏自 `modalities.input`(text / image / audio /
//!     video / pdf);空 = 未知。`vision` 仍是它的 image 派生布尔,保留给
//!     既有消费方。
//!   - `tool_use`:蒸馏自 `tool_call === true`;None = 未知(只收正向声明)。
//! 三者查表口径与上下文窗口同一条实现
//! (`thinking_efforts_for_model` / `input_modalities_for_model` /
//! `tool_use_for_model`),overlay 同 id 模型行写了非空值 / Some 才覆盖。
//!
//! 上游形态(`CatalogProvider.upstream_flavor`,2026-10-27):overlay 的
//! `[provider.upstream] flavor = "chatgpt_responses"` 显式声明 —— 目录是
//! **唯一**事实源,壳层按 preset 读取它给路由打标记(core **不按 host 猜**:
//! 同样的 host 形态可能是不同产品线,猜错就是把订阅 token 发去 API Key
//! 端点)。`ChatgptResponses` = OpenAI ChatGPT 订阅(Codex)上游:所有内容
//! 请求精确发到 `/backend-api/codex/responses`。

use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

use crate::oauth::OAuthConfig;

/// 目录模型(蒸馏保留 id、能力标记、思考档位、上下文窗口与输出上限;
/// 缺省的 Option / 空 Vec 一律表示「未知」)。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CatalogModel {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vision: Option<bool>,
    /// 思考能力(2026-10-22):蒸馏自 models.dev 的 `reasoning === true`;
    /// overlay 同键覆盖。None = 未知(下游不显示「思考」徽标)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    /// 思考档位(2026-10-23):蒸馏自 models.dev `reasoning_options` 里
    /// `type === "effort"` 的 values,过滤到固定词表
    /// `minimal / low / medium / high / xhigh / max / ultra` 并定序;overlay 同键
    /// 覆盖(`None` 不动)。空 Vec = **未知**(不是「不支持档位」)——
    /// 下游据此决定是否给 agent 写 support_efforts / 档位默认值。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub thinking_efforts: Vec<String>,
    /// 输入模态(2026-10-23):蒸馏自 models.dev `modalities.input`,过滤到
    /// 固定词表 `text / image / audio / video / pdf` 并定序;overlay 同键
    /// 覆盖。空 Vec = 未知(上游未声明)。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub input_modalities: Vec<String>,
    /// 工具调用(2026-10-23):models.dev `tool_call === true` 蒸馏,
    /// 与 vision / thinking 同款「只收正向声明」。None = 未知。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_use: Option<bool>,
    /// 上下文窗口(tokens)。来源两层(2026-10-21,模型上下文窗口修复):
    /// 蒸馏层 = models.dev 的 `limit.context`(官方值);overlay 层 = 按
    /// provider 人工核实的渠道真实值(**优先** —— 同一模型不同部署窗口差
    /// 很多,如 glm-5.2 从 200K 到 1M)。合并后只剩一个值:overlay 写了的
    /// 键覆盖蒸馏值(同 id 只增补 / 覆盖)。None = 未知(不上 wire 的该键;
    /// 下游回退各自的缺省常量)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// 输出上限(tokens,2026-10-21 review 阻塞修复):蒸馏自 models.dev 的
    /// `limit.output`,overlay 同键覆盖,None = 未知。opencode 的
    /// `limit.output` 是必填键,未知时下游用保守缺省(绝不写 0)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
}

/// 单协议端点。`wire` 仅 openai 族(openai 切片)有意义("chat" /
/// "responses" / "both";缺省 None 按 "chat" 口径,与前端 wireOf 一致)。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CatalogEndpoint {
    pub base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wire: Option<String>,
}

/// 上游形态(2026-10-27,OpenAI ChatGPT 订阅):目录**显式**声明该 preset
/// 的上游契约,壳层据此给路由打标记 —— core **绝不按 host 猜**(同样的
/// host 形态可能是不同产品线,猜错就是把订阅 token 发去 API Key 端点)。
///
/// `ChatgptResponses`:ChatGPT 订阅(Codex)上游 —— 所有内容请求精确发到
/// `https://chatgpt.com/backend-api/codex/responses`,**绝不**拼出
/// `/backend-api/codex/v1/responses`;Chat / Anthropic 入站经协议适配
/// 转成 Responses 后走同一端点。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamFlavor {
    ChatgptResponses,
}

/// 三协议视图:chat(kaya 对话)/ anthropic(claude-code)/ openai
/// (kimi-code / opencode / codex)。
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct CatalogEndpoints {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat: Option<CatalogEndpoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anthropic: Option<CatalogEndpoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub openai: Option<CatalogEndpoint>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CatalogProvider {
    /// models.dev id,或 overlay 独有 id("ollama" / "custom" / "openai" 等)。
    pub id: String,
    pub name: String,
    /// 协议族:"openai" | "anthropic"(来自蒸馏 npm 字段映射;**同 id 合并
    /// 不覆盖** —— 2026-10-16 Task 14 起 name / family 合并臂已摘除,只有
    /// 纯 overlay 新增条目自带 family,见 `apply_overlay` 注释)。
    pub family: String,
    /// family 主入口 base_url:overlay 的 endpoints 优先(按 family 取对应
    /// 协议端点);ollama / custom 等纯 overlay 条目同样来自 overlay;
    /// 皆不可得时为 None(custom 的空白模板)。
    pub api: Option<String>,
    /// overlay 增补后的三协议视图。
    pub endpoints: CatalogEndpoints,
    /// 蒸馏模型列表;overlay 可追加。
    pub models: Vec<CatalogModel>,
    /// 添加选择器排序键(小在前);overlay 专属,蒸馏条目缺省 None。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub featured: Option<u32>,
    /// 认证方式;缺省 ["api_key"];双选(如 ["api_key", "oauth"])由
    /// overlay 覆盖(Phase 3 起)。
    pub auth_kinds: Vec<String>,
    /// key 申请入口(overlay)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub website: Option<String>,
    /// OAuth 声明(Phase 3):overlay `[provider.oauth]` 块;None = 无 OAuth。
    /// ⚠️ 含 client_id / 端点配置,**绝不进序列化面 / IPC** —— wire 投影
    /// 只取 flow / coming(src-tauri provider_catalog.rs),`skip_serializing`
    /// 兜底防将来有人直接序列化本结构把配置带出去。
    #[serde(skip_serializing)]
    pub oauth: Option<OAuthConfig>,
    /// overlay 黑名单标记;hidden 条目不进 `catalog()`,此字段恒 false
    /// (保留在结构里供 wire 形状稳定)。
    pub hidden: bool,
    /// overlay 注入的 provider 级自定义出站头(2026-10-20 批次一 §4.2):
    /// 值可为 `$KAYA_` 动态哨兵(请求期求值,见 `gateway::fingerprint`)。
    /// 非敏感(哨兵字面量不含真值),可进 wire —— 添加供应商时预填进库草稿。
    /// 空表不上 wire。
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub extra_headers: std::collections::BTreeMap<String, String>,
    /// 上游形态(2026-10-27,OpenAI ChatGPT 订阅):overlay
    /// `[provider.upstream] flavor = "chatgpt_responses"` 显式声明;None =
    /// 普通上游(按 base_url + 入站路径拼接)。壳层按 preset 读取该值给
    /// 路由打标记(core 不按 host 猜)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_flavor: Option<UpstreamFlavor>,
}

// ---------------------------------------------------------------------------
// 编译期内嵌的两份数据源
// ---------------------------------------------------------------------------

/// Task 1 产物:models.dev 蒸馏快照(提交进 git 的生成物)。
const DISTILLED_JSON: &str = include_str!("../data/provider_catalog.json");
/// 手工维护的本地覆盖层(三协议端点知识 / featured / 黑名单 / 纯本地条目)。
const OVERLAY_TOML: &str = include_str!("../data/provider_catalog_overlay.toml");

/// 蒸馏 JSON 的反序列化形状(version / generated_at 是快照元信息,
/// 运行时不消费,不声明字段,serde 默认忽略)。
#[derive(Debug, Deserialize)]
struct DistilledProvider {
    id: String,
    name: String,
    /// 缺省空串(2026-10-17 review M-6):任一条目缺 `api` 不再让整份
    /// 蒸馏解析失败静默降级只剩 overlay;空 api 条目在 `into_catalog`
    /// 单条跳过,爆炸半径收敛到该条。
    #[serde(default)]
    api: String,
    family: String,
    #[serde(default)]
    models: Vec<DistilledModel>,
}

#[derive(Debug, Deserialize)]
struct DistilledModel {
    id: String,
    #[serde(default)]
    vision: Option<bool>,
    /// 思考能力(models.dev `reasoning === true` 蒸馏);缺省 = 未知。
    #[serde(default)]
    thinking: Option<bool>,
    /// 思考档位(models.dev `reasoning_options` 蒸馏,2026-10-23);
    /// 缺省空表 = 未知(overlay 未写该键)。
    #[serde(default)]
    thinking_efforts: Vec<String>,
    /// 输入模态(models.dev `modalities.input` 蒸馏,2026-10-23);
    /// 缺省空表 = 未知(overlay 未写该键)。
    #[serde(default)]
    input_modalities: Vec<String>,
    /// 工具调用(models.dev `tool_call` 蒸馏,2026-10-23);缺省 = 未知。
    #[serde(default)]
    tool_use: Option<bool>,
    /// 上下文窗口(tokens);缺省 = 未知(不落该键)。
    #[serde(default)]
    context_window: Option<u64>,
    /// 输出上限(tokens);缺省 = 未知(不落该键)。
    #[serde(default)]
    max_output_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct DistilledFile {
    #[serde(default)]
    providers: Vec<DistilledProvider>,
}

impl DistilledProvider {
    /// 单条 → 目录条目;api 空白(字段缺失 / 单条数据损坏)的条目跳过
    /// (2026-10-17 review M-6)—— 没有 api 就没有任何端点可派生,留着
    /// 只是一行空壳;跳过把爆炸半径从整份蒸馏收敛到该条。
    fn into_catalog(self) -> Option<CatalogProvider> {
        if self.api.trim().is_empty() {
            return None;
        }
        Some(CatalogProvider::from_distilled(self))
    }
}

/// overlay TOML 的反序列化形状(`[[provider]]` 数组,全部字段可选 —
/// 同 id 合并时只覆盖写了的键)。
#[derive(Debug, Deserialize)]
struct OverlayProvider {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    family: Option<String>,
    #[serde(default)]
    featured: Option<u32>,
    #[serde(default)]
    website: Option<String>,
    #[serde(default)]
    auth_kinds: Option<Vec<String>>,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    endpoints: OverlayEndpoints,
    #[serde(default)]
    models: Vec<DistilledModel>,
    /// OAuth 声明(Phase 3):`[provider.oauth]` 块;整体覆盖式合并
    /// (同 auth_kinds)。字段形状 = `OAuthConfig`(flow / client_id /
    /// 端点,TOML snake_case)。
    #[serde(default)]
    oauth: Option<OAuthConfig>,
    /// provider 级自定义头(2026-10-20 批次一):同 id 合并按**键**覆盖,
    /// 未写的键不动;纯 overlay 新条目整条自带。
    #[serde(default)]
    extra_headers: Option<std::collections::BTreeMap<String, String>>,
    /// 上游形态声明(2026-10-27,OpenAI ChatGPT 订阅):`[provider.upstream]`
    /// 块,`flavor = "chatgpt_responses"`。整体覆盖式合并(同 oauth):
    /// 写了就替换,没写不动。
    #[serde(default)]
    upstream: Option<OverlayUpstream>,
}

/// overlay 的 `[provider.upstream]` 块。
#[derive(Debug, Clone, Deserialize)]
struct OverlayUpstream {
    flavor: UpstreamFlavor,
}

#[derive(Debug, Default, Deserialize)]
struct OverlayEndpoints {
    #[serde(default)]
    chat: Option<OverlayEndpoint>,
    #[serde(default)]
    anthropic: Option<OverlayEndpoint>,
    #[serde(default)]
    openai: Option<OverlayEndpoint>,
}

#[derive(Debug, Deserialize)]
struct OverlayEndpoint {
    base_url: String,
    #[serde(default)]
    wire: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OverlayFile {
    #[serde(default)]
    provider: Vec<OverlayProvider>,
}

// ---------------------------------------------------------------------------
// 合并
// ---------------------------------------------------------------------------

impl CatalogProvider {
    fn from_distilled(p: DistilledProvider) -> Self {
        let endpoints = default_endpoints(&p.family, &p.api);
        let api = resolve_api(&p.family, &endpoints, Some(p.api));
        CatalogProvider {
            id: p.id,
            name: p.name,
            family: p.family,
            api,
            endpoints,
            models: p
                .models
                .into_iter()
                .map(|m| CatalogModel {
                    id: m.id,
                    vision: m.vision,
                    thinking: m.thinking,
                    thinking_efforts: m.thinking_efforts,
                    input_modalities: m.input_modalities,
                    tool_use: m.tool_use,
                    context_window: m.context_window,
                    max_output_tokens: m.max_output_tokens,
                })
                .collect(),
            featured: None,
            auth_kinds: default_auth_kinds(),
            website: None,
            oauth: None,
            hidden: false,
            extra_headers: Default::default(),
            upstream_flavor: None,
        }
    }

    fn from_overlay(o: &OverlayProvider) -> Self {
        let endpoints = CatalogEndpoints {
            chat: o.endpoints.chat.as_ref().map(Into::into),
            anthropic: o.endpoints.anthropic.as_ref().map(Into::into),
            openai: o.endpoints.openai.as_ref().map(Into::into),
        };
        let family = o.family.clone().unwrap_or_else(|| "openai".to_string());
        let api = resolve_api(&family, &endpoints, None);
        CatalogProvider {
            id: o.id.clone(),
            // 纯 overlay 条目必须自带 name;缺省回退 id(与蒸馏脚本同口径)。
            name: o.name.clone().unwrap_or_else(|| o.id.clone()),
            family,
            api,
            endpoints,
            models: o
                .models
                .iter()
                .map(|m| CatalogModel {
                    id: m.id.clone(),
                    vision: m.vision,
                    thinking: m.thinking,
                    thinking_efforts: m.thinking_efforts.clone(),
                    input_modalities: m.input_modalities.clone(),
                    tool_use: m.tool_use,
                    context_window: m.context_window,
                    max_output_tokens: m.max_output_tokens,
                })
                .collect(),
            featured: o.featured,
            auth_kinds: o.auth_kinds.clone().unwrap_or_else(default_auth_kinds),
            website: o.website.clone(),
            oauth: o.oauth.clone(),
            hidden: false,
            extra_headers: o.extra_headers.clone().unwrap_or_default(),
            upstream_flavor: o.upstream.as_ref().map(|u| u.flavor),
        }
    }

    /// 同 id 合并:endpoints 按协议增补/覆盖,models 追加去重,
    /// featured / auth_kinds / website / oauth / extra_headers 覆盖
    /// (只覆盖写了的键 / 键对)。
    /// **name / family 不参与合并**(2026-10-16 Task 14 收口,review
    /// 「用或删」裁决为删):同 id overlay 改显示名 / 换族超出「增补端点
    /// 与排序键」的合并语义且无任何消费方;真要改,改蒸馏脚本
    /// (scripts/fetch-provider-catalog.mjs)或换 id 新建条目。
    fn apply_overlay(&mut self, o: &OverlayProvider) {
        if let Some(ep) = &o.endpoints.chat {
            self.endpoints.chat = Some(ep.into());
        }
        if let Some(ep) = &o.endpoints.anthropic {
            self.endpoints.anthropic = Some(ep.into());
        }
        if let Some(ep) = &o.endpoints.openai {
            self.endpoints.openai = Some(ep.into());
        }
        for m in &o.models {
            match self.models.iter_mut().find(|x| x.id == m.id) {
                // 同 id:**写了的键整体覆盖,未写的不动**(同 endpoints /
                // oauth 口径)—— overlay 的模型行是「按端点人工核实」层
                // (渠道真实窗口与官方值不符时在此修正);只写 context_window
                // 的行不得摘掉蒸馏的 vision 标记。
                Some(existing) => {
                    if m.vision.is_some() {
                        existing.vision = m.vision;
                    }
                    if m.thinking.is_some() {
                        existing.thinking = m.thinking;
                    }
                    // 能力 / 档位是 Vec:空表 = overlay 没写该键(不动蒸馏值),
                    // 非空才整体覆盖(与 Option 字段同一语义,2026-10-23)。
                    if !m.thinking_efforts.is_empty() {
                        existing.thinking_efforts = m.thinking_efforts.clone();
                    }
                    if !m.input_modalities.is_empty() {
                        existing.input_modalities = m.input_modalities.clone();
                    }
                    if m.tool_use.is_some() {
                        existing.tool_use = m.tool_use;
                    }
                    if m.context_window.is_some() {
                        existing.context_window = m.context_window;
                    }
                    if m.max_output_tokens.is_some() {
                        existing.max_output_tokens = m.max_output_tokens;
                    }
                }
                // 新 id:整行新增(目录快照没有、但这家端点确实有的模型)。
                None => self.models.push(CatalogModel {
                    id: m.id.clone(),
                    vision: m.vision,
                    thinking: m.thinking,
                    thinking_efforts: m.thinking_efforts.clone(),
                    input_modalities: m.input_modalities.clone(),
                    tool_use: m.tool_use,
                    context_window: m.context_window,
                    max_output_tokens: m.max_output_tokens,
                }),
            }
        }
        if o.featured.is_some() {
            self.featured = o.featured;
        }
        if let Some(kinds) = &o.auth_kinds {
            self.auth_kinds = kinds.clone();
        }
        if o.website.is_some() {
            self.website = o.website.clone();
        }
        // Phase 3:oauth 块与 auth_kinds 同口径 —— 写了的键整体覆盖,
        // 未写(None)不摘除。
        if o.oauth.is_some() {
            self.oauth = o.oauth.clone();
        }
        // 批次一 §4.2:自定义头与 oauth 块同口径 —— 写了的**键**覆盖,
        // 未写的键不动(整表不摘除)。
        if let Some(headers) = &o.extra_headers {
            for (k, v) in headers {
                self.extra_headers.insert(k.clone(), v.clone());
            }
        }
        // 上游形态(2026-10-27):整体覆盖式合并(同 oauth)—— 写了就替换,
        // 没写不动(蒸馏层无此键,纯 overlay 新条目自带)。
        if let Some(upstream) = &o.upstream {
            self.upstream_flavor = Some(upstream.flavor);
        }
        // overlay 的 endpoints 优先:api 重算(family 对应协议端点非空则取之,
        // 否则保留蒸馏 api)。
        self.api = resolve_api(&self.family, &self.endpoints, self.api.take());
    }

    /// 查本 provider 下某模型的上下文窗口:先**逐字节精确命中**(上游模型
    /// id 大小写敏感 —— `MiniMax-M2.5` 不能小写化查),再**归一化命中**
    /// (`kimi-k3[1m]` → `kimi-k3`、剥 `vendor/` 前缀与 `:variant` 后缀)。
    /// 查不到返回 None(未知 ≠ 0:调用方据此回退各自的缺省常量)。
    ///
    /// 防呆下限(2026-10-21 round-3 review Minor):< 1K 的值是非 chat 模型
    /// (embedding / 图像 / 语音)的真实窗口(如 whisper 448、imagen 480),
    /// 写进 chat agent 配置(`max_context_size`)没有意义 —— 归一为 None
    /// (未知)。本函数是**单一收口点**(在线合并 / 快照兜底 / 投影回填三个
    /// 消费方都过它),与前端编辑控件 / upsert 漏斗同一口径。
    pub fn context_window_for_model(&self, model_id: &str) -> Option<u64> {
        self.lookup_model_value(model_id, |m| m.context_window)
            .filter(|v| *v >= 1024)
    }

    /// 查本 provider 下某模型的输出上限(tokens,2026-10-21 review 阻塞
    /// 修复):查表口径与 `context_window_for_model` 完全相同(精确命中 →
    /// 归一化命中,只在 provider 级、不设跨 provider 兜底),只是不设
    /// 防呆下限(输出上限没有「< 1K 必为非 chat 模型」的对应事实)。
    /// 查不到返回 None —— opencode 的 `limit.output` 是必填键,调用方
    /// 据此回退保守缺省(绝不写 0)。
    pub fn max_output_for_model(&self, model_id: &str) -> Option<u64> {
        self.lookup_model_value(model_id, |m| m.max_output_tokens)
    }

    /// 查本 provider 下某模型的思考能力(2026-10-22,models.dev
    /// `reasoning` 蒸馏):查表口径与 `context_window_for_model` **完全
    /// 同源**(同一个 [`Self::lookup_model_value`]:精确 → 归一化,只在
    /// provider 级)。返回**布尔**而非 Option —— 思考能力的「未知」与
    /// 「不支持」对下游(目录行「思考」徽标 / 配置优化事实底座)同为
    /// 不显示,无需区分。
    ///
    /// **精确命中即定案**(2026-10-22 review 修复):精确命中且该行带
    /// `thinking` 字段时,`Some(true)` / `Some(false)` 都**直接返回** ——
    /// overlay 的「按端点人工核实」显式关掉思考时,不能被同族兄弟变体
    /// 的 `Some(true)` 推翻(那正是人工核实要纠正的形态)。只有精确命中
    /// 但字段为 `None`(未声明)才继续走归一化回落。
    ///
    /// **归一化回落取「第一条有值者胜出」**(2026-10-22 review R4-4):
    /// 与上下文窗口 / 输出上限同一条规则 —— 同族兄弟变体里第一行声明
    /// 了值就用它(此前 thinking 走「任一变体为 true 即 true」,与同
    /// 文件的数值字段两套语义,`false` 那一路会被静默丢弃)。
    pub fn thinking_for_model(&self, model_id: &str) -> bool {
        self.lookup_model_value(model_id, |m| m.thinking)
            .unwrap_or(false)
    }

    /// 查本 provider 下某模型的思考档位(2026-10-23,models.dev
    /// `reasoning_options` 蒸馏):查表口径与其他模型级字段完全同源
    /// (精确 → 归一化,只在 provider 级)。返回**空 Vec = 未知** ——
    /// 调用方据此决定「不给 agent 写档位键」,不能当成「不支持档位」。
    pub fn thinking_efforts_for_model(&self, model_id: &str) -> Vec<String> {
        self.lookup_model_value(model_id, |m| {
            if m.thinking_efforts.is_empty() {
                None
            } else {
                Some(m.thinking_efforts.clone())
            }
        })
        .unwrap_or_default()
    }

    /// 查本 provider 下某模型的输入模态(2026-10-23,models.dev
    /// `modalities.input` 蒸馏):查表口径同上。返回**空 Vec = 未知**
    /// (不是「只有 text」)。取值固定为 text / image / audio / video / pdf。
    pub fn input_modalities_for_model(&self, model_id: &str) -> Vec<String> {
        self.lookup_model_value(model_id, |m| {
            if m.input_modalities.is_empty() {
                None
            } else {
                Some(m.input_modalities.clone())
            }
        })
        .unwrap_or_default()
    }

    /// 查本 provider 下某模型是否声明支持工具调用(2026-10-23)。
    /// None = 未知(上游未声明),与 `thinking_for_model` 的布尔收口不同 ——
    /// 这里保留三态,由调用方决定未知时是否默认放行。
    pub fn tool_use_for_model(&self, model_id: &str) -> Option<bool> {
        self.lookup_model_value(model_id, |m| m.tool_use)
    }

    /// 模型级字段的原始查表(精确 id → 归一化 id;`pick` 选择字段)。
    ///
    /// **全部模型级字段共用这一条实现**(上下文窗口 / 输出上限 / 思考能力 /
    /// 思考档位 / 输入模态 / 工具调用):精确命中且该行有值 → 直接返回;
    /// 精确命中但未声明 → 继续走归一化回落,取**第一条有值的同族行**
    /// (目录顺序即优先级)。
    ///
    /// **归一化回落要求同 vendor 前缀**(2026-10-22):`normalize_model_id`
    /// 只取最后一个 `/` 段,同 provider 内 `a/x` 与 `b/x` 归一后都是 `x` ——
    /// 无这道闸时查 `a/x`(该行无值)会拿到 `b/x` 的值,把「另一家部署」的
    /// 数值当成本模型的事实底座。只有**两侧都带 vendor 且不同**才拒;一侧
    /// 无前缀维持既有语义(查 `gpt-4o` 仍能命中 `openai/gpt-4o` —— 目录里
    /// 带前缀、用户手填不带前缀是常态)。精确命中即定案的语义不变:本闸只
    /// 作用于归一化回落那一步。
    ///
    /// 泛型约束取 `Clone`(而非 `Copy`):思考档位 / 输入模态是 `Vec<String>`,
    /// 六个字段共用本条实现后必须放宽。
    fn lookup_model_value<T: Clone>(
        &self,
        model_id: &str,
        pick: impl Fn(&CatalogModel) -> Option<T>,
    ) -> Option<T> {
        let target = model_id.trim();
        if target.is_empty() {
            return None;
        }
        if let Some(found) = self.models.iter().find(|m| m.id == target) {
            if let Some(v) = pick(found) {
                return Some(v);
            }
        }
        let norm = normalize_model_id(target);
        if norm.is_empty() {
            return None;
        }
        let query_vendor = model_vendor(target);
        self.models
            .iter()
            .find(|m| {
                pick(m).is_some()
                    && normalize_model_id(&m.id) == norm
                    && match (&query_vendor, model_vendor(&m.id)) {
                        (Some(q), Some(c)) => *q == *c,
                        _ => true, // 一侧无 vendor:维持「无前缀查询可命中带前缀行」
                    }
            })
            .and_then(pick)
    }
}

impl From<&OverlayEndpoint> for CatalogEndpoint {
    fn from(ep: &OverlayEndpoint) -> Self {
        CatalogEndpoint {
            base_url: ep.base_url.clone(),
            wire: ep.wire.clone(),
        }
    }
}

fn default_auth_kinds() -> Vec<String> {
    vec!["api_key".to_string()]
}

/// 蒸馏条目的缺省三协议视图:openai 族 chat + openai 同 api;
/// anthropic 族 anthropic = api;其余(不应出现,蒸馏白名单只有两族)全 None。
fn default_endpoints(family: &str, api: &str) -> CatalogEndpoints {
    let ep = || {
        Some(CatalogEndpoint {
            base_url: api.to_string(),
            wire: None,
        })
    };
    match family {
        "openai" => CatalogEndpoints {
            chat: ep(),
            anthropic: None,
            openai: ep(),
        },
        "anthropic" => CatalogEndpoints {
            chat: None,
            anthropic: ep(),
            openai: None,
        },
        _ => CatalogEndpoints::default(),
    }
}

/// family 主入口:openai 族取 chat(缺则 openai),anthropic 族取
/// anthropic;端点 base_url 为空(custom 空白模板)跳过;皆不可得回退
/// fallback(蒸馏 api)。
fn resolve_api(
    family: &str,
    endpoints: &CatalogEndpoints,
    fallback: Option<String>,
) -> Option<String> {
    let primary = match family {
        "anthropic" => endpoints.anthropic.as_ref(),
        _ => endpoints.chat.as_ref().or(endpoints.openai.as_ref()),
    };
    primary
        .map(|ep| ep.base_url.trim())
        .filter(|u| !u.is_empty())
        .map(|u| u.to_string())
        .or(fallback)
}

fn build_catalog() -> Vec<CatalogProvider> {
    // 两份数据源都是编译期内嵌的受控文件,解析失败有单测挡;运行时降级
    // (蒸馏失败 → 只剩 overlay 条目;overlay 失败 → 只剩蒸馏条目),
    // 不因数据文件损坏拖垮整个 app。但静默吞会让「overlay 改坏一个字符 →
    // 目录肉眼缺条目」无迹可查(2026-10-16 Task 14 收口):失败时 stderr
    // 留一条原因(纯诊断,不含内容)。
    let distilled = serde_json::from_str::<DistilledFile>(DISTILLED_JSON).unwrap_or_else(|e| {
        eprintln!("[kaya-core::catalog] 蒸馏快照解析失败,按空目录降级: {e}");
        DistilledFile {
            providers: Vec::new(),
        }
    });
    let overlay = toml::from_str::<OverlayFile>(OVERLAY_TOML).unwrap_or_else(|e| {
        eprintln!("[kaya-core::catalog] overlay 解析失败,按空覆盖层降级: {e}");
        OverlayFile {
            provider: Vec::new(),
        }
    });
    let mut providers: Vec<CatalogProvider> = distilled
        .providers
        .into_iter()
        .filter_map(DistilledProvider::into_catalog)
        .collect();
    for o in &overlay.provider {
        if o.hidden {
            // 黑名单:蒸馏里有同 id 条目也一并摘除。
            providers.retain(|p| p.id != o.id);
            continue;
        }
        match providers.iter_mut().find(|p| p.id == o.id) {
            Some(p) => p.apply_overlay(o),
            None => providers.push(CatalogProvider::from_overlay(o)),
        }
    }
    providers
}

static CATALOG: OnceLock<Vec<CatalogProvider>> = OnceLock::new();

/// 合并后的完整目录(hidden 已过滤;顺序 = 蒸馏 id 升序 + overlay 独有
/// 条目按 TOML 书写序追加;featured 只是排序键,不在此排序)。
pub fn catalog() -> &'static [CatalogProvider] {
    CATALOG.get_or_init(build_catalog)
}

pub fn find(id: &str) -> Option<&'static CatalogProvider> {
    catalog().iter().find(|p| p.id == id)
}

/// 模型 id 归一化(查表口径,同 cc-switch `modelMetadata` 的归一化):
/// trim + 小写 + 剥 `vendor/` 前缀(取最后一段)+ 剥 `:variant` 后缀 +
/// 剥 `[...]` 形态标记(claude `[1m]` 变体等)。
///
/// **两侧同口径**:目录里的模型 id 与查询串都过这道归一化,所以
/// `meta-llama/Llama-3.3-70B` 与 `llama-3.3-70b` 仍能互相命中。
///
/// 注意归一化只看最后一段:`lookup_model_value` 的**归一化回落**另加一道
/// 「两侧 vendor 前缀相同」闸(`a/x` 不会借 `b/x` 的值,一侧无前缀时仍
/// 放行)—— 归一化函数本身不承担该判定。
pub fn normalize_model_id(raw: &str) -> String {
    let mut s = raw.trim().to_lowercase();
    // 剥 `vendor/` 前缀(取最后一段)。
    if let Some(idx) = s.rfind('/') {
        s = s[idx + 1..].to_string();
    }
    // 剥 `[...]` 形态标记(方括号内任意内容,含嵌套括号也不影响配平)。
    s = strip_brackets(&s);
    // 剥 `:variant` 后缀。
    if let Some(idx) = s.rfind(':') {
        s = s[..idx].to_string();
    }
    s.trim().to_string()
}

/// 模型 id 的 vendor 前缀(`meta-llama/llama-3.3` → `meta-llama`):
/// 取最后一个 `/` 之前的部分,小写 + trim;无 `/` 或前缀为空 → None。
///
/// 只服务于**归一化回落的同 vendor 闸**(见 `lookup_model_value`):不参与
/// `normalize_model_id` 本身(剥前缀取尾段的既有语义不变)。
///
/// ⚠️ 多段路径按**整段前缀**比较(`a/b/x` 的前缀是 `a/b`,不是 `b`),所以
/// 形如 `models/<x>` 的残缺查询会退化为「未知 → None」(方向保守:未知优于
/// 错值),不是漏判。函数名沿用项目里既有的「vendor」叫法。
fn model_vendor(raw: &str) -> Option<String> {
    let s = raw.trim().to_lowercase();
    let idx = s.rfind('/')?;
    let vendor = s[..idx].trim();
    if vendor.is_empty() {
        None
    } else {
        Some(vendor.to_string())
    }
}

/// 去掉方括号包裹的片段(`kimi-k3[1m]` → `kimi-k3`)。
fn strip_brackets(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0usize;
    for ch in s.chars() {
        match ch {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

/// 批次一 review 修复(2026-10-21):网关路由装配期的 overlay **回填**。
/// 添加时的预填(`catalogToProvider`)只覆盖「新增 provider」时刻;库里
/// **已存在**的 preset 匹配 provider(批次一发布前就配好的 OpenCodeGo
/// 正是 headline 场景)永远拿不到 overlay 的 `x-opencode-session`,网关
/// 无头可注、上游照旧 400。装配路由快照时按 `preset_id` 查编译期目录,
/// 把 provider 自己未声明的键补上 —— **用户自有值恒胜**(尊重用户
/// 编辑)。合并结果只进内存快照(`EntryRoute`),**不回写库文件**
/// (盘上只留用户显式保存的值)。无 preset_id / 目录条目无
/// extra_headers → 原样返回。`$KAYA_` 哨兵字面量原样携带,请求期由
/// `gateway::fingerprint` 求值。
pub fn backfill_extra_headers_from_catalog(
    own: &std::collections::BTreeMap<String, String>,
    preset_id: Option<&str>,
) -> std::collections::BTreeMap<String, String> {
    let mut merged = own.clone();
    if let Some(preset) = preset_id.and_then(find) {
        for (k, v) in &preset.extra_headers {
            merged.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    merged
}

/// base_url 归一化:trim + 去尾部斜杠 + 小写 scheme/host(path 保持原样,
/// 大小写敏感)。无法解析为 URL 的输入退化为 trim + 去尾斜杠后的原串。
fn normalize_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    match url::Url::parse(trimmed) {
        Ok(u) => {
            let host = u.host_str().unwrap_or("").to_lowercase();
            let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
            let path = u.path().trim_end_matches('/');
            format!("{}://{}{}{}", u.scheme().to_lowercase(), host, port, path)
        }
        Err(_) => trimmed.to_string(),
    }
}

/// 按 base_url 反查供应商(取代前端 matchPreset):归一化后与各条目的
/// api 及三协议端点逐一精确比较,空串永不命中,先命中者胜(目录顺序确定)。
/// 生产调用方:`model_discovery::catalog_provider_for`(2026-10-21 上下文
/// 窗口修复 —— 无 preset 的库 provider 按端点反查目录条目,拿「按端点
/// 人工核实」的窗口值)。
pub fn match_by_base_url(base_url: &str) -> Option<&'static CatalogProvider> {
    let needle = normalize_base_url(base_url);
    if needle.is_empty() {
        return None;
    }
    catalog().iter().find(|p| {
        let endpoints = [
            p.endpoints.chat.as_ref(),
            p.endpoints.anthropic.as_ref(),
            p.endpoints.openai.as_ref(),
        ];
        p.api
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty() && normalize_base_url(u) == needle)
            || endpoints.into_iter().flatten().any(|ep| {
                !ep.base_url.trim().is_empty() && normalize_base_url(&ep.base_url) == needle
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-10-27(OpenAI ChatGPT 订阅):`openai-chatgpt` 预设必须与既有
    /// `openai`(API Key)条目**并存**且形态不同 —— 两条端点分属不同产品,
    /// 凭据不可互发。目录声明:仅 OAuth、三协议切片同端点、Responses
    /// 原生 wire、显式上游 flavor、浏览器 PKCE flow + Codex public client。
    #[test]
    fn catalog_has_openai_chatgpt_preset_distinct_from_openai_api_key() {
        let chatgpt = find("openai-chatgpt").expect("openai-chatgpt 必须在目录里");
        assert_eq!(chatgpt.family, "openai");
        assert_eq!(chatgpt.auth_kinds, vec!["oauth".to_string()]);
        // 三协议切片:Codex 原生 Responses + Chat / Anthropic 适配切片。
        assert_eq!(
            chatgpt.endpoints.openai.as_ref().unwrap().base_url,
            "https://chatgpt.com/backend-api/codex"
        );
        assert_eq!(
            chatgpt.endpoints.openai.as_ref().unwrap().wire.as_deref(),
            Some("responses")
        );
        assert_eq!(
            chatgpt.endpoints.chat.as_ref().unwrap().base_url,
            "https://chatgpt.com/backend-api/codex"
        );
        assert_eq!(
            chatgpt.endpoints.anthropic.as_ref().unwrap().base_url,
            "https://chatgpt.com/backend-api/codex"
        );
        // 显式上游 flavor(core 不按 host 猜)。
        assert_eq!(
            chatgpt.upstream_flavor,
            Some(UpstreamFlavor::ChatgptResponses)
        );
        // OAuth 声明:Codex 官方 public client + auth.openai.com 两端点。
        let oauth = chatgpt
            .oauth
            .as_ref()
            .expect("openai-chatgpt 必须声明 oauth");
        assert_eq!(oauth.flow, crate::oauth::OAuthFlow::BrowserLoopback);
        assert_eq!(oauth.client_id, "app_EMoamEEZ73f0CkXaXp7hrann");
        assert_eq!(
            oauth.authorization_endpoint.as_deref(),
            Some("https://auth.openai.com/oauth/authorize")
        );
        assert_eq!(
            oauth.token_endpoint.as_deref(),
            Some("https://auth.openai.com/oauth/token")
        );
        assert!(!oauth.coming);
        assert!(oauth.is_startable(), "browser flow 配置齐全必须可启动");
        // 静态模型目录:编译期清单(ChatGPT backend 无 /models 契约)。
        for id in ["gpt-6-astra", "gpt-6.1-sol", "gpt-6-sol"] {
            let m = chatgpt
                .models
                .iter()
                .find(|m| m.id == id)
                .unwrap_or_else(|| panic!("{id} 必须在静态目录里"));
            assert_eq!(m.context_window, Some(1_050_000));
            assert_eq!(m.max_output_tokens, Some(128_000));
            assert_eq!(m.thinking, Some(true));
            assert_eq!(m.vision, Some(true));
            assert!(m.thinking_efforts.iter().any(|e| e == "ultra"));
        }
        let luna = chatgpt
            .models
            .iter()
            .find(|m| m.id == "gpt-6-luna")
            .expect("gpt-6-luna 必须在静态目录里");
        assert!(!luna.thinking_efforts.iter().any(|e| e == "ultra"));
        for (id, context) in [("gpt-6.2-astra", 272_000), ("gpt-6.2-sol", 500_000)] {
            let row = chatgpt
                .models
                .iter()
                .find(|m| m.id == id)
                .unwrap_or_else(|| panic!("missing subscription candidate {id}"));
            assert_eq!(
                (row.thinking, row.context_window),
                (Some(true), Some(context))
            );
            assert_eq!(
                (row.vision, row.max_output_tokens),
                (Some(true), Some(128_000))
            );
            assert_eq!(
                row.thinking_efforts,
                ["low", "medium", "high", "xhigh", "max"]
            );
        }
        // 既有 `openai` API Key 条目形态不变(不回归)。
        let api_key = find("openai").expect("openai 必须在目录里");
        assert_eq!(api_key.auth_kinds, vec!["api_key".to_string()]);
        assert_eq!(
            api_key.endpoints.openai.as_ref().unwrap().base_url,
            "https://api.openai.com/v1"
        );
        assert_eq!(api_key.upstream_flavor, None);
        let api_key_oauth = api_key.oauth.as_ref().expect("openai 保留 oauth 留位");
        assert!(api_key_oauth.coming, "openai 仍是 coming 占位");
        assert!(!api_key_oauth.is_startable());
    }

    #[test]
    fn catalog_is_non_empty_and_contains_distilled_providers() {
        let c = catalog();
        assert!(c.len() > 100, "蒸馏快照应带来百级供应商,实际 {}", c.len());
        // opencode-go 纯来自蒸馏(无 overlay 条目)
        let go = find("opencode-go").expect("opencode-go 必须在目录里");
        assert_eq!(go.family, "openai");
        assert!(!go.models.is_empty());
    }

    /// M-6(2026-10-17 review):蒸馏单条缺 `api` 字段不再让整份解析失败
    /// (静默降级只剩 overlay)—— `#[serde(default)]` 收下后在
    /// `into_catalog` 单条跳过,其余条目不受影响(爆炸半径 = 单条)。
    #[test]
    fn distilled_entry_missing_api_is_skipped_not_fatal() {
        let json = r#"{
            "providers": [
                { "id": "good", "name": "Good", "api": "https://g.example/v1",
                  "family": "openai", "models": [ { "id": "m1" } ] },
                { "id": "no-api", "name": "NoApi", "family": "openai" },
                { "id": "blank-api", "name": "Blank", "api": "  ",
                  "family": "anthropic" }
            ]
        }"#;
        let parsed =
            serde_json::from_str::<DistilledFile>(json).expect("单条缺 api 不得让整份解析失败");
        let providers: Vec<CatalogProvider> = parsed
            .providers
            .into_iter()
            .filter_map(DistilledProvider::into_catalog)
            .collect();
        assert_eq!(providers.len(), 1, "缺 / 空白 api 的条目单条跳过");
        assert_eq!(providers[0].id, "good");
        assert_eq!(
            providers[0].endpoints.chat.as_ref().unwrap().base_url,
            "https://g.example/v1"
        );
    }

    #[test]
    fn overlay_augments_deepseek_with_three_protocol_endpoints() {
        let p = find("deepseek").expect("deepseek 必须在目录里");
        assert_eq!(
            p.endpoints.chat.as_ref().unwrap().base_url,
            "https://api.deepseek.com/v1"
        );
        assert_eq!(
            p.endpoints.anthropic.as_ref().unwrap().base_url,
            "https://api.deepseek.com/anthropic"
        );
        let openai = p.endpoints.openai.as_ref().unwrap();
        assert_eq!(openai.base_url, "https://api.deepseek.com/v1");
        assert_eq!(openai.wire.as_deref(), Some("both"));
        assert_eq!(p.featured, Some(10));
        assert_eq!(p.website.as_deref(), Some("https://platform.deepseek.com"));
        assert_eq!(p.auth_kinds, vec!["api_key".to_string()]);
        // 蒸馏模型列表保留(deepseek-flash 是蒸馏快照里的现行模型)
        assert!(p.models.iter().any(|m| m.id == "deepseek-flash"));
        assert!(!p.hidden);
    }

    /// 批次一 Task 3:overlay 的 provider 级 `extra_headers` 预填
    /// (OpenCodeGo / OpenCode Zen 强制 `x-opencode-session`)。合并口径
    /// 同 endpoints:写了的键覆盖、未写不动;纯 overlay 新条目整条自带。
    #[test]
    fn opencode_go_extra_headers_from_overlay() {
        let go = find("opencode-go").expect("opencode-go 必须在目录里");
        assert_eq!(
            go.extra_headers
                .get("x-opencode-session")
                .map(String::as_str),
            Some("$KAYA_SESSION_FINGERPRINT"),
            "OpenCodeGo 预填指纹哨兵"
        );
        let zen = find("opencode").expect("opencode 必须在目录里");
        assert_eq!(
            zen.extra_headers
                .get("x-opencode-session")
                .map(String::as_str),
            Some("$KAYA_SESSION_FINGERPRINT"),
            "OpenCode Zen 预填指纹哨兵"
        );
        // 未预填的条目为空表(不上 wire,不污染下游)。
        let deepseek = find("deepseek").expect("deepseek 必须在目录里");
        assert!(deepseek.extra_headers.is_empty());
    }

    /// 批次一 review 修复(2026-10-21):装配期 overlay 回填的五种口径 ——
    /// (a) 存量 provider 空 extra_headers 补上 overlay 键;(b) 自有值恒胜;
    /// (c) 自有额外键保留;(d) 无 preset_id / preset 无 overlay 头 → 原样;
    /// (e) `$KAYA_SESSION_FINGERPRINT` 哨兵字面量原样通过(请求期求值归
    /// `gateway::fingerprint`,本层不解释)。
    #[test]
    fn backfill_extra_headers_merges_overlay_with_user_values_winning() {
        // (a) 存量 provider(headline 场景:批次一前已配置的 OpenCodeGo)
        let merged = backfill_extra_headers_from_catalog(
            &std::collections::BTreeMap::new(),
            Some("opencode-go"),
        );
        assert_eq!(
            merged.get("x-opencode-session").map(String::as_str),
            Some("$KAYA_SESSION_FINGERPRINT"),
            "(a) 空表补上 overlay 键"
        );

        // (b) + (c) 自有值恒胜 + 自有额外键保留
        let own = std::collections::BTreeMap::from([
            ("x-opencode-session".to_string(), "user-fixed".to_string()),
            ("x-custom".to_string(), "mine".to_string()),
        ]);
        let merged = backfill_extra_headers_from_catalog(&own, Some("opencode-go"));
        assert_eq!(
            merged.get("x-opencode-session").map(String::as_str),
            Some("user-fixed"),
            "(b) 自有值覆盖 overlay 同键"
        );
        assert_eq!(
            merged.get("x-custom").map(String::as_str),
            Some("mine"),
            "(c) 自有额外键保留"
        );
        assert_eq!(merged.len(), 2, "overlay 同键不重复入账");

        // (d) 无 preset_id → 原样;preset 无 overlay 头(deepseek)→ 原样;
        // 未知 preset → 原样。
        assert!(backfill_extra_headers_from_catalog(&own, None) == own);
        assert!(backfill_extra_headers_from_catalog(&own, Some("deepseek")) == own);
        assert!(backfill_extra_headers_from_catalog(&own, Some("no-such-preset")) == own);

        // (e) 哨兵字面量原样通过(本层不求值)。
        let merged = backfill_extra_headers_from_catalog(
            &std::collections::BTreeMap::new(),
            Some("opencode"),
        );
        assert_eq!(
            merged.get("x-opencode-session").map(String::as_str),
            Some(crate::gateway::fingerprint::SESSION_FINGERPRINT_SENTINEL),
            "(e) 指纹哨兵原样携带"
        );
    }

    #[test]
    fn pure_overlay_providers_are_appended() {
        // ollama 是 models.dev 没有的本地供应商,整条来自 overlay
        let ollama = find("ollama").expect("ollama 必须来自纯 overlay");
        assert_eq!(ollama.name, "Ollama");
        assert_eq!(ollama.family, "openai");
        assert_eq!(ollama.featured, Some(90));
        assert_eq!(
            ollama.endpoints.chat.as_ref().unwrap().base_url,
            "http://localhost:11434/v1"
        );
        assert_eq!(ollama.api.as_deref(), Some("http://localhost:11434/v1"));
        // models.dev 的 openai / anthropic 条目 api 为空、openrouter 的
        // npm 不在协议白名单,三家都不进蒸馏 → 纯 overlay 补齐
        let openai = find("openai").expect("openai 必须来自纯 overlay");
        assert_eq!(openai.family, "openai");
        assert_eq!(
            openai.endpoints.openai.as_ref().unwrap().wire.as_deref(),
            Some("both")
        );
        let anthropic = find("anthropic").expect("anthropic 必须来自纯 overlay");
        assert_eq!(anthropic.family, "anthropic");
        assert_eq!(
            anthropic.endpoints.anthropic.as_ref().unwrap().base_url,
            "https://api.anthropic.com"
        );
        assert!(anthropic.endpoints.chat.is_none());
        assert!(find("openrouter").is_some());
        // custom 是空白模板:base_url 空、api 为 None
        let custom = find("custom").expect("custom 必须来自纯 overlay");
        assert_eq!(custom.api, None);
    }

    #[test]
    fn match_by_base_url_normalizes_trailing_slash_and_host_case() {
        // 尾斜杠归一:命中 deepseek
        assert_eq!(
            match_by_base_url("https://api.deepseek.com/v1/").map(|p| p.id.as_str()),
            Some("deepseek")
        );
        // host 大小写归一
        assert_eq!(
            match_by_base_url("https://API.DeepSeek.COM/v1").map(|p| p.id.as_str()),
            Some("deepseek")
        );
        // trim + anthropic 协议端点也参与匹配
        assert_eq!(
            match_by_base_url("  https://api.moonshot.cn/anthropic  ").map(|p| p.id.as_str()),
            Some("moonshotai-cn")
        );
        // 空串与未知 URL 不命中
        assert!(match_by_base_url("").is_none());
        assert!(match_by_base_url("https://unknown.example.com/v1").is_none());
    }

    #[test]
    fn normalize_base_url_drops_only_explicit_default_ports() {
        assert_eq!(
            normalize_base_url("https://api.deepseek.com:443/v1"),
            normalize_base_url("https://api.deepseek.com/v1")
        );
        assert_eq!(
            normalize_base_url("http://localhost:80/v1"),
            normalize_base_url("http://localhost/v1")
        );
        assert_eq!(
            normalize_base_url("https://api.deepseek.com:444/v1"),
            "https://api.deepseek.com:444/v1"
        );
    }

    #[test]
    fn hidden_overlay_entries_are_filtered_out() {
        // github-copilot 在蒸馏快照里,但 overlay 黑名单(hidden)后不得出现
        assert!(find("github-copilot").is_none());
        assert!(
            !catalog().iter().any(|p| p.hidden),
            "catalog() 不得含 hidden 条目"
        );
    }

    #[test]
    fn cn_presets_attach_to_host_matching_variants() {
        // 预设的 .cn 端点挂到蒸馏里 host 一致的变体(id 判定见 overlay 头注释)
        let kimi = find("moonshotai-cn").unwrap();
        assert_eq!(
            kimi.endpoints.anthropic.as_ref().unwrap().base_url,
            "https://api.moonshot.cn/anthropic"
        );
        let glm = find("zhipuai").unwrap();
        assert_eq!(
            glm.endpoints.anthropic.as_ref().unwrap().base_url,
            "https://open.bigmodel.cn/api/anthropic"
        );
        let qwen = find("alibaba-cn").unwrap();
        assert_eq!(
            qwen.endpoints.chat.as_ref().unwrap().base_url,
            "https://dashscope.aliyuncs.com/compatible-mode/v1"
        );
        let sf = find("siliconflow-cn").unwrap();
        assert_eq!(
            sf.endpoints.chat.as_ref().unwrap().base_url,
            "https://api.siliconflow.cn/v1"
        );
        let kimi_plan = find("kimi-code-plan-cn").unwrap();
        assert_eq!(
            kimi_plan.endpoints.openai.as_ref().unwrap().wire.as_deref(),
            Some("both")
        );
    }

    /// M-9(2026-10-17 review):moonshotai 国际站的三协议端点知识由
    /// overlay 补齐(蒸馏只有 openai 族 api);与中国站同构但不互拷
    /// (两站 key 不通用),且不带 featured 排序键。
    #[test]
    fn moonshotai_international_endpoints_from_overlay() {
        let p = find("moonshotai").expect("moonshotai 必须在目录里");
        assert_eq!(
            p.endpoints.chat.as_ref().unwrap().base_url,
            "https://api.moonshot.ai/v1"
        );
        assert_eq!(
            p.endpoints.anthropic.as_ref().unwrap().base_url,
            "https://api.moonshot.ai/anthropic"
        );
        assert_eq!(
            p.endpoints.openai.as_ref().unwrap().base_url,
            "https://api.moonshot.ai/v1"
        );
        assert_eq!(p.website.as_deref(), Some("https://platform.moonshot.ai"));
        assert_eq!(p.featured, None, "国际站不占排序键");
        // 中国站端点不被国际站覆盖(两站不互拷)。
        let cn = find("moonshotai-cn").unwrap();
        assert_eq!(
            cn.endpoints.anthropic.as_ref().unwrap().base_url,
            "https://api.moonshot.cn/anthropic"
        );
        assert_eq!(cn.featured, Some(20));
    }

    #[test]
    fn distilled_only_providers_derive_endpoints_from_family() {
        // 无 overlay 的 openai 族:chat / openai 端点由 api 派生
        // (2026-10-21 快照刷新:上游把 opencode 系端点挪到 `/openai/v1`)。
        let go = find("opencode-go").unwrap();
        assert_eq!(
            go.endpoints.chat.as_ref().unwrap().base_url,
            "https://opencode.ai/inference/go/openai/v1"
        );
        assert_eq!(
            go.endpoints.openai.as_ref().unwrap().base_url,
            "https://opencode.ai/inference/go/openai/v1"
        );
        assert!(go.endpoints.anthropic.is_none());
        assert_eq!(
            go.api.as_deref(),
            Some("https://opencode.ai/inference/go/openai/v1")
        );
        assert_eq!(go.featured, None);
        assert_eq!(go.auth_kinds, vec!["api_key".to_string()]);
    }

    #[test]
    fn featured_keys_are_unique_and_small_first_ordering_keys() {
        let mut seen: Vec<u32> = catalog().iter().filter_map(|p| p.featured).collect();
        let n = seen.len();
        assert!(n >= 13, "13 条预设都应有 featured 键,实际 {n}");
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), n, "featured 排序键不得重复");
    }

    #[test]
    fn vision_flag_survives_distillation() {
        // 蒸馏只保留 vision = true 的键;含 vision 模型的供应商应能读到
        let has_vision = catalog()
            .iter()
            .any(|p| p.models.iter().any(|m| m.vision == Some(true)));
        assert!(has_vision, "蒸馏快照应含 vision=true 的模型");
    }

    // ── 能力 / 思考档位(2026-10-23)──

    /// 蒸馏快照的 `modalities.input` / `reasoning_options` / `tool_call`
    /// 必须落到目录条目的 `input_modalities` / `thinking_efforts` /
    /// `tool_use` —— 这三组字段是能力匹配与思考档位的唯一事实源,静默
    /// 全丢时没有别的断言会响。
    #[test]
    fn distilled_capability_fields_survive_into_catalog() {
        let all = catalog();
        let models = || all.iter().flat_map(|p| p.models.iter());
        assert!(
            models().any(|m| m.input_modalities.iter().any(|x| x == "image")),
            "快照应含 image 输入模态"
        );
        assert!(
            models().any(|m| m.input_modalities.iter().any(|x| x == "audio")),
            "快照应含 audio 输入模态"
        );
        assert!(
            models().any(|m| m.input_modalities.iter().any(|x| x == "video")),
            "快照应含 video 输入模态"
        );
        assert!(
            models().any(|m| !m.thinking_efforts.is_empty()),
            "快照应含思考档位"
        );
        assert!(
            models().any(|m| m.tool_use == Some(true)),
            "快照应含 tool_use 声明"
        );
    }

    /// 能力 / 档位与数值字段走同一条查表实现(精确 → 归一化变体);
    /// 未知返回**空 / None**,不得退化成「只有 text」或「不支持档位」。
    #[test]
    fn capability_lookup_normalizes_and_keeps_unknown_distinct() {
        let row =
            |id: &str, modalities: &[&str], efforts: &[&str], tool: Option<bool>| DistilledModel {
                id: id.to_string(),
                vision: None,
                thinking: None,
                thinking_efforts: efforts.iter().map(|s| s.to_string()).collect(),
                input_modalities: modalities.iter().map(|s| s.to_string()).collect(),
                tool_use: tool,
                context_window: None,
                max_output_tokens: None,
            };
        let p = CatalogProvider::from_distilled(DistilledProvider {
            id: "acme".to_string(),
            name: "Acme".to_string(),
            api: "https://api.acme.example/v1".to_string(),
            family: "openai".to_string(),
            models: vec![row(
                "m1[1m]",
                &["text", "image"],
                &["low", "high"],
                Some(true),
            )],
        });
        assert_eq!(
            p.input_modalities_for_model("m1[1m]"),
            vec!["text".to_string(), "image".to_string()],
            "精确命中"
        );
        assert_eq!(
            p.input_modalities_for_model("m1"),
            vec!["text".to_string(), "image".to_string()],
            "归一化变体命中"
        );
        assert_eq!(
            p.thinking_efforts_for_model("m1"),
            vec!["low".to_string(), "high".to_string()]
        );
        assert_eq!(p.tool_use_for_model("m1"), Some(true));
        assert!(p.input_modalities_for_model("no-such-model").is_empty());
        assert!(p.thinking_efforts_for_model("no-such-model").is_empty());
        assert_eq!(p.tool_use_for_model("no-such-model"), None);
    }

    /// overlay 的同 id 模型行:能力 / 档位是 Vec —— **非空才覆盖**,
    /// 空表 = 未写该键(不动蒸馏值);`tool_use` 是 Option,Some 才覆盖。
    #[test]
    fn overlay_capabilities_replace_only_when_declared() {
        let distilled = DistilledModel {
            id: "m1".to_string(),
            vision: None,
            thinking: None,
            thinking_efforts: vec!["low".to_string()],
            input_modalities: vec!["text".to_string(), "image".to_string()],
            tool_use: Some(true),
            context_window: None,
            max_output_tokens: None,
        };
        let mut p = CatalogProvider::from_distilled(DistilledProvider {
            id: "acme".to_string(),
            name: "Acme".to_string(),
            api: "https://api.acme.example/v1".to_string(),
            family: "openai".to_string(),
            models: vec![distilled],
        });
        let overlay_row =
            |efforts: &[&str], modalities: &[&str], tool: Option<bool>| DistilledModel {
                id: "m1".to_string(),
                vision: None,
                thinking: None,
                thinking_efforts: efforts.iter().map(|s| s.to_string()).collect(),
                input_modalities: modalities.iter().map(|s| s.to_string()).collect(),
                tool_use: tool,
                context_window: None,
                max_output_tokens: None,
            };
        let overlay = |row: DistilledModel| OverlayProvider {
            id: "acme".to_string(),
            name: None,
            family: None,
            featured: None,
            website: None,
            auth_kinds: None,
            hidden: false,
            endpoints: OverlayEndpoints::default(),
            models: vec![row],
            oauth: None,
            extra_headers: None,
            upstream: None,
        };

        // 全空 = 未写:蒸馏值全部保留。
        p.apply_overlay(&overlay(overlay_row(&[], &[], None)));
        assert_eq!(
            p.thinking_efforts_for_model("m1"),
            vec!["low".to_string()],
            "overlay 未写档位不得摘除蒸馏值"
        );
        assert_eq!(
            p.input_modalities_for_model("m1"),
            vec!["text".to_string(), "image".to_string()],
            "overlay 未写模态不得摘除蒸馏值"
        );
        assert_eq!(
            p.tool_use_for_model("m1"),
            Some(true),
            "overlay 未写 tool_use 不得摘除蒸馏值"
        );

        // 非空 / Some = 覆盖(人工核实的渠道真实能力)。
        p.apply_overlay(&overlay(overlay_row(
            &["max"],
            &["text", "image", "video"],
            Some(false),
        )));
        assert_eq!(p.thinking_efforts_for_model("m1"), vec!["max".to_string()]);
        assert_eq!(
            p.input_modalities_for_model("m1"),
            vec!["text".to_string(), "image".to_string(), "video".to_string()]
        );
        assert_eq!(p.tool_use_for_model("m1"), Some(false));
    }

    // ── 上下文窗口(context_window)──

    /// 蒸馏快照的 `limit.context` → 目录条目的 `context_window`
    /// (2026-10-21,模型上下文窗口修复):快照里带窗口的模型必须能读到值。
    #[test]
    fn distilled_context_window_survives_into_catalog() {
        let p = find("kimi-code-plan-cn").expect("kimi-code-plan-cn 必须在目录里");
        let model = p
            .models
            .iter()
            .find(|m| m.id == "kimi-for-coding")
            .expect("快照应含 kimi-for-coding");
        assert_eq!(
            model.context_window,
            Some(1_048_576),
            "1M 上下文的模型必须带 context_window"
        );
    }

    /// 蒸馏快照的 `limit.output` → 目录条目的 `max_output_tokens`
    /// (2026-10-21 review 阻塞修复:opencode `limit.output` 必填,没有
    /// 数据源下游只能写 0 —— 会被当 max_tokens clamp 掐死生成)。
    #[test]
    fn distilled_max_output_tokens_survives_into_catalog() {
        let p = find("kimi-code-plan-cn").expect("kimi-code-plan-cn 必须在目录里");
        let model = p
            .models
            .iter()
            .find(|m| m.id == "kimi-for-coding")
            .expect("快照应含 kimi-for-coding");
        assert_eq!(
            model.max_output_tokens,
            Some(32_768),
            "蒸馏的输出上限必须带 max_output_tokens"
        );
        // 查表口径与 context_window 相同(精确 + 归一化,provider 级)。
        assert_eq!(
            p.max_output_for_model("kimi-for-coding"),
            Some(32_768),
            "精确命中"
        );
        assert_eq!(p.max_output_for_model("no-such-model"), None, "未知 = None");
    }

    /// overlay 的模型条目**同 id 覆盖**蒸馏值 —— 这就是「按端点人工核实」
    /// 层(官方值与渠道真实值不符时在 overlay 修正);同 id 未写的键不动。
    #[test]
    fn overlay_model_overrides_distilled_context_window() {
        let mut p = CatalogProvider::from_distilled(DistilledProvider {
            id: "acme".to_string(),
            name: "Acme".to_string(),
            api: "https://api.acme.example/v1".to_string(),
            family: "openai".to_string(),
            models: vec![DistilledModel {
                id: "m1".to_string(),
                vision: Some(true),
                thinking: None,
                thinking_efforts: Vec::new(),
                input_modalities: Vec::new(),
                tool_use: None,
                context_window: Some(262_144),
                max_output_tokens: Some(8_192),
            }],
        });
        assert_eq!(p.models[0].context_window, Some(262_144));

        let overlay = OverlayProvider {
            id: "acme".to_string(),
            name: None,
            family: None,
            featured: None,
            website: None,
            auth_kinds: None,
            hidden: false,
            endpoints: OverlayEndpoints::default(),
            models: vec![DistilledModel {
                id: "m1".to_string(),
                vision: None,
                thinking: None,
                thinking_efforts: Vec::new(),
                input_modalities: Vec::new(),
                tool_use: None,
                context_window: Some(1_048_576),
                max_output_tokens: None,
            }],
            oauth: None,
            extra_headers: None,
            upstream: None,
        };
        p.apply_overlay(&overlay);
        assert_eq!(
            p.models[0].context_window,
            Some(1_048_576),
            "overlay 同 id 覆盖蒸馏的 context_window"
        );
        assert_eq!(
            p.models[0].vision,
            Some(true),
            "overlay 未写 vision 不得摘除"
        );
        assert_eq!(
            p.models[0].max_output_tokens,
            Some(8_192),
            "overlay 未写 max_output_tokens 不得摘除"
        );
        assert_eq!(p.models.len(), 1, "同 id 不得追加重复行");
    }

    /// overlay 同 id 覆盖 `max_output_tokens`(「按端点人工核实」层对输出
    /// 上限同样生效)。
    #[test]
    fn overlay_model_overrides_distilled_max_output_tokens() {
        let mut p = CatalogProvider::from_distilled(DistilledProvider {
            id: "acme".to_string(),
            name: "Acme".to_string(),
            api: "https://api.acme.example/v1".to_string(),
            family: "openai".to_string(),
            models: vec![DistilledModel {
                id: "m1".to_string(),
                vision: None,
                thinking: None,
                thinking_efforts: Vec::new(),
                input_modalities: Vec::new(),
                tool_use: None,
                context_window: None,
                max_output_tokens: Some(8_192),
            }],
        });
        let overlay = OverlayProvider {
            id: "acme".to_string(),
            name: None,
            family: None,
            featured: None,
            website: None,
            auth_kinds: None,
            hidden: false,
            endpoints: OverlayEndpoints::default(),
            models: vec![DistilledModel {
                id: "m1".to_string(),
                vision: None,
                thinking: None,
                thinking_efforts: Vec::new(),
                input_modalities: Vec::new(),
                tool_use: None,
                context_window: None,
                max_output_tokens: Some(65_536),
            }],
            oauth: None,
            extra_headers: None,
            upstream: None,
        };
        p.apply_overlay(&overlay);
        assert_eq!(p.models[0].max_output_tokens, Some(65_536));
        assert_eq!(
            p.models[0].context_window, None,
            "overlay 未写 context_window 不得改变"
        );
    }

    /// overlay 可以**新增**模型行(目录快照没有、但这家端点确实有的模型)
    /// 并带上人工核实的窗口值。
    #[test]
    fn overlay_can_add_model_row_with_context_window() {
        let mut p = CatalogProvider::from_distilled(DistilledProvider {
            id: "acme".to_string(),
            name: "Acme".to_string(),
            api: "https://api.acme.example/v1".to_string(),
            family: "openai".to_string(),
            models: Vec::new(),
        });
        let overlay = OverlayProvider {
            id: "acme".to_string(),
            name: None,
            family: None,
            featured: None,
            website: None,
            auth_kinds: None,
            hidden: false,
            endpoints: OverlayEndpoints::default(),
            models: vec![DistilledModel {
                id: "m-private".to_string(),
                vision: None,
                thinking: None,
                thinking_efforts: Vec::new(),
                input_modalities: Vec::new(),
                tool_use: None,
                context_window: Some(131_072),
                max_output_tokens: Some(4_096),
            }],
            oauth: None,
            extra_headers: None,
            upstream: None,
        };
        p.apply_overlay(&overlay);
        assert_eq!(p.models.len(), 1);
        assert_eq!(p.models[0].id, "m-private");
        assert_eq!(p.models[0].context_window, Some(131_072));
        assert_eq!(p.models[0].max_output_tokens, Some(4_096));
    }

    /// 模型 id 归一化(查表口径):剥 `vendor/` 前缀、`:variant` 后缀、
    /// `[...]` 形态标记,小写。
    #[test]
    fn normalize_model_id_strips_vendor_variant_and_bracket_markers() {
        assert_eq!(normalize_model_id("kimi-k3[1m]"), "kimi-k3");
        assert_eq!(normalize_model_id("  Kimi-K3  "), "kimi-k3");
        assert_eq!(normalize_model_id("openai/gpt-4o"), "gpt-4o");
        assert_eq!(normalize_model_id("gpt-4o:free"), "gpt-4o");
        assert_eq!(
            normalize_model_id("meta-llama/Llama-3.3-70B"),
            "llama-3.3-70b"
        );
        assert_eq!(normalize_model_id(""), "");
    }

    /// 查表命中:`kimi-k3[1m]` 这类变体标记必须能查到 `kimi-k3` 的窗口值
    /// (否则 1M 变体永远回落默认值)。
    #[test]
    fn context_window_lookup_normalizes_model_id() {
        let p = find("moonshotai-cn").expect("moonshotai-cn 必须在目录里");
        let expected = p
            .models
            .iter()
            .find(|m| m.id == "kimi-k3")
            .and_then(|m| m.context_window)
            .expect("kimi-k3 必须带窗口值");
        assert_eq!(p.context_window_for_model("kimi-k3[1m]"), Some(expected));
        assert_eq!(p.context_window_for_model("kimi-k3"), Some(expected));
        assert_eq!(p.context_window_for_model("no-such-model"), None);
    }

    /// **不设**跨 provider 兜底查表(2026-10-21 review I2):同一模型 id
    /// 在不同部署的窗口差很多(glm-5.2 从 200K 到 1M),跨 provider 兜底会
    /// 把「别家的窗口值」写进库并以「已知」身份落库(mergeMissing 下永不
    /// 被纠正)—— 错的合理值比 None 更糟。查表只在 provider 级进行
    /// (preset / base_url 反查命中的那家)。
    #[test]
    fn no_cross_provider_context_window_fallback() {
        // glm-5.2 在多家目录条目里窗口不一致;provider 级查不到就返回 None,
        // 绝不跨 provider 猜。
        let p = find("ollama").expect("ollama 必须在目录里");
        assert_eq!(p.context_window_for_model("glm-5.2"), None);
        assert_eq!(p.context_window_for_model("deepseek-v3.2"), None);
        // provider 级查表照常工作(精确 + 归一化)。
        let kimi = find("moonshotai-cn").expect("moonshotai-cn 必须在目录里");
        let expected = kimi
            .models
            .iter()
            .find(|m| m.id == "kimi-k3")
            .and_then(|m| m.context_window)
            .expect("kimi-k3 必须带窗口值");
        assert_eq!(kimi.context_window_for_model("kimi-k3[1m]"), Some(expected));
    }

    /// 归一化回落要求同 vendor 前缀(2026-10-22):`normalize_model_id` 只取
    /// 最后一个 `/` 段,`a/x` 与 `b/x` 归一后都是 `x`。查 `a/x`(该行没值)
    /// 不得拿到 `b/x` 的值 —— 那是「另一家部署」的窗口,以「已知」身份落库
    /// (mergeMissing 下永不被纠正)比 None 更糟。精确命中即定案的语义不变;
    /// 一侧无 vendor 的查询维持既有语义(查 `y` 命中目录里的 `openai/y`)。
    #[test]
    fn normalized_lookup_requires_same_vendor_prefix() {
        let p = CatalogProvider::from_distilled(DistilledProvider {
            id: "acme".to_string(),
            name: "Acme".to_string(),
            api: "https://api.acme.example/v1".to_string(),
            family: "openai".to_string(),
            models: vec![
                DistilledModel {
                    id: "a/x".to_string(),
                    vision: None,
                    thinking: None,
                    thinking_efforts: Vec::new(),
                    input_modalities: Vec::new(),
                    tool_use: None,
                    context_window: None,
                    max_output_tokens: None,
                },
                DistilledModel {
                    id: "b/x".to_string(),
                    vision: None,
                    thinking: None,
                    thinking_efforts: Vec::new(),
                    input_modalities: Vec::new(),
                    tool_use: None,
                    context_window: Some(5000),
                    max_output_tokens: None,
                },
                DistilledModel {
                    id: "openai/y".to_string(),
                    vision: None,
                    thinking: None,
                    thinking_efforts: Vec::new(),
                    input_modalities: Vec::new(),
                    tool_use: None,
                    context_window: Some(9000),
                    max_output_tokens: None,
                },
            ],
        });
        // 同前缀才算一族:`a/x` 只认 `a/x`(该行无值 → 未知,不借 `b/x`)。
        assert_eq!(p.context_window_for_model("a/x"), None);
        assert_eq!(
            p.context_window_for_model("a/x[1m]"),
            None,
            "变体标记不改 vendor 判定"
        );
        // 同 vendor 的归一化命中照常工作(大小写 / 变体标记)。
        assert_eq!(p.context_window_for_model("b/x"), Some(5000));
        assert_eq!(
            p.context_window_for_model("B/X"),
            Some(5000),
            "大小写不敏感"
        );
        // 无 vendor 的查询维持既有语义。
        assert_eq!(
            p.context_window_for_model("y"),
            Some(9000),
            "无前缀查询仍可命中带前缀行"
        );
        // 三个字段共用同一实现:输出上限 / thinking 同享这道闸。
        assert_eq!(p.max_output_for_model("a/x"), None);
        assert!(!p.thinking_for_model("a/x"));
    }

    /// 防呆下限(2026-10-21 round-3 review Minor):< 1K 的目录值(非 chat
    /// 模型的真实窗口,如 embedding / 图像 / 语音)在查表收口处归一为
    /// None —— 三个消费方(在线合并 / 快照兜底 / 投影回填)都过
    /// `context_window_for_model`,与前端编辑控件 / upsert 漏斗同一口径。
    #[test]
    fn context_window_below_1k_is_treated_as_unknown() {
        // 快照里真实存在 < 1K 的窗口值(whisper / imagen / embedding)。
        let evroc = find("evroc").expect("evroc 必须在目录里");
        let whisper = evroc
            .models
            .iter()
            .find(|m| m.id == "openai/whisper-large-v3")
            .expect("evroc 应含 whisper-large-v3");
        assert_eq!(
            whisper.context_window,
            Some(448),
            "测试前提:目录值 < 1K 确实存在"
        );
        assert_eq!(
            evroc.context_window_for_model("openai/whisper-large-v3"),
            None,
            "< 1K 归一为 None(未知),不写进 chat agent 配置"
        );
    }

    // ── 思考能力(thinking,2026-10-22)──

    /// 蒸馏快照的 `reasoning === true` → 目录条目的 `thinking`:快照里
    /// kimi-k3 必须带 thinking 标记;查表口径与 context_window 相同
    /// (精确 + 归一化,provider 级),未知 = false。
    #[test]
    fn distilled_thinking_survives_into_catalog() {
        let p = find("moonshotai-cn").expect("moonshotai-cn 必须在目录里");
        assert!(
            p.models
                .iter()
                .any(|m| m.id == "kimi-k3" && m.thinking == Some(true)),
            "kimi-k3(reasoning=true)必须带 thinking 标记"
        );
        assert!(p.thinking_for_model("kimi-k3"), "精确命中");
        assert!(p.thinking_for_model("kimi-k3[1m]"), "归一化命中");
        assert!(!p.thinking_for_model("no-such-model"), "未知 = false");
        assert!(!p.thinking_for_model(""), "空串 = false");
    }

    /// overlay 同 id 模型行的 `thinking` 覆盖蒸馏值(人工核实层);
    /// 未写的键不动。
    #[test]
    fn overlay_model_overrides_distilled_thinking() {
        let mut p = CatalogProvider::from_distilled(DistilledProvider {
            id: "acme".to_string(),
            name: "Acme".to_string(),
            api: "https://api.acme.example/v1".to_string(),
            family: "openai".to_string(),
            models: vec![DistilledModel {
                id: "m1".to_string(),
                vision: None,
                thinking: Some(true),
                thinking_efforts: Vec::new(),
                input_modalities: Vec::new(),
                tool_use: None,
                context_window: None,
                max_output_tokens: None,
            }],
        });
        assert!(p.thinking_for_model("m1"));
        // overlay 未写 thinking:不摘除蒸馏值。
        let untouched = OverlayProvider {
            id: "acme".to_string(),
            name: None,
            family: None,
            featured: None,
            website: None,
            auth_kinds: None,
            hidden: false,
            endpoints: OverlayEndpoints::default(),
            models: vec![DistilledModel {
                id: "m1".to_string(),
                vision: None,
                thinking: None,
                thinking_efforts: Vec::new(),
                input_modalities: Vec::new(),
                tool_use: None,
                context_window: Some(100_000),
                max_output_tokens: None,
            }],
            oauth: None,
            extra_headers: None,
            upstream: None,
        };
        p.apply_overlay(&untouched);
        assert!(p.thinking_for_model("m1"), "overlay 未写 thinking 不得摘除");
        // overlay 显式写 false:覆盖蒸馏值(人工核实的渠道实为非思考模型)。
        let off = OverlayProvider {
            models: vec![DistilledModel {
                id: "m1".to_string(),
                vision: None,
                thinking: Some(false),
                thinking_efforts: Vec::new(),
                input_modalities: Vec::new(),
                tool_use: None,
                context_window: None,
                max_output_tokens: None,
            }],
            ..untouched
        };
        p.apply_overlay(&off);
        assert!(
            !p.thinking_for_model("m1"),
            "overlay 显式 false 覆盖蒸馏 true"
        );
    }

    /// 2026-10-22 review 修复:精确命中的显式 `Some(false)`(人工核实
    /// 「这个渠道的该模型不支持思考」)**不得**被同族兄弟变体的
    /// `Some(true)` 推翻 —— 归一化回落只适用于「精确命中但字段未声明」。
    #[test]
    fn exact_hit_false_is_not_overridden_by_sibling_variant() {
        let p = CatalogProvider::from_distilled(DistilledProvider {
            id: "acme".to_string(),
            name: "Acme".to_string(),
            api: "https://api.acme.example/v1".to_string(),
            family: "openai".to_string(),
            models: vec![
                DistilledModel {
                    id: "m1".to_string(),
                    vision: None,
                    // 人工核实层:该模型在这个渠道**不支持**思考。
                    thinking: Some(false),
                    thinking_efforts: Vec::new(),
                    input_modalities: Vec::new(),
                    tool_use: None,
                    context_window: None,
                    max_output_tokens: None,
                },
                DistilledModel {
                    // 同族兄弟变体(归一化后同 id)支持思考。
                    id: "m1[1m]".to_string(),
                    vision: None,
                    thinking: Some(true),
                    thinking_efforts: Vec::new(),
                    input_modalities: Vec::new(),
                    tool_use: None,
                    context_window: None,
                    max_output_tokens: None,
                },
            ],
        });
        assert!(
            !p.thinking_for_model("m1"),
            "精确命中的显式 false 必须胜出,不能被兄弟变体的 true 推翻"
        );
        // 兄弟变体本身仍是 true(精确命中它自己)。
        assert!(p.thinking_for_model("m1[1m]"));

        // 精确命中但字段未声明(None)→ 继续走归一化回落(兄弟 true 命中)。
        let mut p2 = CatalogProvider::from_distilled(DistilledProvider {
            id: "acme2".to_string(),
            name: "Acme2".to_string(),
            api: "https://api.acme2.example/v1".to_string(),
            family: "openai".to_string(),
            models: vec![
                DistilledModel {
                    id: "m1".to_string(),
                    vision: None,
                    thinking: None,
                    thinking_efforts: Vec::new(),
                    input_modalities: Vec::new(),
                    tool_use: None,
                    context_window: None,
                    max_output_tokens: None,
                },
                DistilledModel {
                    id: "m1[1m]".to_string(),
                    vision: None,
                    thinking: Some(true),
                    thinking_efforts: Vec::new(),
                    input_modalities: Vec::new(),
                    tool_use: None,
                    context_window: None,
                    max_output_tokens: None,
                },
            ],
        });
        assert!(
            p2.thinking_for_model("m1"),
            "精确命中但未声明 → 继续归一化回落(兄弟 true)"
        );
        // overlay 写 None **不覆盖**蒸馏值(未写不摘除的合并语义)。
        let untouched = OverlayProvider {
            id: "acme2".to_string(),
            name: None,
            family: None,
            featured: None,
            website: None,
            auth_kinds: None,
            hidden: false,
            endpoints: OverlayEndpoints::default(),
            models: vec![DistilledModel {
                id: "m1".to_string(),
                vision: None,
                thinking: None,
                thinking_efforts: Vec::new(),
                input_modalities: Vec::new(),
                tool_use: None,
                context_window: None,
                max_output_tokens: None,
            }],
            oauth: None,
            extra_headers: None,
            upstream: None,
        };
        p2.apply_overlay(&untouched);
        assert!(
            p2.thinking_for_model("m1"),
            "overlay 未写 thinking 不得摘除蒸馏值"
        );
    }

    /// 2026-10-22 review R4-4:`thinking` 与同文件的数值字段(上下文窗口 /
    /// 输出上限)走**同一条查表实现** —— 归一化回落取「第一条有值者
    /// 胜出」,不再是「任一变体为 true 即 true」(后者会把兄弟变体里
    /// 显式的 `false` 静默丢弃)。
    #[test]
    fn thinking_normalized_fallback_takes_first_declared_variant() {
        // 同族三行:本体未声明、`[1m]` 变体 true、`[2m]` 变体 false。
        let rows = |thinking: [Option<bool>; 3]| {
            let row = |id: &str, thinking: Option<bool>| DistilledModel {
                id: id.to_string(),
                vision: None,
                thinking,
                thinking_efforts: Vec::new(),
                input_modalities: Vec::new(),
                tool_use: None,
                context_window: None,
                max_output_tokens: None,
            };
            vec![
                row("m1", thinking[0]),
                row("m1[1m]", thinking[1]),
                row("m1[2m]", thinking[2]),
            ]
        };
        let provider = |id: &str, thinking: [Option<bool>; 3]| {
            CatalogProvider::from_distilled(DistilledProvider {
                id: id.to_string(),
                name: id.to_string(),
                api: format!("https://api.{id}.example/v1"),
                family: "openai".to_string(),
                models: rows(thinking),
            })
        };

        // 本体未声明 → 归一化回落取**第一条有值者**(`[1m]` 的 true)。
        let p = provider("acme", [None, Some(true), Some(false)]);
        assert!(
            p.thinking_for_model("m1"),
            "归一化回落取第一条有值者(此形态是 [1m] 的 true)"
        );
        // 顺序反过来:第一条有值者是 `[1m]` 的显式 false —— 它必须胜出,
        // 不得被后面的 `[2m]` 的 true 推翻(与精确命中同一条原则)。
        let p2 = provider("acme2", [None, Some(false), Some(true)]);
        assert!(
            !p2.thinking_for_model("m1"),
            "显式 false 必须胜出,不得被后面的兄弟变体 true 推翻"
        );
        // 精确命中各自不变。
        assert!(!p2.thinking_for_model("m1[1m]"));
        assert!(p2.thinking_for_model("m1[2m]"));
        // 数值字段同口径:同族两行分别带窗口值 → 取第一条有值者。
        let mut p3 = provider("acme3", [None, None, None]);
        p3.models[1].context_window = Some(262_144);
        p3.models[2].context_window = Some(1_048_576);
        assert_eq!(
            p3.context_window_for_model("m1"),
            Some(262_144),
            "数值字段与思考能力走同一条查表实现"
        );
    }

    /// Phase 3 Task 1:Kimi Coding Plan 同时支持 api_key / oauth,且带
    /// 完整 device_code 配置(官方 public client_id + 两端点)。
    #[test]
    fn kimi_code_plan_declares_oauth_device_flow() {
        let p = find("kimi-code-plan-cn").expect("kimi-code-plan-cn 必须在目录里");
        assert_eq!(
            p.auth_kinds,
            vec!["api_key".to_string(), "oauth".to_string()]
        );
        let oauth = p.oauth.as_ref().expect("kimi-code-plan-cn 必须声明 oauth");
        assert_eq!(oauth.flow, crate::oauth::OAuthFlow::DeviceCode);
        assert_eq!(oauth.client_id, "17e5f671-d194-4dfb-9706-5516cb48c098");
        assert_eq!(
            oauth.device_authorization_endpoint.as_deref(),
            Some("https://auth.kimi.com/api/oauth/device_authorization")
        );
        assert_eq!(
            oauth.token_endpoint.as_deref(),
            Some("https://auth.kimi.com/api/oauth/token")
        );
        assert!(!oauth.coming);
        assert!(oauth.is_startable());
    }

    /// Phase 3 Task 1:OpenAI / Anthropic 目录留位 —— 声明 oauth 但
    /// coming=true(无 client_id,未取得官方第三方授权前不可启动);
    /// auth_kinds 不因留位变化;无 oauth 声明的条目恒 None。
    #[test]
    fn coming_oauth_providers_are_declared_but_not_startable() {
        for id in ["openai", "anthropic"] {
            let p = find(id).unwrap();
            let oauth = p
                .oauth
                .as_ref()
                .unwrap_or_else(|| panic!("{id} 必须声明 oauth 占位"));
            assert!(oauth.coming, "{id} 必须 coming=true");
            assert!(oauth.client_id.is_empty(), "{id} 占位不带 client_id");
            assert!(!oauth.is_startable(), "{id} coming 不得可启动");
            assert_eq!(
                p.auth_kinds,
                vec!["api_key".to_string()],
                "{id} 留位不改变 auth_kinds"
            );
        }
        assert!(find("deepseek").unwrap().oauth.is_none());
        assert!(find("custom").unwrap().oauth.is_none());
    }

    /// Phase 3 Task 1:overlay 合并语义 —— 同 id 条目的 oauth 块与
    /// auth_kinds 一样是「写了的键整体覆盖」;未写的键保留。
    #[test]
    fn overlay_oauth_block_merges_over_distilled_entry() {
        let distilled = DistilledProvider {
            id: "acme".to_string(),
            name: "Acme".to_string(),
            api: "https://api.acme.example/v1".to_string(),
            family: "openai".to_string(),
            models: Vec::new(),
        };
        let mut p = CatalogProvider::from_distilled(distilled);
        assert!(p.oauth.is_none(), "蒸馏条目缺省无 oauth");
        let overlay = OverlayProvider {
            id: "acme".to_string(),
            name: None,
            family: None,
            featured: None,
            website: None,
            auth_kinds: Some(vec!["api_key".to_string(), "oauth".to_string()]),
            hidden: false,
            endpoints: OverlayEndpoints::default(),
            models: Vec::new(),
            oauth: Some(crate::oauth::OAuthConfig {
                flow: crate::oauth::OAuthFlow::DeviceCode,
                client_id: "cid".to_string(),
                device_authorization_endpoint: Some("https://auth.example/device".to_string()),
                token_endpoint: Some("https://auth.example/token".to_string()),
                verification_url: None,
                authorization_endpoint: None,
                coming: false,
            }),
            extra_headers: None,
            upstream: None,
        };
        p.apply_overlay(&overlay);
        assert_eq!(
            p.auth_kinds,
            vec!["api_key".to_string(), "oauth".to_string()]
        );
        let oauth = p.oauth.as_ref().expect("overlay oauth 合并进目录条目");
        assert_eq!(oauth.client_id, "cid");
        assert!(oauth.is_startable());
        // 不带 oauth 块的 overlay 同 id 合并不摘除已有配置。
        let plain = OverlayProvider {
            id: "acme".to_string(),
            name: None,
            family: None,
            featured: None,
            website: None,
            auth_kinds: None,
            hidden: false,
            endpoints: OverlayEndpoints::default(),
            models: Vec::new(),
            oauth: None,
            extra_headers: None,
            upstream: None,
        };
        p.apply_overlay(&plain);
        assert!(p.oauth.is_some(), "overlay 未写 oauth 不得摘除");
    }

    /// Phase 3 Task 1(2026-10-17 review M-4a):**纯 overlay 新增条目**
    /// (新 id 路径,`from_overlay`)同样接线 oauth —— 该路径与同 id 合并
    /// 是两条独立构造臂。
    #[test]
    fn overlay_only_entry_wires_oauth_via_from_overlay() {
        let o = OverlayProvider {
            id: "acme-oauth".to_string(),
            name: Some("Acme OAuth".to_string()),
            family: Some("openai".to_string()),
            featured: None,
            website: None,
            auth_kinds: Some(vec!["oauth".to_string()]),
            hidden: false,
            endpoints: OverlayEndpoints::default(),
            models: Vec::new(),
            oauth: Some(crate::oauth::OAuthConfig {
                flow: crate::oauth::OAuthFlow::DeviceCode,
                client_id: "cid-overlay".to_string(),
                device_authorization_endpoint: Some("https://auth.example/device".to_string()),
                token_endpoint: Some("https://auth.example/token".to_string()),
                verification_url: None,
                authorization_endpoint: None,
                coming: false,
            }),
            extra_headers: None,
            upstream: None,
        };
        let p = CatalogProvider::from_overlay(&o);
        assert_eq!(p.auth_kinds, vec!["oauth".to_string()]);
        let oauth = p.oauth.as_ref().expect("纯 overlay 条目必须带 oauth");
        assert_eq!(oauth.client_id, "cid-overlay");
        assert!(oauth.is_startable());
    }

    /// Phase 3 Task 1(2026-10-17 review M-4b):`CatalogProvider` 的
    /// **序列化面**绝不带 oauth 配置(`#[serde(skip_serializing)]` 兜底)——
    /// 即使将来有人直接序列化目录结构,client_id / 端点也不出线。
    #[test]
    fn catalog_provider_serialization_omits_oauth_config() {
        let p = find("kimi-code-plan-cn").expect("kimi 必须在目录里");
        assert!(p.oauth.is_some(), "测试前提:kimi 带 oauth 配置");
        let v = serde_json::to_value(p).expect("serialize provider");
        let obj = v.as_object().expect("top-level object");
        assert!(
            !obj.contains_key("oauth"),
            "skip_serializing:oauth 键不得进序列化面"
        );
        assert!(obj.contains_key("auth_kinds"), "其余字段照常序列化");
        let json = serde_json::to_string(p).expect("serialize provider");
        assert!(!json.contains("17e5f671"), "client_id 不得进序列化面");
        assert!(!json.contains("auth.kimi.com"), "端点不得进序列化面");
    }
}
