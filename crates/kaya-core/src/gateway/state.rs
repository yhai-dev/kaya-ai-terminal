//! 网关共享状态(模型网关 Phase 1 Task 7 最小版;Task 9 壳层接线时补全)。
//!
//! 设计:`docs/superpowers/specs/2026-10-13-model-gateway-design.md`
//! §15.4(分层纪律:core 不读 keychain / 模型库文件,路由数据全部来自壳层
//! 推送的 RouteSnapshot);实施依据
//! `.superpowers/sdd/2026-10-13-model-gateway-phase1/task-7-brief.md`。

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};

use futures::future::BoxFuture;
use tokio::time::Instant;

use crate::catalog::UpstreamFlavor;
use crate::gateway::config::DEFAULT_STREAM_IDLE_TIMEOUT_SECS;
use crate::gateway::consumer_capability::{
    consumer_token_key, issue_production_token, new_scope_id, now_unix_secs,
    validate_production_token, ConsumerGrant, ConsumerGrantRequest, ConsumerInstallError,
    ConsumerKind, ConsumerRouteIdentity, IssuedConsumerGrant, NativeChatSendGate, ZeroizingToken,
    MAX_CONSUMER_TTL_SECS,
};
use crate::gateway::pipeline::Protocol;
#[cfg(any(test, feature = "qualification"))]
use crate::gateway::qualification_budget::QualificationBudget;
use crate::gateway::tokenize::{HitAction, TokenHit, Tokenizer};
use crate::llm::scrub::ScrubLevel;

/// 每份后台隐私写入至少占 512 KiB 额度，最多积压 64 份、合计 32 MiB。
const PRIVACY_WRITE_UNIT: usize = 512 * 1024;
const PRIVACY_WRITE_UNITS: usize = 64;
/// 请求与兼容事件共用积压预算。每次写入至少占一个单位。
const EVENT_WRITE_UNIT: usize = 16 * 1024;
const EVENT_WRITE_UNITS: usize = 128;
/// 应用诊断、审计和用量共用独立额度，最多 64 笔及 1 MiB 估算负载。
const AUXILIARY_WRITE_UNIT: usize = 16 * 1024;
const AUXILIARY_WRITE_UNITS: usize = 64;
const USAGE_INJECT_RECHECK_AFTER: Duration = Duration::from_secs(30 * 60);
const MAX_USAGE_INJECT_REJECTIONS: usize = 1024;

/// 认证注入形态(Task 6:显式随路由携带,**不由 protocol 推断**)。
/// `Passthrough` = 无凭据可注入(入站占位符照常剥掉,绝不回填);
/// api_key provider:anthropic 族 `XApiKey` / openai 族 `Bearer`;
/// **oauth provider 一律 `Bearer`(anthropic 族亦然)**。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RouteAuth {
    #[default]
    Passthrough,
    XApiKey,
    Bearer,
}

/// 协议适配器形态(2026-10-19 Task 3):目录切片声明「该协议的路由由哪条
/// 上游协议适配而来」。`ResponsesToChat` = 入站 OpenAI Responses,出站采用
/// OpenAI Chat Completions(壳层装配期按 provider 端点能力与模型级
/// `responses_via_chat` 显式选择写入,转发层据 `EntryRoute.adapter` 选
/// 适配模块)。
///
/// 2026-10-27(OpenAI ChatGPT 订阅)新增两个反向形态:
/// - `ChatToResponses` = 入站 OpenAI Chat,上游是 OpenAI Responses
///   (Kimi Code / OpenCode 经 Chat 入站打 ChatGPT);
/// - `AnthropicToResponses` = 入站 Anthropic Messages,上游是 OpenAI
///   Responses(Claude Code 经 Anthropic 入站打 ChatGPT)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdapterKind {
    ResponsesToChat,
    ChatToResponses,
    AnthropicToResponses,
}

impl AdapterKind {
    /// wire 短码 —— **唯一来源**(`/v1/models` 的 `kaya_adapter` 标记、壳层
    /// 投影行的 `adapter` 字段、agent 配置写入侧的适配标记常量全部由它派生;
    /// 新增变体只改这里)。`const fn` 让下游能把它折成编译期常量。
    pub const fn as_str(self) -> &'static str {
        match self {
            AdapterKind::ResponsesToChat => "responses_to_chat",
            AdapterKind::ChatToResponses => "chat_to_responses",
            AdapterKind::AnthropicToResponses => "anthropic_to_responses",
        }
    }

    /// 该适配形态的**上游协议**(用于 usage 解析与回程形状判定)。
    pub fn upstream_protocol(self) -> Protocol {
        match self {
            AdapterKind::ResponsesToChat => Protocol::OpenAiChat,
            AdapterKind::ChatToResponses | AdapterKind::AnthropicToResponses => {
                Protocol::OpenAiResponses
            }
        }
    }
}

/// 单条 agent 路由:绑定 (provider, model) 的直连形态(base_url / model /
/// 真实 key)。2026-10-16(model-provider-hierarchy Task 9):端点不再携带
/// model,`model` = 供应商侧模型 id;身份从条目 id 换 `<provider_id>:<model_id>`。
#[derive(Clone, Default)]
pub struct EntryRoute {
    pub base_url: String,
    /// 供应商侧模型 id(ProviderModel.id;端点不再携带 model)。
    pub model: String,
    /// 凭据材料(api_key provider 的真实 key,或 oauth provider 的 access
    /// token)。只进内存快照;`auth == Passthrough` 时调用方不得注入。
    pub api_key: Option<String>,
    /// 认证注入 scheme(Task 6):装配期显式赋值(见 [`RouteAuth`]);
    /// upstream 按它注入,不再从 protocol 猜。
    pub auth: RouteAuth,
    /// bearer 来自 oauth(401 时可经 [`RouteAuthHook`] 强制刷新重放一次)。
    /// api_key 的 Bearer 恒 false。
    pub oauth_bearer: bool,
    /// 装配时的 OAuth 目录身份，强制刷新只能沿用该 preset。
    pub oauth_preset_id: Option<String>,
    /// 路由来源 provider id。401 重放复核原路由，轮换同源的供应商级凭据。
    pub provider_id: String,
    /// 协议:选路(精确协议切片)/ `/v1/models` / responses wire 用。Task 6
    /// 起认证注入形态由 [`EntryRoute::auth`] 显式携带,**本字段不参与注入
    /// 推断**(Metadata / Unknown 路径无路径协议可言,也不再按路径
    /// protocol 兜底)。
    pub protocol: Option<Protocol>,
    /// 协议适配形态(2026-10-19 Task 3):`Some(ResponsesToChat)` = 该切片
    /// 承载 Responses 入站、出站采用 Chat Completions(原生优先,模型级
    /// `responses_via_chat` 可显式选择);`None` = 原生直通。
    pub adapter: Option<AdapterKind>,
    /// 路由来源身份 = 目录 key `<provider_id>:<model_id>`(spec §18.6 审计
    /// `route_entry` 字段的值);空串 = 测试手工构造等无身份场景。
    pub route_id: String,
    /// 该 (provider, model) 的对外别名段(`kaya/` 前缀之后;模型级 slug /
    /// provider 级 legacy_entry_id / provider_id 三态之一,壳层按
    /// `provider_model_alias` 口径填入)。`resolve_alias_route` 的 Bound
    /// 判定基准(alias == 绑定路由别名 → 走绑定上游);目录切片上也按同一
    /// 口径填充,裁决不读它。
    pub alias: String,
    /// provider 级自定义出站头(2026-10-20 批次一):壳层按 provider 填入,
    /// 哨兵字面量(如 `$KAYA_SESSION_FINGERPRINT`)原样携带,请求期求值。
    /// 注入规则见 `upstream::inject_extra_headers`。值是准敏感数据,
    /// 绝不进日志 / 审计(Debug 一并 redact)。
    pub extra_headers: Vec<(String, String)>,
    /// 路由级稳定随机值(2026-10-20 批次一 Task 3 指纹兜底):快照装配期
    /// 生成、随 EntryRoute 存活,不落盘;body 无可用消息时
    /// `$KAYA_SESSION_FINGERPRINT` 求值用它。
    pub session_fallback: Option<String>,
    /// ChatGPT 账号身份(2026-10-27,OpenAI ChatGPT 订阅):从 ID token 的
    /// `https://api.openai.com/auth` claims 解析,出站时写
    /// `chatgpt-account-id` 头。**只进 Rust 内存快照** —— 不进 IPC /
    /// 日志 / 审计(Debug 里 redacted)。None = 该路由不带上游身份头。
    pub account_id: Option<String>,
    /// 上游形态(2026-10-27,OpenAI ChatGPT 订阅):目录 preset **显式**
    /// 声明(core 不按 host 猜)。`ChatgptResponses` = 所有内容请求精确
    /// 发到 `/backend-api/codex/responses`。
    pub upstream_flavor: Option<UpstreamFlavor>,
}

/// 401 强制刷新的结果(2026-10-28 复审 Important #1)。
///
/// **bearer 与账号身份必须同源**:`chatgpt-account-id` 是签发该 access token
/// 的账号身份,拿新 bearer 配旧账号身份会被上游拒绝(更糟的是把一个账号的
/// 身份头带给另一个账号的凭据)。刷新只通过 refresh token 轮换,账号身份在
/// 正常路径不变(resolver 在 refresh 未返回新 ID token 时沿用旧包的
/// account id),但**重新登录**可以换账号 —— 所以身份要随新 bearer 一起交回,
/// 由转发层在重放同一跳里原子替换,而不是让路由快照里的旧值继续挂着。
/// Debug **手写 redacted**(绝不 derive):token 与 account_id 都是 secret 级
/// 材料,任何 `{:?}` 输出不得含本体(与 `provider_auth::ResolvedBearer` 同款;
/// 2026-10-28 第九轮 review I-1)。
#[derive(Clone, PartialEq, Eq)]
pub struct RefreshedBearer {
    /// 新的 access token(敏感:不进日志 / 审计)。
    pub token: String,
    /// 该 token 所属的 ChatGPT 账号身份;非 ChatGPT provider 恒 `None`
    /// (resolver 按目录上游形态收窄,壳层不猜)。
    pub account_id: Option<String>,
}

impl std::fmt::Debug for RefreshedBearer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RefreshedBearer")
            .field("token", &"<redacted>")
            .field(
                "account_id",
                &self.account_id.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// 401 强制刷新接缝(kaya-core 不依赖壳层/keychain;壳层实现并注入)。
///
/// 单飞 / 临期 / expired 语义由实现侧(`provider_auth::AuthRuntime`)保证,
/// core 只负责「首 401 → force_refresh → 重放一次;二次 401 →
/// mark_expired + 清 route bearer」的编排。
pub trait RouteAuthHook: Send + Sync {
    /// 上游刚回 401:强制刷新并返回**新 bearer + 它的账号身份**(见
    /// [`RefreshedBearer`] —— 两者同源,不得拿旧账号身份配新 token)。
    /// `rejected_token` = 本次请求实际注入、刚被上游拒绝的那个 bearer ——
    /// resolver 据此判断「是否已被并发请求刷新替换」,避免迟到的 401 重复
    /// 轮换 refresh token(review I:轮换即旧的失效,多轮换一次就多一次丢失
    /// 响应 = 强制重新登录的机会)。
    fn force_refresh_for_scope<'a>(
        &'a self,
        route: &'a EntryRoute,
        rejected_token: &'a str,
        scope: crate::net::proxy::ProxyScope,
        authority: crate::net::proxy::SendGate,
    ) -> BoxFuture<'a, Result<RefreshedBearer, String>>;
    /// 二次 401:带第二跳实际 bearer 标定凭据过期;实现侧仅在 current 仍是
    /// 该 bearer 时置 expired,避免迟到 401 遮蔽并发新凭据。
    fn mark_expired<'a>(
        &'a self,
        route: &'a EntryRoute,
        rejected_token: &'a str,
    ) -> BoxFuture<'a, ()>;

    fn mark_expired_for_scope<'a>(
        &'a self,
        route: &'a EntryRoute,
        rejected_token: &'a str,
        _scope: crate::net::proxy::ProxyScope,
    ) -> BoxFuture<'a, ()> {
        self.mark_expired(route, rejected_token)
    }
    /// 刷新失败的错误是否属于「无可用凭据」类哨兵(review M-3)。默认
    /// false(保守:瞬时失败不动 route);壳层按固定哨兵实现(核心不依赖
    /// src-tauri 的哨兵表)。true 时 server 会清 route bearer(变
    /// Passthrough),避免旧 token 在每次请求里反复「401 → 刷新失败」。
    fn is_no_credential_error(&self, _error: &str) -> bool {
        false
    }
}

/// 手写 redacted Debug(与 `OAuthTokenBundle` / `ResolvedBearer` 同口径):
/// `api_key` 可能是真实 provider key 或 OAuth access token,任何诊断日志 /
/// panic 文本都不得原样带出。
impl std::fmt::Debug for EntryRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EntryRoute")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("auth", &self.auth)
            .field("oauth_bearer", &self.oauth_bearer)
            .field("oauth_preset_id", &self.oauth_preset_id)
            .field("provider_id", &self.provider_id)
            .field("protocol", &self.protocol)
            .field("adapter", &self.adapter)
            .field("route_id", &self.route_id)
            .field("alias", &self.alias)
            // 自定义头值是准敏感数据(用户自填,spec §8.2):只记条数,
            // 头名 / 值一律不出 Debug。
            .field("extra_headers", &self.extra_headers.len())
            .field(
                "session_fallback",
                &self.session_fallback.as_ref().map(|_| "<redacted>"),
            )
            // account_id 是上游身份标识(不进 IPC / 日志 / 审计)→ redacted。
            .field(
                "account_id",
                &self.account_id.as_ref().map(|_| "<redacted>"),
            )
            .field("upstream_flavor", &self.upstream_flavor)
            .finish()
    }
}

impl EntryRoute {
    pub(super) fn same_credential(&self, other: &Self) -> bool {
        self.api_key == other.api_key && self.account_id == other.account_id
    }

    /// 路由身份等价:比较除装配期随机指纹(`session_fallback`,每次装配重新
    /// 铸,不构成路由身份)之外的全部字段 —— 判定一次重推是否构成真实变化。
    pub(crate) fn routing_identity_eq(&self, other: &Self) -> bool {
        self.base_url == other.base_url
            && self.model == other.model
            && self.api_key == other.api_key
            && self.auth == other.auth
            && self.oauth_bearer == other.oauth_bearer
            && self.oauth_preset_id == other.oauth_preset_id
            && self.provider_id == other.provider_id
            && self.protocol == other.protocol
            && self.adapter == other.adapter
            && self.route_id == other.route_id
            && self.alias == other.alias
            && self.extra_headers == other.extra_headers
            && self.account_id == other.account_id
            && self.upstream_flavor == other.upstream_flavor
    }

    pub fn clear_oauth_bearer(&mut self) {
        self.api_key = None;
        self.auth = RouteAuth::Passthrough;
        self.oauth_bearer = false;
        self.account_id = None;
    }

    /// 入站别名全称(2026-10-19 Task 7):适配回程的响应 `model` 必须是
    /// 客户端请求的名字 `kaya/<alias>`。`alias` 生产形态是裸别名段(壳层
    /// `provider_model_alias` 口径);已带 `kaya/` 前缀的形态(测试夹具 /
    /// 未来 wire 形态)原样返回,绝不双重前缀。
    pub fn alias_full(&self) -> String {
        if self.alias.starts_with("kaya/") {
            self.alias.clone()
        } else {
            format!("kaya/{}", self.alias)
        }
    }
}

/// 目录行(2026-10-16 model-provider-hierarchy Task 9):**provider × 启用
/// 模型**的协议切片投影,壳层全量推送;目录 key = `<provider_id>:<model_id>`。
/// 无任何协议切片的行不进目录。
#[derive(Debug, Clone, Default)]
pub struct CatalogEntry {
    pub provider_id: String,
    pub model_id: String,
    /// 供应商显示名( /v1/models 自答按 provider 分组的 `owned_by` 与
    /// 壳层 `GatewayCatalogRowWire.provider_name` 的数据源)。
    pub provider_name: String,
    /// 行显示名(壳层 `provider_model_display` 口径:「provider 名 (模型 id)」)。
    pub display_name: String,
    /// 模型级 slug(定格值随快照投影);`None` → 该模型无 slug 形态别名。
    /// 跨族同名 slug 合法共存,解析侧歧义裁决见
    /// `pipeline.rs::resolve_alias_route`。
    pub slug: Option<String>,
    /// provider 级透传(仅 v1 迁移来的 provider):原 entry id,定格不可变;
    /// legacy 别名 `kaya/<m_id>` 永久可解析的锚(`resolve_alias_route` 的
    /// legacy 一支查它,多 model 命中按入站协议精确过滤)。
    pub legacy_entry_id: Option<String>,
    /// 协议切片(2026-10-19 Task 3:精确协议键,chat / responses /
    /// anthropic 互不代偿)。`ResponsesToChat` 适配切片同样落在这里,由
    /// [`EntryRoute::adapter`] 标明形态。
    pub routes: BTreeMap<Protocol, EntryRoute>,
}

impl CatalogEntry {
    /// 目录行身份等价:元数据逐字比较,协议切片逐条按路由身份比较。
    pub(crate) fn routing_identity_eq(&self, other: &Self) -> bool {
        self.provider_id == other.provider_id
            && self.model_id == other.model_id
            && self.provider_name == other.provider_name
            && self.display_name == other.display_name
            && self.slug == other.slug
            && self.legacy_entry_id == other.legacy_entry_id
            && self.routes.len() == other.routes.len()
            && self.routes.iter().all(|(protocol, route)| {
                other
                    .routes
                    .get(protocol)
                    .is_some_and(|other_route| route.routing_identity_eq(other_route))
            })
    }

    /// 按**精确协议**取切片:该协议无端点 → None(跨协议选路据此拒绝)。
    pub fn route_for(&self, protocol: Protocol) -> Option<&EntryRoute> {
        self.routes.get(&protocol)
    }

    /// 行的对外别名段(与壳层 `provider_model_alias` 同一链:模型级 slug →
    /// provider 级 legacy_entry_id → provider_id);/v1/models 自答的行 id
    /// 与排序键用。
    pub fn alias_segment(&self) -> String {
        self.slug
            .clone()
            .or_else(|| self.legacy_entry_id.clone())
            .unwrap_or_else(|| self.provider_id.clone())
    }
}

/// 仅随同源 consumer grant 放在内存快照内，不暴露预算凭据或模型数据。
#[derive(Clone)]
pub(crate) struct SupervisorRouteBudget {
    pub(crate) budget: Arc<crate::gateway::supervisor_budget::SupervisorBudget>,
    pub(crate) context_upper: u64,
}
impl std::fmt::Debug for SupervisorRouteBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SupervisorRouteBudget(<redacted>)")
    }
}

pub(crate) struct ChatReportGate {
    permit: Arc<dyn crate::gateway::supervisor_budget::SupervisorPermit>,
    live: Mutex<bool>,
}

impl std::fmt::Debug for ChatReportGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChatReportGate(<redacted>)")
    }
}

impl ChatReportGate {
    pub(crate) fn poll_step<F: std::future::Future>(
        &self,
        cx: &mut std::task::Context<'_>,
        mut future: std::pin::Pin<&mut F>,
        already_polled: bool,
    ) -> std::task::Poll<Result<F::Output, crate::gateway::supervisor_budget::SupervisorBudgetError>>
    {
        use crate::gateway::supervisor_budget::SupervisorBudgetError;
        if already_polled {
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.permit.is_inflight_authorized()
            }))
            .unwrap_or(false);
            if !ok {
                return std::task::Poll::Ready(Err(SupervisorBudgetError::Revoked));
            }
            let live = self.live.lock();
            if !*live {
                return std::task::Poll::Ready(Err(SupervisorBudgetError::Revoked));
            }
            return future.as_mut().poll(cx).map(Ok);
        }
        let mut result = std::task::Poll::Ready(Err(SupervisorBudgetError::Revoked));
        self.permit.with_current(&mut || {
            let live = self.live.lock();
            if *live {
                result = future.as_mut().poll(cx).map(Ok);
            }
        });
        result
    }

    fn revoke(&self) {
        *self.live.lock() = false;
    }
}

/// 壳层推送的路由快照(原子 swap 换入,读写无锁竞争窗口)。
#[derive(Debug, Clone)]
pub struct RouteSnapshot {
    pub routes: HashMap<String, EntryRoute>, // agent_id → 上游
    pub tokens: HashMap<String, String>,     // 占位 token → agent_id
    /// 全量目录(spec §18.2;2026-10-16 Task 9 起按 provider × 模型展开,
    /// 2026-10-19 Task 3 起行内按精确协议切片):
    /// `<provider_id>:<model_id>` → 协议切片行,内存态随快照 swap,
    /// 不落盘 / 不进审计 / 不进 debug dump。
    pub catalog: HashMap<String, CatalogEntry>,
    /// 桌面 Chat 优先使用 provider 的 Chat 切片，独立于外部协议目录。
    pub native_chat_routes: Option<HashMap<String, EntryRoute>>,
    pub scrub_level: ScrubLevel,
    pub strict_unknown: bool,
    /// 流式空闲看门狗(秒;快照输入,`gateway_set_flags` 变更经重推快照
    /// 对新连接生效,既有连接不中断 —— spec §7.2)。
    pub stream_idle_timeout_secs: u64,
    /// 快照修订号(2026-11-23 consumer 准入):`swap_snapshot` 在同一写锁内
    /// 递增;consumer grant 绑定签发时的 revision,漂移即失效。壳层推送值
    /// 被忽略 —— revision 由本状态唯一签发。
    pub(crate) revision: u64,
    /// consumer grant 命名空间(`SHA-256(token)` → ConsumerGrant;Task 3
    /// 设计 §5):与普通 `tokens`(agent 占位 token)完全分离,互不回落。
    /// **只存 token hash,绝不存 token 本体**;`swap_snapshot` 清除旧
    /// consumer(普通快照替换不携带 grant),OAuth bearer 的 CAS 更新
    /// (`approve_oauth_replay`)保留本表 —— 它不改变路由身份。
    ///
    /// `pub(crate)`:grant 类型本身是 crate 内部能力(设计 §5.1 不开放
    /// 通用注册接口),壳层只经 `RouteSnapshot::assemble` + `swap_snapshot`
    /// 整体替换,不直读此表。
    pub(crate) consumers: HashMap<String, ConsumerGrant>,
    /// 生产 consumer 的物理隔离路由表(`scope_id` → EntryRoute):与外部 CLI
    /// `routes` 完全隔离;`swap_snapshot` 原子清空,`update_oauth_routes`
    /// 同步刷新,`revoke_consumer` 只删对应 `scope_id`。
    pub(crate) consumer_routes: HashMap<String, EntryRoute>,
    pub(crate) supervisor_budgets: HashMap<String, SupervisorRouteBudget>,
    pub(crate) chat_report_gates: HashMap<String, Arc<ChatReportGate>>,
    pub(crate) native_chat_send_gates: HashMap<String, Arc<NativeChatSendGate>>,
}

impl Default for RouteSnapshot {
    /// 显式实现:缺省只自动拦截明确 secret(PII 不自动改写);
    /// strict_unknown 默认 false(D8/E1:透传 + warn,strict 拒绝是独立开关)。
    fn default() -> Self {
        Self {
            routes: HashMap::new(),
            tokens: HashMap::new(),
            catalog: HashMap::new(),
            native_chat_routes: None,
            scrub_level: ScrubLevel::Minimal,
            strict_unknown: false,
            stream_idle_timeout_secs: DEFAULT_STREAM_IDLE_TIMEOUT_SECS,
            revision: 0,
            consumers: HashMap::new(),
            consumer_routes: HashMap::new(),
            supervisor_budgets: HashMap::new(),
            chat_report_gates: HashMap::new(),
            native_chat_send_gates: HashMap::new(),
        }
    }
}

impl RouteSnapshot {
    /// 路由身份等价:routes / tokens / catalog / native_chat_routes 与三项策略
    /// 字段逐条比较;忽略 revision、consumer 授权与各类在途 gate(运行期状态,
    /// 不是路由身份),也忽略装配期随机指纹。
    pub(crate) fn routing_identity_eq(&self, other: &Self) -> bool {
        fn routes_eq(a: &HashMap<String, EntryRoute>, b: &HashMap<String, EntryRoute>) -> bool {
            a.len() == b.len()
                && a.iter().all(|(id, route)| {
                    b.get(id)
                        .is_some_and(|other_route| route.routing_identity_eq(other_route))
                })
        }
        routes_eq(&self.routes, &other.routes)
            && self.tokens == other.tokens
            && self.catalog.len() == other.catalog.len()
            && self.catalog.iter().all(|(key, entry)| {
                other
                    .catalog
                    .get(key)
                    .is_some_and(|other_entry| entry.routing_identity_eq(other_entry))
            })
            && match (&self.native_chat_routes, &other.native_chat_routes) {
                (None, None) => true,
                (Some(a), Some(b)) => routes_eq(a, b),
                _ => false,
            }
            && self.scrub_level == other.scrub_level
            && self.strict_unknown == other.strict_unknown
            && self.stream_idle_timeout_secs == other.stream_idle_timeout_secs
    }

    pub fn native_chat_route(&self, route_id: &str) -> Option<&EntryRoute> {
        match &self.native_chat_routes {
            Some(routes) => routes.get(route_id),
            None => self.catalog.get(route_id)?.route_for(Protocol::OpenAiChat),
        }
    }

    /// 壳层装配入口(§15.4):显式携带路由 / 令牌 / 目录 / 开关;
    /// revision 与 consumers 是 crate 内部签发物(consumer 准入,Task 3),
    /// 壳层不可注入 —— 恒为缺省值,经 `GatewayState::swap_snapshot` 换入时
    /// 由 core 统一递增 revision 并清空旧 consumer。
    #[allow(clippy::too_many_arguments)]
    pub fn assemble(
        routes: HashMap<String, EntryRoute>,
        tokens: HashMap<String, String>,
        catalog: HashMap<String, CatalogEntry>,
        scrub_level: ScrubLevel,
        strict_unknown: bool,
        stream_idle_timeout_secs: u64,
    ) -> Self {
        Self {
            routes,
            tokens,
            catalog,
            scrub_level,
            strict_unknown,
            stream_idle_timeout_secs,
            ..Self::default()
        }
    }

    /// 只读暴露当前快照修订号(壳层基于同一份 `Arc<RouteSnapshot>` 读取,
    /// 避免读目录与取 revision 之间的 TOCTOU;字段本身保持 `pub(crate)` 不可伪造)。
    pub fn revision(&self) -> u64 {
        self.revision
    }
}

/// 网关共享状态:快照 + 令牌化器 + 计数器。Clone 廉价(全 Arc)。
#[derive(Clone)]
pub struct GatewayState {
    inner: Arc<Inner>,
}

struct Inner {
    #[cfg(any(test, feature = "qualification"))]
    qualification_budget: Option<QualificationBudget>,
    /// Arc 快照(§18.2 目录投影随快照同代):`snapshot()` 一次 Arc clone,
    /// handler 全程持同一份快照 = 无混合态窗口(T7 review M4 先例的彻底
    /// 收口,resolve_token 的单读不变量推广到全读取面)。
    snapshot: RwLock<Arc<RouteSnapshot>>,
    tokenizer: Arc<Mutex<Tokenizer>>,
    /// 网关请求异步排队，只允许一个请求占用 blocking worker 处理共享 vault。
    tokenizer_request_turn: Arc<tokio::sync::Mutex<()>>,
    tokenized_requests: AtomicU64,
    warned_events: AtomicU64,
    unknown_paths: AtomicU64,
    /// 令牌化请求的**入站** body 字节累计(Task 12 审计接线的观察点;
    /// T7 评审 Nit 口径统一:record_hit 收到的 body_bytes 是入站请求体,
    /// 与审计事件 `bytes` 字段同口径,不是出站字节)。
    tokenized_bytes: AtomicU64,
    /// 流式 idle 看门狗中止次数 / 流中途断流次数(2026-10-20 批次一 §6.1 /
    /// §6.2,spec §6.1:app_log warn 之外的可观测面,经 gateway_get_status
    /// 透出;零内容 —— 只计数,不记 URL / key / 响应体)。
    upstream_timeouts: AtomicU64,
    upstream_stream_errors: AtomicU64,
    /// app_log 落盘开关:测试关掉(避免写真实 ~/.kaya/logs),生产默认开。
    app_log: AtomicBool,
    /// 审计落盘开关(T12):测试关掉(避免写真实 ~/.kaya/audit),生产默认开。
    audit: AtomicBool,
    /// 审计 base_dir 覆写:None → `audit::io::audit_base_dir()`(真实
    /// ~/.kaya/audit);测试注入 tempdir。
    audit_dir: Mutex<Option<PathBuf>>,
    /// app_log base_dir 覆写(T14,T12 review Minor 收口):None →
    /// `app_log::io::app_log_dir()`(真实 ~/.kaya/logs);测试注入 tempdir,
    /// 否则「审计失败 → app_log warn」的跨 sink 留痕路径不可测。
    app_log_dir: Mutex<Option<PathBuf>>,
    /// 用量事件落盘开关(2026-10-21 用量统计):测试关掉(避免写真实
    /// ~/.kaya/usage),生产默认开。同 set_app_log / set_audit 家族。
    usage: AtomicBool,
    /// 用量事件目录覆写:None → `usage_stats::usage_dir()`(真实
    /// ~/.kaya/usage);测试注入 tempdir。
    usage_dir: Mutex<Option<PathBuf>>,
    usage_deployment: Mutex<crate::usage_stats::UsageDeployment>,
    privacy: AtomicBool,
    privacy_dir: Mutex<Option<PathBuf>>,
    privacy_write_budget: Arc<tokio::sync::Semaphore>,
    privacy_write_turn: Arc<tokio::sync::Mutex<()>>,
    dropped_privacy_batches: AtomicU64,
    event_write_budget: Arc<tokio::sync::Semaphore>,
    event_write_turn: Arc<tokio::sync::Mutex<()>>,
    dropped_event_writes: AtomicU64,
    auxiliary_write_budget: Arc<tokio::sync::Semaphore>,
    auxiliary_write_turn: Arc<tokio::sync::Mutex<()>>,
    dropped_auxiliary_writes: AtomicU64,
    /// 宿主应用版本(壳层注入):PrivacyRecord 与 RequestEvent 共用,
    /// kaya-core 不得把自身 crate 版本写成宿主版本。
    app_version: RwLock<String>,
    /// 401 强制刷新接缝(Task 6):壳层注入;None = 不重放(401 原样透传)。
    /// `RwLock<Option<Arc<dyn ...>>>`:swap 只发生在 boot 一次,读路径
    /// 每次 401 才 clone 一次 Arc。
    auth_hook: RwLock<Option<Arc<dyn RouteAuthHook>>>,
    /// 测试缝(2026-10-20 批次一 Task 6 fix round):非流式响应总超时覆写,
    /// None = 用 `server.rs::NON_STREAM_TIMEOUT`(300s)。挂在 GatewayState
    /// 上而不是模块级 `OnceLock` —— 每个测试自带状态,无跨用例竞争
    /// (同 set_app_log / set_audit_dir 家族)。生产恒 None。
    non_stream_timeout: Mutex<Option<Duration>>,
    /// 测试缝(2026-10-21 review 阻塞修复):响应头超时(time-to-headers)
    /// 覆写,None = 用 `server.rs::HEADERS_TIMEOUT`(300s)。同
    /// `non_stream_timeout` 家族,生产恒 None。
    headers_timeout: Mutex<Option<Duration>>,
    /// 记录 400 去注入重试成功的路由、端点和期限。上游升级后允许重新探测。
    no_usage_inject: Mutex<HashMap<String, (String, Instant)>>,
    #[cfg(any(test, feature = "test-helpers"))]
    before_upstream_poll: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(any(test, feature = "test-helpers"))]
    before_transport_commit: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

/// 以目录中的精确模型和协议端点证明后台调用的输入上界。
pub struct SupervisorContextProof {
    context_upper: u64,
    output_upper: u64,
}

impl SupervisorContextProof {
    pub fn from_catalog(
        req: &ConsumerGrantRequest,
        preset_id: &str,
    ) -> Result<Self, ConsumerInstallError> {
        let unsupported = ConsumerInstallError::SupervisorBudgetRequired;
        let preset = crate::catalog::find(preset_id).ok_or(unsupported)?;
        let endpoint_matches = match req.route.adapter {
            Some(AdapterKind::ResponsesToChat) => [
                preset.endpoints.chat.as_ref(),
                preset.endpoints.openai.as_ref().filter(|endpoint| {
                    matches!(endpoint.wire.as_deref(), None | Some("chat" | "both"))
                }),
            ],
            None => [
                None,
                preset.endpoints.openai.as_ref().filter(|endpoint| {
                    matches!(endpoint.wire.as_deref(), Some("responses" | "both"))
                }),
            ],
            _ => return Err(unsupported),
        }
        .into_iter()
        .flatten()
        .any(|endpoint| {
            endpoint.base_url.trim_end_matches('/') == req.route.base_url.trim_end_matches('/')
        });
        if !endpoint_matches
            || req.kind != ConsumerKind::CodexSupervisor
            || req.route.protocol != Some(Protocol::OpenAiResponses)
            || req.route.upstream_flavor.is_some()
        {
            return Err(unsupported);
        }
        preset
            .models
            .iter()
            .find(|model| model.id == req.route.model)
            .and_then(|model| {
                Some(Self {
                    context_upper: model.context_window?,
                    output_upper: model.max_output_tokens?,
                })
            })
            .filter(|proof| proof.context_upper > 0 && proof.output_upper > 0)
            .ok_or(unsupported)
    }

    pub fn context_upper(&self) -> u64 {
        self.context_upper
    }

    pub fn output_upper(&self) -> u64 {
        self.output_upper
    }
}

impl GatewayState {
    pub fn new(tok: Tokenizer) -> Self {
        Self {
            inner: Arc::new(Inner {
                #[cfg(any(test, feature = "qualification"))]
                qualification_budget: None,
                snapshot: RwLock::new(Arc::new(RouteSnapshot::default())),
                tokenizer: Arc::new(Mutex::new(tok)),
                tokenizer_request_turn: Arc::new(tokio::sync::Mutex::new(())),
                tokenized_requests: AtomicU64::new(0),
                warned_events: AtomicU64::new(0),
                unknown_paths: AtomicU64::new(0),
                tokenized_bytes: AtomicU64::new(0),
                upstream_timeouts: AtomicU64::new(0),
                upstream_stream_errors: AtomicU64::new(0),
                app_log: AtomicBool::new(true),
                audit: AtomicBool::new(true),
                audit_dir: Mutex::new(None),
                app_log_dir: Mutex::new(None),
                usage: AtomicBool::new(true),
                usage_dir: Mutex::new(None),
                usage_deployment: Mutex::new(crate::usage_stats::UsageDeployment::Local),
                privacy: AtomicBool::new(true),
                privacy_dir: Mutex::new(None),
                privacy_write_budget: Arc::new(tokio::sync::Semaphore::new(PRIVACY_WRITE_UNITS)),
                privacy_write_turn: Arc::new(tokio::sync::Mutex::new(())),
                dropped_privacy_batches: AtomicU64::new(0),
                event_write_budget: Arc::new(tokio::sync::Semaphore::new(EVENT_WRITE_UNITS)),
                event_write_turn: Arc::new(tokio::sync::Mutex::new(())),
                dropped_event_writes: AtomicU64::new(0),
                auxiliary_write_budget: Arc::new(tokio::sync::Semaphore::new(
                    AUXILIARY_WRITE_UNITS,
                )),
                auxiliary_write_turn: Arc::new(tokio::sync::Mutex::new(())),
                dropped_auxiliary_writes: AtomicU64::new(0),
                app_version: RwLock::new("unknown".into()),
                auth_hook: RwLock::new(None),
                non_stream_timeout: Mutex::new(None),
                headers_timeout: Mutex::new(None),
                no_usage_inject: Mutex::new(HashMap::new()),
                #[cfg(any(test, feature = "test-helpers"))]
                before_upstream_poll: Mutex::new(None),
                #[cfg(any(test, feature = "test-helpers"))]
                before_transport_commit: Mutex::new(None),
            }),
        }
    }

    #[cfg(any(test, feature = "qualification"))]
    pub(crate) fn new_with_qualification_budget(
        tok: Tokenizer,
        budget: QualificationBudget,
    ) -> Self {
        let mut state = Self::new(tok);
        Arc::get_mut(&mut state.inner)
            .expect("new gateway state is unshared")
            .qualification_budget = Some(budget);
        state
    }

    #[cfg(any(test, feature = "qualification"))]
    pub(crate) fn qualification_budget(&self) -> Option<&QualificationBudget> {
        self.inner.qualification_budget.as_ref()
    }

    /// 注入宿主应用版本;PrivacyRecord 与 RequestEvent 统一从本状态读取。
    pub fn set_app_version(&self, version: impl Into<String>) {
        *self.inner.app_version.write() = version.into();
    }

    pub fn app_version(&self) -> String {
        self.inner.app_version.read().clone()
    }

    /// 原子换入新路由快照(壳层在绑定 / 库条目(provider) / 档位变化时调用)。
    pub fn swap_snapshot(&self, s: RouteSnapshot) {
        self.swap_snapshot_reconciled(s, |_, _| {});
    }

    /// 在同一写锁内合并请求期凭据变更并提交快照。回调只处理内存数据。
    /// 完整替换递增修订号并撤销旧 consumer 授权；请求期凭据轮换保留同代授权。
    pub fn swap_snapshot_reconciled(
        &self,
        snapshot: RouteSnapshot,
        reconcile: impl FnOnce(&RouteSnapshot, &mut RouteSnapshot),
    ) {
        let mut current = self.inner.snapshot.write();
        let mut snapshot = snapshot;
        reconcile(&current, &mut snapshot);
        Self::replace_snapshot(&mut current, snapshot);
    }

    /// 无变化重推保持同代:装配结果与当前快照的**路由身份**等价时跳过整代
    /// 替换(不递增 revision、不撤销 consumer 授权与在途 gate)。纯外部访问
    /// 开关与重复 List 都走这里 —— 外部客户端的访问权由请求期
    /// `outbound.external` 独立裁决,不需要撤销内部 consumer。返回是否整代替换。
    pub fn swap_snapshot_reconciled_if_changed(
        &self,
        snapshot: RouteSnapshot,
        reconcile: impl FnOnce(&RouteSnapshot, &mut RouteSnapshot),
    ) -> bool {
        let mut current = self.inner.snapshot.write();
        let mut snapshot = snapshot;
        reconcile(&current, &mut snapshot);
        if current.routing_identity_eq(&snapshot) {
            return false;
        }
        Self::replace_snapshot(&mut current, snapshot);
        true
    }

    /// 整代替换:递增 revision、撤销旧 supervisor 预算与上报 gate、清空
    /// consumer 授权(普通快照替换不携带 grant)。调用方持写锁。
    fn replace_snapshot(current: &mut Arc<RouteSnapshot>, mut snapshot: RouteSnapshot) {
        snapshot.revision = current
            .revision
            .checked_add(1)
            .expect("snapshot revision exhausted");
        for policy in current.supervisor_budgets.values() {
            policy.budget.revoke();
        }
        for gate in current.chat_report_gates.values() {
            gate.revoke();
        }
        snapshot.consumers.clear();
        snapshot.consumer_routes.clear();
        snapshot.supervisor_budgets.clear();
        snapshot.chat_report_gates.clear();
        snapshot.native_chat_send_gates.clear();
        *current = Arc::new(snapshot);
    }

    /// 应用已保存的设置并撤销旧 consumer 授权。供应商凭据沿用写锁内的当前值。
    pub fn apply_settings(
        &self,
        scrub_level: ScrubLevel,
        strict_unknown: bool,
        stream_idle_timeout_secs: u64,
        claude_direct: bool,
    ) {
        let mut guard = self.inner.snapshot.write();
        if guard.scrub_level == scrub_level
            && guard.strict_unknown == strict_unknown
            && guard.stream_idle_timeout_secs == stream_idle_timeout_secs
            && !(claude_direct && guard.routes.contains_key("claude-code"))
        {
            return;
        }
        let snapshot = Arc::make_mut(&mut *guard);
        snapshot.revision = snapshot
            .revision
            .checked_add(1)
            .expect("snapshot revision exhausted");
        for policy in snapshot.supervisor_budgets.values() {
            policy.budget.revoke();
        }
        for gate in snapshot.chat_report_gates.values() {
            gate.revoke();
        }
        snapshot.consumers.clear();
        snapshot.consumer_routes.clear();
        snapshot.supervisor_budgets.clear();
        snapshot.chat_report_gates.clear();
        snapshot.native_chat_send_gates.clear();
        snapshot.scrub_level = scrub_level;
        snapshot.strict_unknown = strict_unknown;
        snapshot.stream_idle_timeout_secs = stream_idle_timeout_secs;
        if claude_direct {
            snapshot.routes.remove("claude-code");
            snapshot.tokens.retain(|_, agent| agent != "claude-code");
        }
    }

    /// 当前路由快照的修订号(单次读锁,无 Arc 克隆)。
    pub fn snapshot_revision(&self) -> u64 {
        self.inner.snapshot.read().revision
    }

    /// 使用预签发生产能力 token 原子登记一条 consumer grant 与其隔离 `consumer_routes` 条目。
    ///
    /// 调用方可在 `spawn()` 前通过 `issue_production_token()` 签发 token 并注入子进程环境,
    /// 在取得子进程 `ProcessIdentity` 后、首跳 RPC/HTTP 前调用本入口完成锚点绑定。
    /// 保持 `next.revision` **不变**,使同代共存的其它活跃 consumer 保持有效;
    /// 任何 `swap_snapshot` 都会递增 revision 并清空全部 consumers 与 consumer_routes。
    pub fn install_consumer_with_token(
        &self,
        token: ZeroizingToken,
        req: ConsumerGrantRequest,
    ) -> Result<IssuedConsumerGrant, ConsumerInstallError> {
        self.install_consumer_internal(token, req, None, None)
    }

    /// 使用预签发 token 绑定 `CodexMainChat` 内置 `/chat` 路由与账号授权守卫。
    pub fn install_consumer_with_token_and_builtin_auth(
        &self,
        token: ZeroizingToken,
        req: ConsumerGrantRequest,
        builtin_auth: Arc<crate::gateway::consumer_capability::BuiltinChatAuthorization>,
    ) -> Result<IssuedConsumerGrant, ConsumerInstallError> {
        self.install_consumer_internal(
            token,
            req,
            None,
            Some(Arc::new(NativeChatSendGate {
                handoff_project: None,
                session: Arc::new(|| Ok(())),
                authority: None,
                prepare_route: None,
                builtin: Some(builtin_auth),
            })),
        )
    }

    /// 使用预签发 token 绑定桌面 Chat 的 BYOK 路由与**付费身份发送闸**:
    /// 每次外发复核账号 / 登录 / 环境 / 付费代际与实时到期状态,失权即拒绝。
    pub fn install_consumer_with_token_and_send_authority(
        &self,
        token: ZeroizingToken,
        req: ConsumerGrantRequest,
        authority: crate::net::proxy::SendGate,
    ) -> Result<IssuedConsumerGrant, ConsumerInstallError> {
        self.install_consumer_internal(
            token,
            req,
            None,
            Some(Arc::new(NativeChatSendGate {
                handoff_project: None,
                session: Arc::new(|| Ok(())),
                authority: Some(authority),
                prepare_route: None,
                builtin: None,
            })),
        )
    }

    /// [`Self::install_consumer_with_token_and_send_authority`] 的自签 token 形态。
    pub fn install_consumer_with_send_authority(
        &self,
        req: ConsumerGrantRequest,
        authority: crate::net::proxy::SendGate,
    ) -> Result<IssuedConsumerGrant, ConsumerInstallError> {
        self.install_consumer_with_token_and_send_authority(
            issue_production_token(),
            req,
            authority,
        )
    }

    /// 只供受管宿主使用：context_upper 必须来自该精确模型的可信配置/用户授权快照。
    pub fn install_supervisor_with_token(
        &self,
        token: ZeroizingToken,
        req: ConsumerGrantRequest,
        budget: Arc<crate::gateway::supervisor_budget::SupervisorBudget>,
        context_upper: u64,
    ) -> Result<IssuedConsumerGrant, ConsumerInstallError> {
        if req.kind != ConsumerKind::CodexSupervisor
            || context_upper == 0
            || context_upper > budget.limits().max_input_per_attempt
            || req.route.protocol != Some(Protocol::OpenAiResponses)
            || !matches!(req.route.adapter, None | Some(AdapterKind::ResponsesToChat))
        {
            return Err(ConsumerInstallError::SupervisorBudgetRequired);
        }
        self.install_consumer_internal(
            token,
            req,
            Some(SupervisorRouteBudget {
                budget,
                context_upper,
            }),
            None,
        )
    }

    fn install_consumer_internal(
        &self,
        token: ZeroizingToken,
        mut req: ConsumerGrantRequest,
        supervisor: Option<SupervisorRouteBudget>,
        native_chat_send_gate: Option<Arc<NativeChatSendGate>>,
    ) -> Result<IssuedConsumerGrant, ConsumerInstallError> {
        if (req.kind == ConsumerKind::CodexSupervisor) != supervisor.is_some() {
            return Err(ConsumerInstallError::SupervisorBudgetRequired);
        }
        validate_production_token(token.as_str())?;
        if req.ttl_secs == 0 || req.ttl_secs > MAX_CONSUMER_TTL_SECS {
            return Err(ConsumerInstallError::InvalidTtl);
        }
        if req.endpoint.port() == 0 || req.endpoint.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
            return Err(ConsumerInstallError::InvalidEndpoint);
        }
        let Some(protocol) = req.route.protocol else {
            return Err(ConsumerInstallError::MissingProtocol);
        };
        if protocol == Protocol::BuiltinChat
            && !matches!(
                req.kind,
                ConsumerKind::NativeKayaChat | ConsumerKind::NativeAux | ConsumerKind::NativeIm(_)
            )
        {
            return Err(ConsumerInstallError::MissingProtocol);
        }
        if req.route.provider_id == crate::gateway::pipeline::BUILTIN_CHAT_PROVIDER_ID {
            if !req.route.model.is_empty()
                && !crate::llm::yunhou_models::is_valid_builtin_model_id(&req.route.model)
            {
                return Err(ConsumerInstallError::MissingProtocol);
            }
            if let Some(rest) = req.route.route_id.strip_prefix("builtin:") {
                if !crate::llm::yunhou_models::is_valid_builtin_model_id(rest) {
                    return Err(ConsumerInstallError::MissingProtocol);
                }
            } else if req.route.route_id != "builtin" {
                return Err(ConsumerInstallError::MissingProtocol);
            }
            match req.kind {
                ConsumerKind::CodexMainChat => {
                    let has_builtin_auth = native_chat_send_gate
                        .as_deref()
                        .and_then(|gate| gate.builtin.as_ref())
                        .is_some();
                    if protocol != Protocol::OpenAiResponses
                        || req.route.adapter != Some(AdapterKind::ResponsesToChat)
                        || req.route.auth != RouteAuth::Bearer
                        || !req.route.oauth_bearer
                        || req.route.oauth_preset_id.is_some()
                        || !has_builtin_auth
                    {
                        return Err(ConsumerInstallError::MissingProtocol);
                    }
                }
                ConsumerKind::NativeKayaChat
                | ConsumerKind::NativeAux
                | ConsumerKind::NativeIm(_) => {
                    if protocol != Protocol::BuiltinChat {
                        return Err(ConsumerInstallError::MissingProtocol);
                    }
                }
                _ => {
                    return Err(ConsumerInstallError::MissingProtocol);
                }
            }
        }
        if req.route.upstream_flavor == Some(UpstreamFlavor::ChatgptResponses) {
            return Err(ConsumerInstallError::ChatgptNotAllowed);
        }

        let mut guard = self.inner.snapshot.write();
        if guard.revision != req.expected_revision {
            return Err(ConsumerInstallError::RevisionDrift);
        }
        // 登录状态可以在同一修订号内撤销或刷新。库 OAuth 授权须沿用当前协议
        // 切片的凭据，避免签发阶段把已摘除的 bearer 装回隔离路由。
        if protocol != Protocol::BuiltinChat && req.route.oauth_preset_id.is_some() {
            let route = &mut req.route;
            let current = if protocol == Protocol::OpenAiChat
                && req.kind.proxy_scope() == crate::net::proxy::ProxyScope::Models
            {
                guard.native_chat_route(&route.route_id)
            } else {
                guard
                    .catalog
                    .get(&route.route_id)
                    .and_then(|entry| entry.route_for(protocol))
            }
            .filter(|current| {
                let same_alias = current.alias == route.alias
                    || (matches!(
                        req.kind,
                        ConsumerKind::NativeKayaChat
                            | ConsumerKind::NativeAux
                            | ConsumerKind::NativeIm(_)
                    ) && protocol == Protocol::OpenAiChat
                        && current.alias.trim().is_empty()
                        && route.alias == current.provider_id);
                same_alias
                    && current.protocol == Some(protocol)
                    && current.route_id == route.route_id
                    && current.provider_id == route.provider_id
                    && current.model == route.model
                    && current.base_url == route.base_url
                    && current.adapter == route.adapter
                    && current.upstream_flavor == route.upstream_flavor
                    && current.extra_headers == route.extra_headers
                    && current.session_fallback == route.session_fallback
                    && current.oauth_preset_id == route.oauth_preset_id
                    && current.account_id == route.account_id
                    && current.auth == RouteAuth::Bearer
                    && current.auth == route.auth
                    && current.oauth_bearer
                    && route.oauth_bearer
                    && current
                        .api_key
                        .as_deref()
                        .is_some_and(|key| !key.trim().is_empty())
            })
            .ok_or(ConsumerInstallError::RevisionDrift)?;
            route.api_key.clone_from(&current.api_key);
        }

        let token_key = consumer_token_key(token.as_str());
        let scope_id = new_scope_id();
        let revision = guard.revision;
        let expires_at = now_unix_secs().saturating_add(req.ttl_secs);
        let alias = req.route.alias.clone();
        let grant = ConsumerGrant {
            scope_id: scope_id.clone(),
            endpoint: req.endpoint,
            process: req.process,
            route: ConsumerRouteIdentity {
                provider_id: req.route.provider_id.clone(),
                model_id: req.route.model.clone(),
                protocol,
                alias: alias.clone(),
            },
            kind: req.kind,
            expires_at,
            revision,
        };

        let mut next = (**guard).clone();
        if let Some(old) = next.consumers.insert(token_key.clone(), grant) {
            next.consumer_routes.remove(&old.scope_id);
            if let Some(policy) = next.supervisor_budgets.remove(&old.scope_id) {
                policy.budget.revoke();
            }
            if let Some(gate) = next.chat_report_gates.remove(&old.scope_id) {
                gate.revoke();
            }
            next.native_chat_send_gates.remove(&old.scope_id);
        }
        if let Some(policy) = supervisor {
            next.supervisor_budgets.insert(scope_id.clone(), policy);
        }
        if let Some(gate) = native_chat_send_gate {
            next.native_chat_send_gates.insert(scope_id.clone(), gate);
        }
        next.consumer_routes.insert(scope_id.clone(), req.route);
        *guard = Arc::new(next);

        Ok(IssuedConsumerGrant {
            token_key,
            scope_id,
            revision,
            expires_at,
            alias,
            token,
        })
    }

    /// 签发并原子登记一条生产 consumer grant 与其隔离 `consumer_routes` 条目。
    ///
    /// 保持 `next.revision` **不变**,使同代共存的其它活跃 consumer 保持有效;
    /// 任何 `swap_snapshot` 都会递增 revision 并清空全部 consumers 与 consumer_routes。
    pub fn install_consumer(
        &self,
        req: ConsumerGrantRequest,
    ) -> Result<IssuedConsumerGrant, ConsumerInstallError> {
        let token = issue_production_token();
        self.install_consumer_with_token(token, req)
    }

    /// Native 回合把会话、内置账号和当跳凭据许可同 grant 一起发布。
    pub fn install_native_model_consumer(
        &self,
        req: ConsumerGrantRequest,
        send_gate: Option<Arc<NativeChatSendGate>>,
    ) -> Result<IssuedConsumerGrant, ConsumerInstallError> {
        if req.kind.proxy_scope() != crate::net::proxy::ProxyScope::Models {
            return Err(ConsumerInstallError::MissingProtocol);
        }
        self.install_consumer_internal(issue_production_token(), req, None, send_gate)
    }

    /// 主 Chat 临时线程使用报告时收窄当前进程 grant 的出站许可。
    /// 回合完成通过进程 grant 撤销清理；不得在同一 scope 中切换回宽权限。
    pub fn attach_chat_report_permit(
        &self,
        token_key: &str,
        permit: Arc<dyn crate::gateway::supervisor_budget::SupervisorPermit>,
    ) -> Result<(), ConsumerInstallError> {
        let mut guard = self.inner.snapshot.write();
        let grant = guard
            .consumers
            .get(token_key)
            .filter(|grant| {
                grant.kind == ConsumerKind::CodexMainChat
                    && grant.revision == guard.revision
                    && now_unix_secs() < grant.expires_at
                    && !guard.chat_report_gates.contains_key(&grant.scope_id)
            })
            .ok_or(ConsumerInstallError::RevisionDrift)?;
        let scope = grant.scope_id.clone();
        Arc::make_mut(&mut *guard).chat_report_gates.insert(
            scope,
            Arc::new(ChatReportGate {
                permit,
                live: Mutex::new(true),
            }),
        );
        Ok(())
    }

    /// 按 SHA-256 `token_key` 就地续期仍有效的 consumer grant:只把 `expires_at`
    /// 延长到 `now + ttl_secs`(从不缩短),进程锚点、scope、路由与 `revision` 均不变。
    /// 已撤销 / 已过期 / 修订号已漂移的 grant 一律拒绝(`RevisionDrift`),调用方必须
    /// 回退到撤权重建;过期凭据永不复活。返回续期后的过期时间(unix 秒)。
    pub fn renew_consumer(
        &self,
        token_key: &str,
        ttl_secs: u64,
    ) -> Result<u64, ConsumerInstallError> {
        if ttl_secs == 0 || ttl_secs > MAX_CONSUMER_TTL_SECS {
            return Err(ConsumerInstallError::InvalidTtl);
        }
        let mut guard = self.inner.snapshot.write();
        let now = now_unix_secs();
        let current_revision = guard.revision;
        let Some(grant) = guard.consumers.get(token_key) else {
            return Err(ConsumerInstallError::RevisionDrift);
        };
        if now >= grant.expires_at || grant.revision != current_revision {
            return Err(ConsumerInstallError::RevisionDrift);
        }
        let next_expiry = now.saturating_add(ttl_secs);
        if next_expiry <= grant.expires_at {
            return Ok(grant.expires_at);
        }
        let snapshot = Arc::make_mut(&mut *guard);
        let Some(grant) = snapshot.consumers.get_mut(token_key) else {
            return Err(ConsumerInstallError::RevisionDrift);
        };
        grant.expires_at = next_expiry;
        Ok(next_expiry)
    }

    /// 按 SHA-256 `token_key` 立即撤销单条 consumer grant 与其 `consumer_routes` 条目;
    /// 保持 `revision` 不变,不影响同代共存的其它活跃 consumer。
    pub fn revoke_consumer(&self, token_key: &str) -> bool {
        let mut guard = self.inner.snapshot.write();
        if !guard.consumers.contains_key(token_key) {
            return false;
        }
        let mut next = (**guard).clone();
        let Some(removed) = next.consumers.remove(token_key) else {
            return false;
        };
        next.consumer_routes.remove(&removed.scope_id);
        if let Some(policy) = next.supervisor_budgets.remove(&removed.scope_id) {
            policy.budget.close_turn();
        }
        if let Some(gate) = next.chat_report_gates.remove(&removed.scope_id) {
            gate.revoke();
        }
        next.native_chat_send_gates.remove(&removed.scope_id);
        *guard = Arc::new(next);
        true
    }

    /// 安装 seam：**先取写锁，再从同一 guard 复制快照**（Task 4 reviewer
    /// 修正）——旧形态 `self.snapshot()` 先读克隆、后取写锁，两锁之间插入
    /// 的 swap 会被静默覆盖（revision 回退 / 已撤销 grant 复活）。复制、
    /// 递增 revision、发布全在同一写锁临界区内完成。
    #[cfg(any(test, feature = "qualification"))]
    pub(crate) fn install_consumer_for_test(&self, token: &str, mut grant: ConsumerGrant) {
        let mut guard = self.inner.snapshot.write();
        let mut next = (**guard).clone();
        next.revision = next
            .revision
            .checked_add(1)
            .expect("snapshot revision exhausted");
        grant.revision = next.revision;
        next.consumers.insert(consumer_token_key(token), grant);
        *guard = Arc::new(next);
    }

    /// 撤销 seam：同样先取写锁再复制（与安装 seam 同一纪律）；只删除指定
    /// token key，其余 grant 保留但因 revision 递增而漂移失效（与生产替换
    /// 同一语义，绝不复活旧 grant）。
    #[cfg(any(test, feature = "qualification"))]
    pub(crate) fn revoke_consumer_for_test(&self, token: &str) {
        let mut guard = self.inner.snapshot.write();
        let mut next = (**guard).clone();
        next.revision = next
            .revision
            .checked_add(1)
            .expect("snapshot revision exhausted");
        next.consumers.remove(&consumer_token_key(token));
        *guard = Arc::new(next);
    }

    /// 取当前快照的 Arc(一次 clone;调用方持有期间不受后续 swap 影响,
    /// 读到的 routes / tokens / catalog 恒为同一代)。
    pub fn snapshot(&self) -> Arc<RouteSnapshot> {
        Arc::clone(&self.inner.snapshot.read())
    }

    /// 发布按快照 -> 预算/汇报锁撤权。首次 poll 已持预算/汇报锁时
    /// 只能试取快照，争用即拒绝，不能在这里等发布完成。
    pub(super) fn try_with_current_snapshot<T>(
        &self,
        step: impl FnOnce(&RouteSnapshot) -> T,
    ) -> Option<T> {
        let snapshot = self.inner.snapshot.try_read()?;
        Some(step(&snapshot))
    }

    /// 登出立即撤销该供应商在绑定路由、目录和 consumer 路由中的凭据。
    pub fn revoke_provider_oauth(&self, provider_id: &str) {
        let mut guard = self.inner.snapshot.write();
        let matches = |route: &EntryRoute| route.provider_id == provider_id && route.oauth_bearer;
        if !guard.routes.values().any(matches)
            && !guard.consumer_routes.values().any(matches)
            && !guard
                .native_chat_routes
                .iter()
                .flat_map(|routes| routes.values())
                .any(matches)
            && !guard
                .catalog
                .values()
                .flat_map(|entry| entry.routes.values())
                .any(matches)
        {
            return;
        }
        let snapshot = Arc::make_mut(&mut *guard);
        for route in snapshot
            .routes
            .values_mut()
            .chain(snapshot.consumer_routes.values_mut())
            .chain(
                snapshot
                    .native_chat_routes
                    .iter_mut()
                    .flat_map(|routes| routes.values_mut()),
            )
            .chain(
                snapshot
                    .catalog
                    .values_mut()
                    .flat_map(|entry| entry.routes.values_mut()),
            )
            .filter(|route| matches(route))
        {
            route.clear_oauth_bearer();
        }
    }

    /// 注入 401 刷新接缝(Task 6;壳层在 boot 时装配一次)。
    pub fn set_auth_hook(&self, hook: Arc<dyn RouteAuthHook>) {
        *self.inner.auth_hook.write() = Some(hook);
    }

    /// 取刷新接缝(None = 不重放:401 原样透传)。
    pub fn auth_hook(&self) -> Option<Arc<dyn RouteAuthHook>> {
        Some(Arc::clone(self.inner.auth_hook.read().as_ref()?))
    }

    #[cfg(any(test, feature = "test-helpers"))]
    pub fn set_before_upstream_poll_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.inner.before_upstream_poll.lock() = hook;
    }

    #[cfg(any(test, feature = "test-helpers"))]
    pub(crate) fn before_upstream_poll_hook(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        self.inner.before_upstream_poll.lock().clone()
    }

    #[cfg(any(test, feature = "test-helpers"))]
    pub fn set_before_transport_commit_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.inner.before_transport_commit.lock() = hook;
    }

    #[cfg(any(test, feature = "test-helpers"))]
    pub(crate) fn before_transport_commit_hook(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        self.inner.before_transport_commit.lock().clone()
    }

    /// 原子更新 oauth 路由的 bearer(Task 6 首 401 刷新成功后):
    /// 匹配 `provider_id + route_id + oauth_bearer + expected_bearer` 的路由
    /// 与目录切片一起换到新值;不动 tokens / catalog 键集。expected 比较与
    /// 读-改-写全程持同一把写锁,旧请求不得覆盖并发换入的新 bearer。
    ///
    /// 2026-10-28(复审 Important #1):`account_id` 随 bearer **同一次** CAS
    /// 换入 —— `chatgpt-account-id` 与 access token 同源(见
    /// [`RefreshedBearer`]),分两步写会让中间态把新 token 配旧身份发出去。
    #[cfg(any(test, feature = "qualification"))]
    pub fn replace_route_bearer(
        &self,
        provider_id: &str,
        route_id: &str,
        expected_bearer: &str,
        token: &str,
        account_id: Option<&str>,
    ) -> bool {
        self.update_oauth_routes(provider_id, route_id, expected_bearer, |r| {
            r.api_key = Some(token.to_string());
            r.auth = RouteAuth::Bearer;
            r.account_id = account_id.map(str::to_string);
        })
    }

    #[cfg(test)]
    fn approve_oauth_replay(
        &self,
        select: impl FnOnce(&RouteSnapshot) -> Option<EntryRoute>,
        rejected: &str,
        rejected_account: Option<&str>,
        refreshed: &RefreshedBearer,
        builtin_scope: Option<&str>,
    ) -> bool {
        self.with_approved_oauth_replay(
            select,
            rejected,
            rejected_account,
            refreshed,
            builtin_scope,
            || (),
        )
        .is_some()
    }

    /// 同一份当前快照上验证重放、CAS 更新凭据并提交传输。
    /// 已由并发请求写入同一结果时可复用。
    pub(super) fn with_approved_oauth_replay<T>(
        &self,
        select: impl FnOnce(&RouteSnapshot) -> Option<EntryRoute>,
        rejected: &str,
        rejected_account: Option<&str>,
        refreshed: &RefreshedBearer,
        builtin_scope: Option<&str>,
        send: impl FnOnce() -> T,
    ) -> Option<T> {
        let mut guard = self.inner.snapshot.try_write()?;
        let current = select(&guard)?;
        if current.api_key.as_deref() == Some(refreshed.token.as_str())
            && current.account_id == refreshed.account_id
        {
            return Some(send());
        }
        if current.api_key.as_deref() != Some(rejected)
            || current.account_id.as_deref() != rejected_account
        {
            return None;
        }
        Self::mutate_oauth_authority(
            Arc::make_mut(&mut *guard),
            &current,
            builtin_scope,
            |route| {
                route.api_key = Some(refreshed.token.clone());
                route.account_id.clone_from(&refreshed.account_id);
            },
        );
        Some(send())
    }

    /// 仅在当前仍授权原请求的路由、且凭据是实际被拒的一对时擦除同源凭据。
    pub(super) fn clear_current_oauth_bearer(
        &self,
        select: impl FnOnce(&RouteSnapshot) -> Option<EntryRoute>,
        rejected: &EntryRoute,
        builtin_scope: Option<&str>,
    ) {
        let mut guard = self.inner.snapshot.write();
        let Some(current) = select(&guard) else {
            return;
        };
        if current.same_credential(rejected) {
            Self::mutate_oauth_authority(
                Arc::make_mut(&mut *guard),
                &current,
                builtin_scope,
                EntryRoute::clear_oauth_bearer,
            );
        }
    }

    fn mutate_oauth_authority(
        snapshot: &mut RouteSnapshot,
        current: &EntryRoute,
        builtin_scope: Option<&str>,
        mutate: impl Fn(&mut EntryRoute),
    ) {
        if let Some(scope) = builtin_scope {
            if let Some(route) = snapshot.consumer_routes.get_mut(scope) {
                mutate(route);
            }
            return;
        }
        // 同一目录预设下供应商条目的各模型共用一份 OAuth 包。缺少预设
        // 身份的路由沿用单模型范围，不推断其它模型也受同一凭据授权。
        let has_provider_authority = !current.provider_id.is_empty()
            && current
                .oauth_preset_id
                .as_deref()
                .is_some_and(|preset| !preset.trim().is_empty());
        for route in snapshot
            .routes
            .values_mut()
            .chain(snapshot.consumer_routes.values_mut())
            .chain(
                snapshot
                    .native_chat_routes
                    .iter_mut()
                    .flat_map(|routes| routes.values_mut()),
            )
            .chain(
                snapshot
                    .catalog
                    .values_mut()
                    .flat_map(|row| row.routes.values_mut()),
            )
        {
            if route.oauth_bearer
                && route.auth == RouteAuth::Bearer
                && route.provider_id == current.provider_id
                && route.oauth_preset_id == current.oauth_preset_id
                && route.upstream_flavor == current.upstream_flavor
                && (has_provider_authority || route.route_id == current.route_id)
                && route.same_credential(current)
            {
                mutate(route);
            }
        }
    }

    /// 401 收尾清 route bearer(变 Passthrough):仅 current 仍是本请求的
    /// expected bearer 时清理;并发换入的新 bearer 与 RouteAuth 保持不变。
    ///
    /// 2026-10-28(第七轮 review):**账号身份同一次 CAS 一起清** ——
    /// `chatgpt-account-id` 与 access token 同源,留着就是「无凭据但残留
    /// 身份」的幽灵状态(同 [`Self::replace_route_bearer`] 的同源口径)。
    #[cfg(test)]
    fn clear_route_bearer(&self, provider_id: &str, route_id: &str, expected_bearer: &str) {
        self.update_oauth_routes(provider_id, route_id, expected_bearer, |r| {
            r.api_key = None;
            r.auth = RouteAuth::Passthrough;
            r.oauth_bearer = false;
            r.account_id = None;
        });
    }

    #[cfg(any(test, feature = "qualification"))]
    fn update_oauth_routes(
        &self,
        provider_id: &str,
        route_id: &str,
        expected_bearer: &str,
        mutate: impl Fn(&mut EntryRoute),
    ) -> bool {
        let mut guard = self.inner.snapshot.write();
        let mut next = (**guard).clone();
        let matches = |r: &EntryRoute| {
            r.oauth_bearer
                && r.provider_id == provider_id
                && r.route_id == route_id
                && r.api_key.as_deref() == Some(expected_bearer)
        };
        let mut matched = false;
        for route in next
            .routes
            .values_mut()
            .chain(next.consumer_routes.values_mut())
            .chain(
                next.native_chat_routes
                    .iter_mut()
                    .flat_map(|routes| routes.values_mut()),
            )
            .chain(
                next.catalog
                    .values_mut()
                    .flat_map(|row| row.routes.values_mut()),
            )
            .filter(|route| matches(route))
        {
            matched = true;
            mutate(route);
        }
        if matched {
            *guard = Arc::new(next);
        }
        matched
    }

    /// 占位 token → agent_id(§16-D4:占位 token 升格为路由标识)。
    ///
    /// 测试与诊断入口。生产 handler 持有同一份快照完成身份、绑定和目录选路。
    pub fn lookup_agent(&self, token: &str) -> Option<String> {
        self.snapshot().tokens.get(token).cloned()
    }

    /// agent_id → 绑定路由。**测试 / 诊断用**(生产同 [`Self::lookup_agent`])。
    pub fn route_for(&self, agent_id: &str) -> Option<EntryRoute> {
        self.snapshot().routes.get(agent_id).cloned()
    }

    /// token → agent → route 合并为一次读锁(T7 review M4,T9 收口):
    /// `lookup_agent` + `route_for` 两次独立读之间 `swap_snapshot` 换入会
    /// 拼出「新 token 表 + 旧路由表」的混合态;且省一次读锁。返回
    /// `(agent_id, route)`:token 未知 → None;token 认识但无路由 →
    /// `Some((agent, None))`。server 对未知 token 改用目录选路，不再据此判 401。
    pub fn resolve_token(&self, token: &str) -> Option<(String, Option<EntryRoute>)> {
        let snap = self.snapshot();
        let agent = snap.tokens.get(token)?.clone();
        let route = snap.routes.get(&agent).cloned();
        Some((agent, route))
    }

    pub fn scrub_level(&self) -> ScrubLevel {
        self.snapshot().scrub_level
    }

    pub fn strict_unknown(&self) -> bool {
        self.snapshot().strict_unknown
    }

    pub fn tokenizer(&self) -> Arc<Mutex<Tokenizer>> {
        Arc::clone(&self.inner.tokenizer)
    }

    pub(super) async fn wait_for_tokenizer_turn(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.inner.tokenizer_request_turn)
            .lock_owned()
            .await
    }

    /// 命中计数:有 Tokenized 命中 → tokenized_requests +1(并按请求记**入站**
    /// 字节,见 tokenized_bytes 字段注释);Warned 命中按事件数累加(§14.6:
    /// Balanced/Minimal 高熵只 Warned)。
    pub fn record_hit(&self, hits: &[TokenHit], body_bytes: usize) {
        if hits.iter().any(|h| h.action == HitAction::Tokenized) {
            self.inner
                .tokenized_requests
                .fetch_add(1, Ordering::Relaxed);
            self.inner
                .tokenized_bytes
                .fetch_add(body_bytes as u64, Ordering::Relaxed);
        }
        let warned = hits
            .iter()
            .filter(|h| h.action == HitAction::Warned)
            .count() as u64;
        if warned > 0 {
            self.inner
                .warned_events
                .fetch_add(warned, Ordering::Relaxed);
        }
    }

    /// 未知路径混合计数:strict 403 拒绝 + 实际透传;不含 ChatGPT 路径闸 400。
    /// warn 级 app_log 由 server handler 发。
    pub fn record_unknown_path(&self, _path: &str) {
        self.inner.unknown_paths.fetch_add(1, Ordering::Relaxed);
    }

    pub fn counters(&self) -> (u64, u64, u64) {
        (
            self.inner.tokenized_requests.load(Ordering::Relaxed),
            self.inner.warned_events.load(Ordering::Relaxed),
            self.inner.unknown_paths.load(Ordering::Relaxed),
        )
    }

    /// 流式空闲看门狗中止计数(2026-10-20 批次一 §6.1:帧间隔超上限即中止
    /// 读取并发协议终结信号)。
    pub fn record_upstream_timeout(&self) {
        self.inner.upstream_timeouts.fetch_add(1, Ordering::Relaxed);
    }

    /// 流中途断流计数(§6.2:传输错误同样发协议终结信号,不再裸截断)。
    pub fn record_upstream_stream_error(&self) {
        self.inner
            .upstream_stream_errors
            .fetch_add(1, Ordering::Relaxed);
    }

    /// `(upstream_timeouts, upstream_stream_errors)`:app_log warn 之外的
    /// 可观测面,经 `gateway_get_status` 透出。
    pub fn upstream_counters(&self) -> (u64, u64) {
        (
            self.inner.upstream_timeouts.load(Ordering::Relaxed),
            self.inner.upstream_stream_errors.load(Ordering::Relaxed),
        )
    }

    /// 同一路由和端点近期拒绝过该选项时跳过自动注入。
    pub(super) fn usage_inject_disabled(&self, route_id: &str, base_url: &str) -> bool {
        let now = Instant::now();
        self.inner
            .no_usage_inject
            .lock()
            .get(route_id)
            .is_some_and(|(endpoint, deadline)| endpoint == base_url && now < *deadline)
    }

    /// 400 去注入重试成功后，暂时停止该端点的自动注入。
    pub(super) fn disable_usage_inject(&self, route_id: &str, base_url: &str) {
        let now = Instant::now();
        let mut rejected = self.inner.no_usage_inject.lock();
        if !rejected.contains_key(route_id) && rejected.len() >= MAX_USAGE_INJECT_REJECTIONS {
            rejected.retain(|_, (_, deadline)| now < *deadline);
            if let Some((oldest_route, _)) = rejected
                .iter()
                .min_by_key(|(_, (_, deadline))| *deadline)
                .filter(|_| rejected.len() >= MAX_USAGE_INJECT_REJECTIONS)
            {
                let oldest_route = oldest_route.clone();
                rejected.remove(&oldest_route);
            }
        }
        rejected.insert(
            route_id.to_owned(),
            (base_url.to_owned(), now + USAGE_INJECT_RECHECK_AFTER),
        );
    }

    /// 测试用:关闭 app_log 落盘(避免写真实 `~/.kaya/logs`)。生产默认开。
    pub fn set_app_log(&self, on: bool) {
        self.inner.app_log.store(on, Ordering::Relaxed);
    }

    pub fn app_log_enabled(&self) -> bool {
        self.inner.app_log.load(Ordering::Relaxed)
    }

    /// 测试用:关闭审计落盘(避免写真实 `~/.kaya/audit`)。生产默认开。
    pub fn set_audit(&self, on: bool) {
        self.inner.audit.store(on, Ordering::Relaxed);
    }

    pub fn audit_enabled(&self) -> bool {
        self.inner.audit.load(Ordering::Relaxed)
    }

    /// 测试用:审计 base_dir 覆写(注入 tempdir;不进 ENSURED_EVENT_DIRS
    /// 生产路径假设,audit::io 按完整路径各自缓存,互不干扰)。
    pub fn set_audit_dir(&self, dir: PathBuf) {
        *self.inner.audit_dir.lock() = Some(dir);
    }

    pub fn audit_base_dir(&self) -> PathBuf {
        self.inner
            .audit_dir
            .lock()
            .clone()
            .unwrap_or_else(crate::audit::io::audit_base_dir)
    }

    /// 测试用:app_log base_dir 覆写(注入 tempdir;同 set_audit_dir 先例,
    /// 生产路径仍是 `app_log::io::app_log_dir()`)。
    pub fn set_app_log_dir(&self, dir: PathBuf) {
        *self.inner.app_log_dir.lock() = Some(dir);
    }

    pub fn app_log_base_dir(&self) -> PathBuf {
        self.inner
            .app_log_dir
            .lock()
            .clone()
            .unwrap_or_else(crate::app_log::io::app_log_dir)
    }

    /// 宿主显式注入用量部署；未装配云部署时默认 Local。
    pub fn set_usage_deployment(&self, deployment: crate::usage_stats::UsageDeployment) {
        *self.inner.usage_deployment.lock() = deployment;
    }
    pub fn usage_deployment(&self) -> crate::usage_stats::UsageDeployment {
        *self.inner.usage_deployment.lock()
    }

    /// 测试用:关闭用量事件落盘(避免写真实 `~/.kaya/usage`)。生产默认开。
    pub fn set_usage(&self, on: bool) {
        self.inner.usage.store(on, Ordering::Relaxed);
    }

    pub fn usage_enabled(&self) -> bool {
        self.inner.usage.load(Ordering::Relaxed)
    }

    /// 测试用:用量事件目录覆写(注入 tempdir;同 set_audit_dir 先例,
    /// 生产路径仍是 `usage_stats::usage_dir()`)。
    pub fn set_usage_dir(&self, dir: PathBuf) {
        *self.inner.usage_dir.lock() = Some(dir);
    }

    /// 用量事件目录:None → 生产路径 `usage_stats::usage_dir()`;
    /// HOME 缺失(最小化容器)→ None = 不记账(绝不落到进程 CWD)。
    ///
    /// 命名对齐 `audit_base_dir()` / `app_log_base_dir()`(同族的"底目录"
    /// 语义);返回 `Option` 与那两个不同 —— 那两个是纯路径拼接,本方法
    /// 的兜底值依赖 HOME,HOME 缺失时**没有**可用路径(宁可漏记也不把
    /// 事件文件写进进程 CWD)。
    pub fn usage_base_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = self.inner.usage_dir.lock().clone() {
            return Some(dir);
        }
        crate::usage_stats::usage_dir()
    }

    /// 测试隔离:隐私明细也必须能禁写 / 注入 tempdir,不能因关了审计
    /// 和用量就误以为没有 IO,把合成 secret 写进开发者真实 ~/.kaya。
    pub fn set_privacy(&self, on: bool) {
        self.inner.privacy.store(on, Ordering::Relaxed);
    }

    pub fn set_privacy_dir(&self, dir: PathBuf) {
        *self.inner.privacy_dir.lock() = Some(dir);
    }

    pub fn privacy_base_dir(&self) -> Option<PathBuf> {
        if !self.inner.privacy.load(Ordering::Relaxed) {
            return None;
        }
        self.inner
            .privacy_dir
            .lock()
            .clone()
            .or_else(|| crate::data_root::kaya_root().map(|root| root.join("gateway")))
    }

    pub(super) fn reserve_privacy_write(
        &self,
        estimated_bytes: usize,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let units = estimated_bytes.div_ceil(PRIVACY_WRITE_UNIT).max(1);
        self.inner
            .privacy_write_budget
            .clone()
            .try_acquire_many_owned(u32::try_from(units).ok()?)
            .ok()
    }

    pub(super) fn privacy_write_turn(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.inner.privacy_write_turn)
    }

    pub(super) fn note_dropped_privacy_batch(&self) -> u64 {
        self.inner
            .dropped_privacy_batches
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }

    pub(super) fn reserve_event_write(
        &self,
        estimated_bytes: usize,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let units = estimated_bytes.div_ceil(EVENT_WRITE_UNIT).max(1);
        self.inner
            .event_write_budget
            .clone()
            .try_acquire_many_owned(u32::try_from(units).ok()?)
            .ok()
    }

    pub(super) fn event_write_turn(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.inner.event_write_turn)
    }

    pub(super) fn note_dropped_event_write(&self) -> u64 {
        self.inner
            .dropped_event_writes
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1)
    }

    pub(super) fn reserve_auxiliary_write(
        &self,
        estimated_bytes: usize,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let units = estimated_bytes.div_ceil(AUXILIARY_WRITE_UNIT).max(1);
        let permit = u32::try_from(units).ok().and_then(|units| {
            self.inner
                .auxiliary_write_budget
                .clone()
                .try_acquire_many_owned(units)
                .ok()
        });
        if permit.is_none() {
            self.inner
                .dropped_auxiliary_writes
                .fetch_add(1, Ordering::Relaxed);
        }
        permit
    }

    pub(super) fn auxiliary_write_turn(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.inner.auxiliary_write_turn)
    }

    /// 因积压达到额度而跳过的辅助写入累计数，仅计数。
    pub fn dropped_auxiliary_writes(&self) -> u64 {
        self.inner.dropped_auxiliary_writes.load(Ordering::Relaxed)
    }

    /// 非流式响应总超时的测试覆写(None = 生产路径用
    /// `server.rs::NON_STREAM_TIMEOUT`)。挂死上游的端到端超时测试注入
    /// 1s —— 否则要真等 300s;见字段注释(为何不是模块级 OnceLock)。
    pub fn set_non_stream_timeout(&self, timeout: Option<Duration>) {
        *self.inner.non_stream_timeout.lock() = timeout;
    }

    /// 本次请求生效的非流式总超时:测试覆写优先,否则用调用方传的生产常量。
    pub fn non_stream_timeout(&self, default: Duration) -> Duration {
        self.inner.non_stream_timeout.lock().unwrap_or(default)
    }

    /// 响应头超时(time-to-headers)的测试覆写(None = 生产路径用
    /// `server.rs::HEADERS_TIMEOUT`)。「TCP 建连成功但永不回任何字节」的
    /// 端到端测试注入 1s —— 否则要真等 300s;同 `set_non_stream_timeout` 先例。
    pub fn set_headers_timeout(&self, timeout: Option<Duration>) {
        *self.inner.headers_timeout.lock() = timeout;
    }

    /// 本次请求生效的响应头超时:测试覆写优先,否则用调用方传的生产常量。
    pub fn headers_timeout(&self, default: Duration) -> Duration {
        self.inner.headers_timeout.lock().unwrap_or(default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::tokenize::HitAction;

    fn hit(category: &'static str, action: HitAction) -> TokenHit {
        TokenHit {
            category,
            action,
            bytes: 10,
            original: "fixture-original".to_string(),
            token: None,
            ..Default::default()
        }
    }

    /// Task 9 fixture:一条完整 EntryRoute(v2 形状:route_id = p:m,带别名段)。
    fn route(model: &str, route_id: &str, alias: &str, proto: Protocol) -> EntryRoute {
        EntryRoute {
            base_url: "https://api.deepseek.com/v1".to_string(),
            model: model.to_string(),
            api_key: Some("real-key".to_string()),
            protocol: Some(proto),
            adapter: None,
            route_id: route_id.to_string(),
            alias: alias.to_string(),
            provider_id: "p_aaaa0001".to_string(),
            auth: RouteAuth::Bearer,
            oauth_bearer: false,
            oauth_preset_id: None,
            extra_headers: Vec::new(),
            session_fallback: None,
            account_id: None,
            upstream_flavor: None,
        }
    }

    /// review Minor:承载真实 key / OAuth access token 的路由,其 Debug 必须
    /// redacted —— 任何诊断日志 / panic 文本都不得原样带出凭据。
    #[test]
    fn entry_route_debug_redacts_api_key() {
        let r = route("m", "p_aaaa0001:m", "slug-m", Protocol::OpenAiChat);
        let text = format!("{r:?}");
        assert!(!text.contains("real-key"), "凭据不得进 Debug: {text}");
        assert!(text.contains("<redacted>"));
        let snap = RouteSnapshot {
            routes: [("kimi-code".to_string(), r)].into_iter().collect(),
            ..RouteSnapshot::default()
        };
        let snap_text = format!("{snap:?}");
        assert!(
            !snap_text.contains("real-key"),
            "RouteSnapshot 同样不得带出: {snap_text}"
        );
    }

    #[test]
    fn snapshot_defaults_minimal_and_non_strict() {
        let s = RouteSnapshot::default();
        assert_eq!(s.scrub_level, ScrubLevel::Minimal);
        assert!(!s.strict_unknown);
        assert!(s.routes.is_empty() && s.tokens.is_empty());
        // 2026-10-20 批次一 §7.2:看门狗缺省 120s(config 未设置时的回退值)。
        assert_eq!(s.stream_idle_timeout_secs, DEFAULT_STREAM_IDLE_TIMEOUT_SECS);
        assert_eq!(DEFAULT_STREAM_IDLE_TIMEOUT_SECS, 120);
    }

    /// §6.1 / §6.2:上游中止计数器(与 tokenized_requests 同模式)独立于
    /// `counters()`,壳层经 `gateway_get_status` 分别透出。
    #[test]
    fn upstream_counters_track_timeouts_and_stream_errors() {
        let st = GatewayState::new(Tokenizer::new([1u8; 32], vec![]));
        assert_eq!(st.upstream_counters(), (0, 0));
        assert_eq!(st.counters(), (0, 0, 0), "上游中止不得污染既有计数面");
        st.record_upstream_timeout();
        st.record_upstream_timeout();
        st.record_upstream_stream_error();
        assert_eq!(st.upstream_counters(), (2, 1));
        assert_eq!(st.counters(), (0, 0, 0));
    }

    #[test]
    fn swap_snapshot_atomic_and_lookups() {
        let st = GatewayState::new(Tokenizer::new([1u8; 32], vec![]));
        assert!(st.lookup_agent("kayagw_a_b").is_none());
        let mut snap = RouteSnapshot::default();
        snap.tokens
            .insert("kayagw_kimi-code_x1".to_string(), "kimi-code".to_string());
        snap.routes.insert(
            "kimi-code".to_string(),
            route(
                "deepseek-v4-flash",
                "p_aaaa0001:deepseek-v4-flash",
                "deepseek",
                Protocol::OpenAiChat,
            ),
        );
        snap.strict_unknown = true;
        st.swap_snapshot(snap);
        assert_eq!(
            st.lookup_agent("kayagw_kimi-code_x1").as_deref(),
            Some("kimi-code")
        );
        assert!(st.lookup_agent("kayagw_other").is_none());
        let route = st.route_for("kimi-code").unwrap();
        assert_eq!(route.model, "deepseek-v4-flash");
        assert!(st.route_for("ghost").is_none());
        assert!(st.strict_unknown());
    }

    #[test]
    fn counters_track_tokenized_warned_unknown() {
        let st = GatewayState::new(Tokenizer::new([1u8; 32], vec![]));
        assert_eq!(st.counters(), (0, 0, 0));
        // 有 Tokenized 命中 → tokenized_requests +1
        st.record_hit(&[hit("email", HitAction::Tokenized)], 128);
        assert_eq!(st.counters(), (1, 0, 0));
        // Warned 命中按事件数累加,且带 Tokenized 的同请求只记一次 request
        st.record_hit(
            &[
                hit("deepseek-key", HitAction::Tokenized),
                hit("entropy-string", HitAction::Warned),
                hit("entropy-string", HitAction::Warned),
            ],
            64,
        );
        assert_eq!(st.counters(), (2, 2, 0));
        // 空命中不记 request
        st.record_hit(&[], 32);
        assert_eq!(st.counters(), (2, 2, 0));
        st.record_unknown_path("/v1/foo");
        st.record_unknown_path("/v1/foo");
        assert_eq!(st.counters(), (2, 2, 2));
    }

    #[test]
    fn resolve_token_single_read_distinguishes_unknown_and_unrouted() {
        let st = GatewayState::new(Tokenizer::new([1u8; 32], vec![]));
        assert!(st.resolve_token("kayagw_a_b").is_none());
        let mut snap = RouteSnapshot::default();
        snap.tokens
            .insert("kayagw_kimi-code_x1".to_string(), "kimi-code".to_string());
        snap.tokens
            .insert("kayagw_ghost_x2".to_string(), "ghost".to_string());
        snap.routes.insert(
            "kimi-code".to_string(),
            route(
                "deepseek-v4-flash",
                "p_aaaa0001:deepseek-v4-flash",
                "deepseek",
                Protocol::OpenAiChat,
            ),
        );
        st.swap_snapshot(snap);
        // token 认识且有路由
        let (agent, route) = st.resolve_token("kayagw_kimi-code_x1").unwrap();
        assert_eq!(agent, "kimi-code");
        assert_eq!(route.unwrap().model, "deepseek-v4-flash");
        // token 认识但无路由(server → 结构化 502 分支)
        let (agent, route) = st.resolve_token("kayagw_ghost_x2").unwrap();
        assert_eq!(agent, "ghost");
        assert!(route.is_none());
    }

    /// 精确协议:只有 chat 切片的行,responses / anthropic 均 None
    /// (同族不再代偿;2026-10-19 Task 3)。
    #[test]
    fn catalog_entry_no_cross_protocol_fallback() {
        let ce = CatalogEntry {
            provider_id: "p_aaaa0001".into(),
            model_id: "deepseek-v4-flash".into(),
            provider_name: "DeepSeek".into(),
            display_name: "DeepSeek (deepseek-v4-flash)".into(),
            routes: [(
                Protocol::OpenAiChat,
                EntryRoute {
                    base_url: "https://api.deepseek.com/v1".into(),
                    model: "deepseek-v4-flash".into(),
                    api_key: Some("k".into()),
                    protocol: Some(Protocol::OpenAiChat),
                    route_id: "p_aaaa0001:deepseek-v4-flash".into(),
                    alias: "deepseek".into(),
                    provider_id: "p_aaaa0001".into(),
                    auth: RouteAuth::Bearer,
                    oauth_bearer: false,
                    oauth_preset_id: None,
                    adapter: None,
                    extra_headers: Vec::new(),
                    session_fallback: None,
                    account_id: None,
                    upstream_flavor: None,
                },
            )]
            .into_iter()
            .collect(),
            ..CatalogEntry::default()
        };
        assert_eq!(
            ce.route_for(Protocol::OpenAiChat).unwrap().model,
            "deepseek-v4-flash"
        );
        assert!(ce.route_for(Protocol::OpenAiResponses).is_none());
        assert!(ce.route_for(Protocol::Anthropic).is_none());
    }

    /// Task 3:目录行按**精确协议**切片 —— chat / responses / anthropic
    /// 三键互不代偿(BTreeMap 键 = 入站协议,同族不再合并)。
    #[test]
    fn catalog_entry_route_for_protocol_is_exact() {
        let chat = route(
            "chat-model",
            "p_aaaa0001:chat-model",
            "chat",
            Protocol::OpenAiChat,
        );
        let responses = route(
            "responses-model",
            "p_aaaa0001:responses-model",
            "responses",
            Protocol::OpenAiResponses,
        );
        let entry = CatalogEntry {
            routes: [
                (Protocol::OpenAiChat, chat),
                (Protocol::OpenAiResponses, responses),
            ]
            .into_iter()
            .collect(),
            ..CatalogEntry::default()
        };
        assert_eq!(
            entry.route_for(Protocol::OpenAiChat).unwrap().protocol,
            Some(Protocol::OpenAiChat)
        );
        assert_eq!(
            entry.route_for(Protocol::OpenAiResponses).unwrap().protocol,
            Some(Protocol::OpenAiResponses)
        );
        assert!(entry.route_for(Protocol::Anthropic).is_none());
    }

    /// Task 7(2026-10-19):适配回程的响应 `model` 用入站别名全称 ——
    /// `alias_full()` 对裸段补 `kaya/` 前缀,对已带前缀的形态原样返回
    /// (壳层 wire 投影与测试夹具两种形态都能安全格式化,不双重前缀)。
    #[test]
    fn entry_route_alias_full_prefixes_kaya_once() {
        let mut r = EntryRoute {
            alias: "deepseek".into(),
            ..EntryRoute::default()
        };
        assert_eq!(r.alias_full(), "kaya/deepseek");
        r.alias = "kaya/deepseek".into();
        assert_eq!(r.alias_full(), "kaya/deepseek", "已带前缀不得双重化");
        r.alias = String::new();
        assert_eq!(r.alias_full(), "kaya/", "空别名形态保持可预测");
    }

    #[test]
    fn catalog_entry_alias_segment_chain() {
        // 别名段链(与壳层 provider_model_alias 同口径):slug → legacy m_id → p_id。
        let mut ce = CatalogEntry {
            provider_id: "p_aaaa0001".into(),
            ..CatalogEntry::default()
        };
        assert_eq!(ce.alias_segment(), "p_aaaa0001");
        ce.legacy_entry_id = Some("m_aaaa0001".into());
        assert_eq!(ce.alias_segment(), "m_aaaa0001");
        ce.slug = Some("deepseek".into());
        assert_eq!(ce.alias_segment(), "deepseek");
    }

    #[test]
    fn adapter_kind_wire_codes_are_unique_and_stable() {
        // wire 短码是单一来源:壳层投影 / `/v1/models` 的 `kaya_adapter` /
        // agent 配置写入侧常量都由 `as_str` 派生 —— 词表漂移会直接打断
        // 前端徽标与 codex catalog 适配行识别。
        let all = [
            AdapterKind::ResponsesToChat,
            AdapterKind::ChatToResponses,
            AdapterKind::AnthropicToResponses,
        ];
        let codes: Vec<&str> = all.iter().map(|a| a.as_str()).collect();
        assert_eq!(
            codes,
            vec![
                "responses_to_chat",
                "chat_to_responses",
                "anthropic_to_responses"
            ]
        );
        let mut unique = codes.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), codes.len(), "wire 短码不得重复");
    }

    #[test]
    fn snapshot_arc_holds_consistent_view_across_swap() {
        let st = GatewayState::new(Tokenizer::new([1u8; 32], vec![]));
        let mut snap = RouteSnapshot::default();
        snap.tokens
            .insert("kayagw_kimi-code_x1".to_string(), "kimi-code".to_string());
        snap.catalog.insert(
            "p_aaaa0001:deepseek-v4-flash".to_string(),
            CatalogEntry {
                provider_id: "p_aaaa0001".into(),
                model_id: "deepseek-v4-flash".into(),
                display_name: "A".into(),
                routes: [(
                    Protocol::OpenAiChat,
                    EntryRoute {
                        route_id: "p_aaaa0001:deepseek-v4-flash".into(),
                        ..EntryRoute::default()
                    },
                )]
                .into_iter()
                .collect(),
                ..CatalogEntry::default()
            },
        );
        st.swap_snapshot(snap);
        let held = st.snapshot();
        st.swap_snapshot(RouteSnapshot::default()); // 换入空快照
                                                    // 持有的旧快照仍自洽:token 与 catalog 同代
        assert_eq!(
            held.tokens.get("kayagw_kimi-code_x1").map(|s| s.as_str()),
            Some("kimi-code")
        );
        assert!(held.catalog.contains_key("p_aaaa0001:deepseek-v4-flash"));
        // 新读看到新快照
        assert!(st.snapshot().catalog.is_empty());
    }

    #[test]
    fn app_log_flag_defaults_on_and_toggleable() {
        let st = GatewayState::new(Tokenizer::new([1u8; 32], vec![]));
        assert!(st.app_log_enabled());
        st.set_app_log(false);
        assert!(!st.app_log_enabled());
    }

    #[test]
    fn audit_flag_and_dir_override() {
        let st = GatewayState::new(Tokenizer::new([1u8; 32], vec![]));
        assert!(st.audit_enabled(), "审计落盘生产默认开");
        st.set_audit(false);
        assert!(!st.audit_enabled());
        // 默认 dir 指向真实 ~/.kaya/audit;覆写后指向注入路径(测试 tempdir)。
        let default_dir = st.audit_base_dir();
        assert!(
            default_dir.ends_with(std::path::Path::new(".kaya").join("audit")),
            "默认审计目录应在 ~/.kaya/audit 下: {default_dir:?}"
        );
        st.set_audit_dir(std::path::PathBuf::from("/tmp/kaya-audit-test"));
        assert_eq!(
            st.audit_base_dir(),
            std::path::PathBuf::from("/tmp/kaya-audit-test")
        );
    }

    // ── 2026-10-21 用量统计:注入黑名单 + 用量目录测试缝 ────────────────

    #[tokio::test(start_paused = true)]
    async fn usage_inject_rejection_is_scoped_and_expires() {
        let st = GatewayState::new(Tokenizer::new([1u8; 32], vec![]));
        let endpoint = "https://a.invalid/v1";
        assert!(!st.usage_inject_disabled("p_a:m_a", endpoint));
        st.disable_usage_inject("p_a:m_a", endpoint);
        assert!(st.usage_inject_disabled("p_a:m_a", endpoint));
        assert!(!st.usage_inject_disabled("p_b:m_b", endpoint));
        assert!(!st.usage_inject_disabled("p_a:m_a", "https://b.invalid/v1"));
        tokio::time::advance(USAGE_INJECT_RECHECK_AFTER).await;
        assert!(!st.usage_inject_disabled("p_a:m_a", endpoint));
    }

    /// 用量落盘开关生产默认开;目录覆写后指向注入路径(测试 tempdir)。
    #[test]
    fn usage_flag_defaults_on_and_dir_override() {
        let st = GatewayState::new(Tokenizer::new([1u8; 32], vec![]));
        assert!(st.usage_enabled(), "用量落盘生产默认开");
        st.set_usage(false);
        assert!(!st.usage_enabled());
        st.set_usage_dir(std::path::PathBuf::from("/tmp/kaya-usage-test"));
        assert_eq!(
            st.usage_base_dir(),
            Some(std::path::PathBuf::from("/tmp/kaya-usage-test"))
        );
    }

    // ── Task 6:显式认证 scheme + oauth bearer 更新接缝 + 401 重放 hook ──

    /// 默认 = Passthrough(不注入,占位符绝不回填);oauth_bearer 默认 false。
    #[test]
    fn entry_route_auth_defaults_to_passthrough() {
        let r = EntryRoute::default();
        assert_eq!(r.auth, RouteAuth::Passthrough);
        assert!(!r.oauth_bearer);
        assert!(r.provider_id.is_empty());
    }

    #[test]
    fn route_bearer_compare_and_swap_skips_stale_expected() {
        let st = GatewayState::new(Tokenizer::new([1u8; 32], vec![]));
        let mut snap = RouteSnapshot::default();
        let mut oauth = route(
            "kimi-for-coding",
            "p_aaaa0001:kimi-for-coding",
            "kimi",
            Protocol::OpenAiChat,
        );
        oauth.provider_id = "p_aaaa0001".into();
        oauth.api_key = Some("CURRENT-ACCESS".into());
        oauth.auth = RouteAuth::Bearer;
        oauth.oauth_bearer = true;
        snap.routes.insert("kimi-code".into(), oauth.clone());
        snap.catalog.insert(
            "p_aaaa0001:kimi-for-coding".into(),
            CatalogEntry {
                provider_id: "p_aaaa0001".into(),
                model_id: "kimi-for-coding".into(),
                routes: [(Protocol::OpenAiChat, oauth)].into_iter().collect(),
                ..CatalogEntry::default()
            },
        );
        st.swap_snapshot(snap);

        st.replace_route_bearer(
            "p_aaaa0001",
            "p_aaaa0001:kimi-for-coding",
            "STALE-ACCESS",
            "NEW-ACCESS",
            None,
        );
        st.clear_route_bearer("p_aaaa0001", "p_aaaa0001:kimi-for-coding", "STALE-ACCESS");

        let held = st.snapshot();
        let bound = held.routes.get("kimi-code").unwrap();
        assert_eq!(bound.api_key.as_deref(), Some("CURRENT-ACCESS"));
        assert_eq!(bound.auth, RouteAuth::Bearer);
        assert!(bound.oauth_bearer);
        let catalog = held
            .catalog
            .get("p_aaaa0001:kimi-for-coding")
            .unwrap()
            .routes
            .get(&Protocol::OpenAiChat)
            .unwrap();
        assert_eq!(catalog.api_key.as_deref(), Some("CURRENT-ACCESS"));
        assert_eq!(catalog.auth, RouteAuth::Bearer);
        assert!(catalog.oauth_bearer);
    }

    /// 原子更新 route bearer:routes 与 catalog 各协议切片同 provider/route_id
    /// 的 oauth 路由一次换到新值;非 oauth / 不匹配路由一个字不动。
    #[test]
    fn replace_route_bearer_updates_routes_and_catalog_atomically() {
        let st = GatewayState::new(Tokenizer::new([1u8; 32], vec![]));
        let mut snap = RouteSnapshot::default();
        let mut oauth = route(
            "kimi-for-coding",
            "p_aaaa0001:kimi-for-coding",
            "kimi",
            Protocol::OpenAiChat,
        );
        oauth.provider_id = "p_aaaa0001".into();
        oauth.api_key = Some("OLD-ACCESS".into());
        oauth.auth = RouteAuth::Bearer;
        oauth.oauth_bearer = true;
        snap.routes.insert("kimi-code".into(), oauth.clone());
        // 非 oauth 路由(同 provider)不受影响。
        let mut api_key_route = oauth.clone();
        api_key_route.auth = RouteAuth::Bearer;
        api_key_route.oauth_bearer = false;
        snap.routes.insert("codex".into(), api_key_route);
        let mut anth = oauth.clone();
        anth.protocol = Some(Protocol::Anthropic);
        snap.catalog.insert(
            "p_aaaa0001:kimi-for-coding".into(),
            CatalogEntry {
                provider_id: "p_aaaa0001".into(),
                model_id: "kimi-for-coding".into(),
                routes: [(Protocol::Anthropic, anth), (Protocol::OpenAiChat, oauth)]
                    .into_iter()
                    .collect(),
                ..CatalogEntry::default()
            },
        );
        st.swap_snapshot(snap);

        st.replace_route_bearer(
            "p_aaaa0001",
            "p_aaaa0001:kimi-for-coding",
            "OLD-ACCESS",
            "NEW-ACCESS",
            Some("acct-new"),
        );
        let held = st.snapshot();
        let bound = held.routes.get("kimi-code").unwrap();
        assert_eq!(bound.api_key.as_deref(), Some("NEW-ACCESS"));
        assert_eq!(bound.auth, RouteAuth::Bearer);
        assert!(bound.oauth_bearer);
        // 2026-10-28:账号身份与 bearer **同一次** CAS 换入(不得留旧身份)。
        assert_eq!(bound.account_id.as_deref(), Some("acct-new"));
        // api_key 路由 untouched(同 provider / route_id 但非 oauth)。
        assert_eq!(
            held.routes.get("codex").unwrap().api_key.as_deref(),
            Some("OLD-ACCESS")
        );
        let row = held.catalog.get("p_aaaa0001:kimi-for-coding").unwrap();
        for proto in [Protocol::Anthropic, Protocol::OpenAiChat] {
            let slice = row.routes.get(&proto).unwrap();
            assert_eq!(slice.api_key.as_deref(), Some("NEW-ACCESS"));
            assert!(slice.oauth_bearer);
            assert_eq!(
                slice.account_id.as_deref(),
                Some("acct-new"),
                "目录切片同样换账号身份: {proto:?}"
            );
        }

        // 清 bearer → Passthrough(防陈旧 token 反复 401);routes/catalog 同步。
        st.clear_route_bearer("p_aaaa0001", "p_aaaa0001:kimi-for-coding", "NEW-ACCESS");
        let held = st.snapshot();
        let bound = held.routes.get("kimi-code").unwrap();
        assert!(bound.api_key.is_none(), "cleared bearer 必须移除");
        assert_eq!(bound.auth, RouteAuth::Passthrough);
        assert!(!bound.oauth_bearer, "清 bearer 后不再可重放");
        // 2026-10-28(第七轮 review):清 bearer 必须**同时清账号身份** ——
        // 否则留下「无凭据但残留身份」的状态(`chatgpt-account-id` 与 access
        // token 同源;清一半会让后续装配/诊断看到幽灵身份)。
        assert!(
            bound.account_id.is_none(),
            "清 bearer 必须同时清账号身份: {:?}",
            bound.account_id
        );
        let row = held.catalog.get("p_aaaa0001:kimi-for-coding").unwrap();
        assert!(row
            .routes
            .get(&Protocol::OpenAiChat)
            .unwrap()
            .api_key
            .is_none());
        assert_eq!(
            row.routes.get(&Protocol::Anthropic).unwrap().auth,
            RouteAuth::Passthrough
        );
        for proto in [Protocol::Anthropic, Protocol::OpenAiChat] {
            assert!(
                row.routes.get(&proto).unwrap().account_id.is_none(),
                "目录切片同样清账号身份: {proto:?}"
            );
        }
        // 不匹配的 provider/route_id 是 no-op。
        st.replace_route_bearer("p_ghost", "p_ghost:none", "ANY", "X", None);
        assert_eq!(st.route_for("kimi-code").unwrap().api_key.as_deref(), None);
    }

    #[test]
    fn oauth_provider_refresh_updates_and_clears_all_models_sharing_the_credential() {
        let state = GatewayState::new(Tokenizer::new([1u8; 32], vec![]));
        let bound = EntryRoute {
            provider_id: "provider-a".into(),
            route_id: "provider-a:model-a".into(),
            oauth_preset_id: Some("subscription".into()),
            account_id: Some("account-a".into()),
            api_key: Some("stale".into()),
            auth: RouteAuth::Bearer,
            oauth_bearer: true,
            ..EntryRoute::default()
        };
        let sibling = EntryRoute {
            route_id: "provider-a:model-b".into(),
            ..bound.clone()
        };
        let unaffected = [
            EntryRoute {
                provider_id: "provider-b".into(),
                ..sibling.clone()
            },
            EntryRoute {
                oauth_preset_id: Some("different-subscription".into()),
                ..sibling.clone()
            },
            EntryRoute {
                oauth_preset_id: None,
                ..sibling.clone()
            },
            EntryRoute {
                account_id: Some("account-b".into()),
                ..sibling.clone()
            },
            EntryRoute {
                api_key: Some("other-token".into()),
                ..sibling.clone()
            },
            EntryRoute {
                oauth_bearer: false,
                ..sibling.clone()
            },
            EntryRoute {
                auth: RouteAuth::XApiKey,
                ..sibling.clone()
            },
            EntryRoute {
                upstream_flavor: Some(UpstreamFlavor::ChatgptResponses),
                ..sibling.clone()
            },
        ];
        let row = |route| CatalogEntry {
            routes: [(Protocol::OpenAiChat, route)].into(),
            ..CatalogEntry::default()
        };
        let mut snapshot = RouteSnapshot::default();
        snapshot.routes.insert("codex".into(), bound.clone());
        snapshot.routes.insert("opencode".into(), sibling.clone());
        snapshot.catalog.insert("sibling".into(), row(sibling));
        for (index, route) in unaffected.iter().enumerate() {
            snapshot
                .catalog
                .insert(index.to_string(), row(route.clone()));
        }
        state.swap_snapshot(snapshot);
        let select = |snapshot: &RouteSnapshot| snapshot.routes.get("codex").cloned();
        let assert_isolated = |snapshot: &RouteSnapshot| {
            for (index, expected) in unaffected.iter().enumerate() {
                let route = &snapshot.catalog[&index.to_string()].routes[&Protocol::OpenAiChat];
                assert!(route.same_credential(expected), "独立凭据 {index} 被修改");
                assert_eq!(route.oauth_bearer, expected.oauth_bearer);
                assert_eq!(route.auth, expected.auth);
            }
        };

        assert!(state.approve_oauth_replay(
            select,
            "stale",
            Some("account-a"),
            &RefreshedBearer {
                token: "rotated".into(),
                account_id: Some("account-a".into()),
            },
            None,
        ));
        let current = state.snapshot();
        assert_eq!(
            current.routes["opencode"].api_key.as_deref(),
            Some("rotated")
        );
        assert_eq!(
            current.catalog["sibling"].routes[&Protocol::OpenAiChat]
                .api_key
                .as_deref(),
            Some("rotated")
        );
        assert_isolated(&current);

        // 后到的旧凭据拒绝不应摘掉刚轮换的新凭据。
        state.clear_current_oauth_bearer(select, &bound, None);
        assert_eq!(
            state.snapshot().routes["opencode"].api_key.as_deref(),
            Some("rotated")
        );

        state.clear_current_oauth_bearer(select, &current.routes["codex"], None);
        let cleared = state.snapshot();
        for route in [
            &cleared.routes["codex"],
            &cleared.routes["opencode"],
            &cleared.catalog["sibling"].routes[&Protocol::OpenAiChat],
        ] {
            assert!(route.api_key.is_none());
            assert!(route.account_id.is_none());
            assert!(!route.oauth_bearer);
            assert_eq!(route.auth, RouteAuth::Passthrough);
        }
        assert_isolated(&cleared);
    }

    /// RouteAuthHook 注入 / 取回:force_refresh 拿新 bearer,mark_expired 可调用。
    #[tokio::test]
    async fn auth_hook_can_be_installed_and_used() {
        let st = GatewayState::new(Tokenizer::new([1u8; 32], vec![]));
        assert!(st.auth_hook().is_none());

        struct Hook {
            refreshed: std::sync::Mutex<Vec<String>>,
            expired: std::sync::Mutex<Vec<String>>,
        }
        impl RouteAuthHook for Hook {
            fn force_refresh_for_scope<'a>(
                &'a self,
                route: &'a EntryRoute,
                _rejected_token: &'a str,
                _scope: crate::net::proxy::ProxyScope,
                _authority: crate::net::proxy::SendGate,
            ) -> BoxFuture<'a, Result<RefreshedBearer, String>> {
                self.refreshed
                    .lock()
                    .unwrap()
                    .push(route.provider_id.clone());
                Box::pin(async {
                    Ok(RefreshedBearer {
                        token: "NEW-TOKEN".to_string(),
                        account_id: None,
                    })
                })
            }
            fn mark_expired<'a>(
                &'a self,
                route: &'a EntryRoute,
                _rejected_token: &'a str,
            ) -> BoxFuture<'a, ()> {
                self.expired.lock().unwrap().push(route.provider_id.clone());
                Box::pin(async {})
            }
        }
        let hook = Arc::new(Hook {
            refreshed: std::sync::Mutex::new(Vec::new()),
            expired: std::sync::Mutex::new(Vec::new()),
        });
        st.set_auth_hook(hook.clone());
        let installed = st.auth_hook().expect("hook installed");
        assert_eq!(
            installed
                .force_refresh_for_scope(
                    &EntryRoute {
                        provider_id: "p_aaaa0001".into(),
                        ..EntryRoute::default()
                    },
                    "OLD-TOKEN",
                    crate::net::proxy::ProxyScope::Gateway,
                    Arc::new(|send| {
                        send();
                        true
                    }),
                )
                .await
                .unwrap(),
            RefreshedBearer {
                token: "NEW-TOKEN".to_string(),
                account_id: None,
            }
        );
        installed
            .mark_expired(
                &EntryRoute {
                    provider_id: "p_aaaa0001".into(),
                    ..EntryRoute::default()
                },
                "NEW-TOKEN",
            )
            .await;
        assert_eq!(hook.refreshed.lock().unwrap().as_slice(), ["p_aaaa0001"]);
        assert_eq!(hook.expired.lock().unwrap().as_slice(), ["p_aaaa0001"]);
    }

    /// 2026-10-28(第九轮 review I-1):`RefreshedBearer` 携带 access token 与
    /// ChatGPT 账号身份 —— Debug 必须**手写 redacted**(与
    /// `provider_auth::ResolvedBearer` 同款),任何 `{:?}`(误日志 / panic
    /// 携带 / `dbg!`)都不得含本体。
    #[test]
    fn refreshed_bearer_debug_is_redacted() {
        let bearer = RefreshedBearer {
            token: "SECRET-ACCESS-TOKEN".to_string(),
            account_id: Some("SECRET-ACCOUNT-ID".to_string()),
        };
        let dbg = format!("{bearer:?}");
        assert!(
            !dbg.contains("SECRET-ACCESS-TOKEN"),
            "Debug 不得含 token: {dbg}"
        );
        assert!(
            !dbg.contains("SECRET-ACCOUNT-ID"),
            "Debug 不得含 account_id: {dbg}"
        );
        assert!(dbg.contains("<redacted>"), "必须显式标注已脱敏: {dbg}");
        // 无账号身份(非 ChatGPT provider)时同样不泄露 token。
        let plain = RefreshedBearer {
            token: "SECRET-ACCESS-TOKEN".to_string(),
            account_id: None,
        };
        assert!(!format!("{plain:?}").contains("SECRET-ACCESS-TOKEN"));
    }

    // ── Task 3(2026-11-23):consumer grant 同源快照与撤销 ────────────────

    use crate::gateway::consumer_capability::{
        new_scope_id, ConsumerGrant, ConsumerKind, ConsumerRouteIdentity,
    };
    use crate::process::identity::ProcessIdentity;

    fn consumer_grant(scope_id: &str, revision: u64) -> ConsumerGrant {
        ConsumerGrant {
            scope_id: scope_id.to_string(),
            endpoint: "127.0.0.1:18100".parse().unwrap(),
            process: ProcessIdentity {
                pid: 4242,
                started_at: 777,
            },
            route: ConsumerRouteIdentity {
                provider_id: "p0_fixture".into(),
                model_id: "qualification-model".into(),
                protocol: Protocol::OpenAiResponses,
                alias: "qualification-fixture".into(),
            },
            kind: ConsumerKind::CodexSidecar,
            expires_at: u64::MAX,
            revision,
        }
    }

    /// swap 在同一写锁内递增 revision 并清除旧 consumer;token 命名空间
    /// (agent 占位 token)与 consumer 命名空间互不回落。
    #[test]
    fn swap_snapshot_bumps_revision_and_clears_consumers() {
        let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
        assert_eq!(st.snapshot().revision, 0);
        let mut snap = RouteSnapshot::default();
        snap.tokens
            .insert("kayagw_kimi-code_x1".to_string(), "kimi-code".to_string());
        st.swap_snapshot(snap);
        assert_eq!(st.snapshot().revision, 1);
        // consumer 命名空间:key 是 token 的 SHA-256,值里绝无 token 本体。
        st.install_consumer_for_test("kayap0_aaaa", consumer_grant("scope-a", 0));
        let held = st.snapshot();
        assert_eq!(held.revision, 2);
        assert_eq!(held.consumers.len(), 1);
        let key = crate::gateway::consumer_capability::consumer_token_key("kayap0_aaaa");
        assert_eq!(key.len(), 64);
        assert!(held.consumers.contains_key(&key));
        assert!(
            !format!("{held:?}").contains("kayap0_aaaa"),
            "快照 Debug 只能看到 token hash,绝不含 token 本体"
        );
        // 普通 token 不因 consumer 存在而改变行为,也不回落到 consumer。
        assert_eq!(
            st.lookup_agent("kayagw_kimi-code_x1").as_deref(),
            Some("kimi-code")
        );
        assert!(st.resolve_token("kayap0_aaaa").is_none());
        // 生产替换:revision 递增、consumers 清空(不携带旧 grant)。
        st.swap_snapshot(RouteSnapshot::default());
        let held = st.snapshot();
        assert_eq!(held.revision, 3);
        assert!(held.consumers.is_empty());
    }

    /// 纯外部访问开关 / 重复 List 触发的**无变化重推**必须保留在途 consumer
    /// 授权:装配期随机指纹(`session_fallback`)每次重新铸,不构成路由身份
    /// 变化。壳层 `publish_snapshot` 走的整代替换接缝会把这类重推当成真实
    /// 变更,递增 revision 并清空 consumers —— 关闭外部访问会打断正在进行的
    /// 内置 Chat 回合。
    #[test]
    fn unchanged_repush_must_not_revoke_consumer_grants() {
        let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
        let mut snap = RouteSnapshot::default();
        snap.routes.insert(
            "kimi-code".to_string(),
            EntryRoute {
                session_fallback: Some("fallback-a".to_string()),
                ..route("m1", "p_aaaa0001:m1", "kimi-code", Protocol::OpenAiChat)
            },
        );
        st.swap_snapshot(snap.clone());
        st.install_consumer_for_test("kayap0_live", consumer_grant("scope-live", 0));
        let before = st.snapshot();
        assert_eq!(before.consumers.len(), 1);

        // 重新装配:路由身份逐字相同,仅装配期随机指纹重新铸。
        let mut reassembled = snap.clone();
        reassembled
            .routes
            .get_mut("kimi-code")
            .expect("route")
            .session_fallback = Some("fallback-b".to_string());
        assert!(
            !st.swap_snapshot_reconciled_if_changed(reassembled, |_, _| {}),
            "无变化重推不得整代替换"
        );

        let held = st.snapshot();
        assert_eq!(
            held.revision, before.revision,
            "无变化重推不得递增 revision"
        );
        assert_eq!(
            held.consumers.len(),
            1,
            "无变化重推不得撤销在途 consumer 授权"
        );

        // 真实路由变化仍必须整代替换并撤销在途授权。
        let mut changed = snap.clone();
        changed.routes.get_mut("kimi-code").expect("route").base_url =
            "https://changed.example".to_string();
        assert!(
            st.swap_snapshot_reconciled_if_changed(changed, |_, _| {}),
            "真实路由变化必须整代替换"
        );
        let held = st.snapshot();
        assert!(held.revision > before.revision);
        assert!(
            held.consumers.is_empty(),
            "真实路由变化必须撤销在途 consumer 授权"
        );
    }

    /// 安装 seam 重写入 grant 的 revision;第二次安装使第一次的 grant
    /// 漂移失效(revision 与当前快照不一致),撤销 seam 删除指定 key。
    #[test]
    fn install_and_revoke_consumer_seams_track_revision() {
        let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
        st.swap_snapshot(RouteSnapshot::default());
        st.install_consumer_for_test("kayap0_first", consumer_grant("scope-first", 0));
        let first_key = crate::gateway::consumer_capability::consumer_token_key("kayap0_first");
        let first_revision = st.snapshot().revision;
        assert_eq!(st.snapshot().consumers[&first_key].revision, first_revision);
        // 安装第二个 consumer:revision 再递增;第一个 grant 的 revision
        // 保持旧值(漂移),第二个被重写到当前 revision。
        st.install_consumer_for_test("kayap0_second", consumer_grant("scope-second", 0));
        let held = st.snapshot();
        assert_eq!(held.consumers.len(), 2);
        let second_key = crate::gateway::consumer_capability::consumer_token_key("kayap0_second");
        assert_eq!(held.consumers[&second_key].revision, held.revision);
        assert_ne!(held.consumers[&first_key].revision, held.revision);
        assert_eq!(
            st.renew_consumer(&first_key, 600),
            Err(ConsumerInstallError::RevisionDrift)
        );
        // 撤销:删除指定 key 并递增 revision,其余 grant 随之漂移失效。
        st.revoke_consumer_for_test("kayap0_second");
        let held = st.snapshot();
        assert!(!held.consumers.contains_key(&second_key));
        assert!(held.consumers.contains_key(&first_key));
        assert_ne!(held.consumers[&first_key].revision, held.revision);
        assert_ne!(new_scope_id(), new_scope_id(), "scope id 必须随机");
    }

    #[test]
    fn supervisor_context_proof_requires_exact_catalog_model_and_endpoint() {
        let mut req = ConsumerGrantRequest {
            kind: ConsumerKind::CodexSupervisor,
            endpoint: "127.0.0.1:18100".parse().unwrap(),
            process: ProcessIdentity {
                pid: 1001,
                started_at: 55,
            },
            route: route(
                "deepseek-v4-flash",
                "p:deepseek-v4-flash",
                "deepseek",
                Protocol::OpenAiResponses,
            ),
            expected_revision: 0,
            ttl_secs: 60,
        };
        req.route.adapter = Some(AdapterKind::ResponsesToChat);
        req.route.base_url = "https://api.deepseek.com/v1".into();
        let proof = SupervisorContextProof::from_catalog(&req, "deepseek").unwrap();
        assert!(proof.context_upper() >= 1024);
        req.route.model = "unknown-model".into();
        assert!(SupervisorContextProof::from_catalog(&req, "deepseek").is_err());
        req.route.model = "deepseek-v4-flash".into();
        req.route.base_url = "https://different.invalid/v1".into();
        assert!(SupervisorContextProof::from_catalog(&req, "deepseek").is_err());
    }

    #[test]
    fn supervisor_requires_production_budget_and_nonzero_context_bound() {
        use crate::gateway::supervisor_budget::{SupervisorBudget, SupervisorBudgetLimits};
        let state = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
        let request = ConsumerGrantRequest {
            kind: ConsumerKind::CodexSupervisor,
            endpoint: "127.0.0.1:18100".parse().unwrap(),
            process: ProcessIdentity {
                pid: 1001,
                started_at: 55,
            },
            route: route("m", "p:m", "slug-m", Protocol::OpenAiResponses),
            expected_revision: state.snapshot_revision(),
            ttl_secs: 60,
        };
        assert!(state.install_consumer(request.clone()).is_err());
        let budget = SupervisorBudget::new(SupervisorBudgetLimits {
            max_tokens: 1000,
            max_nanousd: 1000,
            max_input_per_attempt: 100,
            max_output_per_attempt: 8,
            input_nanousd_per_token: 1,
            output_nanousd_per_token: 1,
        })
        .unwrap();
        assert!(state
            .install_supervisor_with_token(
                issue_production_token(),
                request.clone(),
                budget.clone(),
                0
            )
            .is_err());
        let grant = state
            .install_supervisor_with_token(issue_production_token(), request, budget, 100)
            .unwrap();
        assert_eq!(
            state.snapshot().consumers[&grant.token_key].kind,
            ConsumerKind::CodexSupervisor
        );
    }

    fn install_codex_renewal_grant(st: &GatewayState) -> IssuedConsumerGrant {
        st.install_consumer(ConsumerGrantRequest {
            kind: ConsumerKind::CodexMainChat,
            endpoint: "127.0.0.1:18100".parse().unwrap(),
            process: ProcessIdentity {
                pid: 1001,
                started_at: 55,
            },
            route: route("m", "p_aaaa0001:m", "slug-m", Protocol::OpenAiResponses),
            expected_revision: st.snapshot_revision(),
            ttl_secs: 60,
        })
        .unwrap()
    }

    #[test]
    fn renew_consumer_extends_expiry_and_preserves_process_scope() {
        use crate::gateway::consumer_capability::{verify, AcceptedConnection, ConsumerRejection};

        let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
        let issued = install_codex_renewal_grant(&st);
        let original = st.snapshot();
        let original_grant = &original.consumers[&issued.token_key];
        let renewed_expiry = st.renew_consumer(&issued.token_key, 600).unwrap();
        assert!(renewed_expiry > issued.expires_at);
        assert_eq!(st.renew_consumer(&issued.token_key, 1), Ok(renewed_expiry));
        for ttl_secs in [0, MAX_CONSUMER_TTL_SECS + 1] {
            assert_eq!(
                st.renew_consumer(&issued.token_key, ttl_secs),
                Err(ConsumerInstallError::InvalidTtl)
            );
        }

        let current = st.snapshot();
        let grant = &current.consumers[&issued.token_key];
        assert_eq!(grant.expires_at, renewed_expiry);
        assert_eq!(original_grant.expires_at, issued.expires_at);
        assert_eq!(current.revision, issued.revision);
        assert_eq!(grant.scope_id, issued.scope_id);
        assert_eq!(grant.kind, ConsumerKind::CodexMainChat);
        assert_eq!(grant.route, original_grant.route);
        let connection = Some(AcceptedConnection {
            local: original_grant.endpoint,
            peer: "127.0.0.1:18101".parse().unwrap(),
        });
        let scope_route = current.consumer_routes.get(&issued.scope_id);
        let process = original_grant.process;
        assert_eq!(
            verify(
                grant,
                scope_route,
                current.revision,
                connection,
                Ok(process),
                issued.expires_at
            ),
            Ok(())
        );
        let reused_pid = ProcessIdentity {
            started_at: 56,
            ..process
        };
        assert_eq!(
            verify(
                grant,
                scope_route,
                current.revision,
                connection,
                Ok(reused_pid),
                issued.expires_at
            ),
            Err(ConsumerRejection::Denied)
        );
    }

    #[test]
    fn renew_consumer_rejects_expired_grant() {
        let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
        let issued = install_codex_renewal_grant(&st);
        let key = &issued.token_key;
        Arc::make_mut(&mut st.inner.snapshot.write())
            .consumers
            .get_mut(key)
            .unwrap()
            .expires_at = 0;

        assert_eq!(
            st.renew_consumer(key, 600),
            Err(ConsumerInstallError::RevisionDrift)
        );
        assert_eq!(st.snapshot().consumers[key].expires_at, 0);
    }

    /// Task 4 reviewer 回归:安装/撤销 seam 必须先持有写锁再复制快照。
    /// 旧形态(先 `self.snapshot()` 读克隆、后取写锁)在两锁之间插入的
    /// swap 会覆盖安装结果(revision 回退、已撤销 grant 复活)。这里用
    /// 并发 swap 交错驱动:无论线程如何交错,任何一次 seam 发布都不得
    /// 回退 revision、不得复活已删除的 grant。
    #[test]
    fn consumer_seams_never_regess_revision_or_resurrect_grants() {
        let st = std::sync::Arc::new(GatewayState::new(Tokenizer::new([9u8; 32], vec![])));
        st.swap_snapshot(RouteSnapshot::default());
        let revoked_key = crate::gateway::consumer_capability::consumer_token_key("kayap0_dead");
        let live_key = crate::gateway::consumer_capability::consumer_token_key("kayap0_live");
        // 先装后撤一个 grant;随后并发跑安装/撤销/生产替换,主线程校验
        // 每一观察点的 invariants。
        st.install_consumer_for_test("kayap0_dead", consumer_grant("scope-dead", 0));
        st.revoke_consumer_for_test("kayap0_dead");
        let mut movers = Vec::new();
        for _ in 0..4 {
            let st = st.clone();
            movers.push(std::thread::spawn(move || {
                for round in 0..50 {
                    st.install_consumer_for_test("kayap0_live", consumer_grant("scope-live", 0));
                    st.revoke_consumer_for_test("kayap0_live");
                    // 生产替换语义:清除全部 consumer 并递增 revision。
                    let mut snap = (*st.snapshot()).clone();
                    snap.tokens.clear();
                    st.swap_snapshot(snap);
                    let _ = round;
                }
            }));
        }
        let mut last_revision = st.snapshot().revision;
        let mut last_consumer_keys = std::collections::BTreeSet::new();
        for key in st.snapshot().consumers.keys() {
            last_consumer_keys.insert(key.clone());
        }
        for _ in 0..200 {
            let held = st.snapshot();
            // invariant 1: revision 单调不回退。
            assert!(
                held.revision >= last_revision,
                "revision must never regress: {last_revision} -> {}",
                held.revision
            );
            let keys: std::collections::BTreeSet<_> = held.consumers.keys().cloned().collect();
            if held.revision == last_revision {
                // invariant 1b: 同一 revision 号被两次发布且内容不同 = ABA
                // (旧 read-then-write 形态下,丢失的 swap 会用相同 revision
                // 重新发布带旧 consumer 的快照)。正确实现里 revision 不变
                // 即无发布,consumer 集合必须逐字相同。
                assert_eq!(
                    keys, last_consumer_keys,
                    "same revision republished with different consumers (lost update)"
                );
            }
            last_revision = held.revision;
            last_consumer_keys = keys;
            // invariant 2: 已撤销的 grant 绝不复活。
            assert!(
                !held.consumers.contains_key(&revoked_key),
                "revoked grant must never resurrect"
            );
            // invariant 3: 活 grant 的 revision 只能等于当前 revision(安装
            // seam 在同一临界区内重写),绝不允许把旧 revision 的 grant 当
            // 现值发布。
            if let Some(grant) = held.consumers.get(&live_key) {
                assert_eq!(
                    grant.revision, held.revision,
                    "installed grant revision must equal the publishing snapshot revision"
                );
            }
            std::thread::yield_now();
        }
        for mover in movers {
            mover.join().expect("mover thread");
        }
    }

    /// OAuth bearer 的 401 CAS 更新不改变路由身份:revision 与 consumers
    /// 原样保留(它不是快照替换,不得使活 grant 失效)。
    #[test]
    fn oauth_bearer_cas_preserves_consumers_and_revision() {
        let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
        let mut snap = RouteSnapshot::default();
        let mut oauth = route(
            "kimi-for-coding",
            "p_aaaa0001:kimi-for-coding",
            "kimi",
            Protocol::OpenAiChat,
        );
        oauth.provider_id = "p_aaaa0001".into();
        oauth.api_key = Some("OLD-ACCESS".into());
        oauth.auth = RouteAuth::Bearer;
        oauth.oauth_bearer = true;
        snap.routes.insert("kimi-code".into(), oauth);
        st.swap_snapshot(snap);
        st.install_consumer_for_test("kayap0_oauth", consumer_grant("scope-oauth", 0));
        let revision = st.snapshot().revision;
        st.replace_route_bearer(
            "p_aaaa0001",
            "p_aaaa0001:kimi-for-coding",
            "OLD-ACCESS",
            "NEW-ACCESS",
            None,
        );
        let held = st.snapshot();
        assert_eq!(held.revision, revision, "CAS 不递增 revision");
        assert_eq!(held.consumers.len(), 1, "CAS 保留 consumer grant");
    }

    // ── P1a Task 1:生产多 consumer 签发 / 隔离路由 / 撤销 / CAS 同步 ─────

    #[test]
    fn multi_consumer_install_and_single_revoke_preserve_sibling_and_swap_clears_all() {
        use crate::gateway::consumer_capability::{
            ConsumerGrantRequest, ConsumerInstallError, PROD_CAPABILITY_PREFIX,
        };

        let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
        let mut initial = RouteSnapshot::default();
        initial
            .tokens
            .insert("kayagw_codex_ext".to_string(), "codex".to_string());
        initial.routes.insert(
            "codex".to_string(),
            route(
                "ext-model",
                "p_ext:ext-model",
                "ext",
                Protocol::OpenAiResponses,
            ),
        );
        st.swap_snapshot(initial);
        let base_rev = st.snapshot_revision();
        assert_eq!(base_rev, 1);

        let ep: std::net::SocketAddr = "127.0.0.1:18100".parse().unwrap();
        let grant_a = st
            .install_consumer(ConsumerGrantRequest {
                kind: ConsumerKind::CodexMainChat,
                endpoint: ep,
                process: ProcessIdentity {
                    pid: 1001,
                    started_at: 55,
                },
                route: route(
                    "deepseek-v4.1-flash",
                    "p_aaaa0001:deepseek-v4.1-flash",
                    "deepseek-v4-1-flash",
                    Protocol::OpenAiResponses,
                ),
                expected_revision: base_rev,
                ttl_secs: 300,
            })
            .expect("install consumer A must succeed");
        let grant_b = st
            .install_consumer(ConsumerGrantRequest {
                kind: ConsumerKind::NativeKayaChat,
                endpoint: ep,
                process: ProcessIdentity {
                    pid: 1002,
                    started_at: 66,
                },
                route: route(
                    "deepseek-chat",
                    "p_aaaa0001:deepseek-chat",
                    "deepseek-chat",
                    Protocol::OpenAiChat,
                ),
                expected_revision: base_rev,
                ttl_secs: 600,
            })
            .expect("install consumer B on same revision must succeed");

        // 多 consumer 共存:不递增 revision,token 使用 kayacp_ 生产前缀且 Debug 脱敏。
        assert_eq!(grant_a.revision, base_rev);
        assert_eq!(grant_b.revision, base_rev);
        assert_eq!(st.snapshot_revision(), base_rev);
        assert!(grant_a.token.as_str().starts_with(PROD_CAPABILITY_PREFIX));
        assert!(grant_b.token.as_str().starts_with(PROD_CAPABILITY_PREFIX));
        assert_ne!(grant_a.token_key, grant_b.token_key);
        assert_ne!(grant_a.scope_id, grant_b.scope_id);
        let grant_a_dbg = format!("{grant_a:?}");
        assert!(
            !grant_a_dbg.contains(grant_a.token.as_str()),
            "IssuedConsumerGrant Debug 不得含 token: {grant_a_dbg}"
        );
        assert!(grant_a_dbg.contains("<redacted>"));

        // 路由物理隔离:只进 consumer_routes,绝不污染外部 CLI 的 routes / tokens。
        let snap = st.snapshot();
        assert_eq!(snap.consumers.len(), 2);
        assert_eq!(snap.consumer_routes.len(), 2);
        assert!(snap.consumers.contains_key(&grant_a.token_key));
        assert!(snap.consumers.contains_key(&grant_b.token_key));
        assert!(snap.consumer_routes.contains_key(&grant_a.scope_id));
        assert!(snap.consumer_routes.contains_key(&grant_b.scope_id));
        assert!(!snap.routes.contains_key(&grant_a.scope_id));
        assert!(!snap.routes.contains_key(&grant_b.scope_id));
        assert_eq!(snap.routes.len(), 1);
        assert!(snap.routes.contains_key("codex"));

        // 撤销 A 不递增 revision,B 原样存活。
        assert!(st.revoke_consumer(&grant_a.token_key));
        assert!(!st.revoke_consumer(&grant_a.token_key));
        assert_eq!(
            st.renew_consumer(&grant_a.token_key, 600),
            Err(ConsumerInstallError::RevisionDrift)
        );
        let snap = st.snapshot();
        assert_eq!(snap.revision, base_rev);
        assert!(!snap.consumers.contains_key(&grant_a.token_key));
        assert!(!snap.consumer_routes.contains_key(&grant_a.scope_id));
        assert!(snap.consumers.contains_key(&grant_b.token_key));
        assert!(snap.consumer_routes.contains_key(&grant_b.scope_id));
        assert_eq!(snap.consumers[&grant_b.token_key].revision, base_rev);

        // swap_snapshot 递增 revision 并原子清空全部 consumers 与 consumer_routes。
        st.swap_snapshot(RouteSnapshot::default());
        assert_eq!(
            st.renew_consumer(&grant_b.token_key, 600),
            Err(ConsumerInstallError::RevisionDrift)
        );
        let snap = st.snapshot();
        assert_eq!(snap.revision, base_rev + 1);
        assert!(snap.consumers.is_empty());
        assert!(snap.consumer_routes.is_empty());

        // 陈旧 expected_revision 签发必须 fail-closed 返回 RevisionDrift。
        let stale = st.install_consumer(ConsumerGrantRequest {
            kind: ConsumerKind::CodexMainChat,
            endpoint: ep,
            process: ProcessIdentity {
                pid: 1003,
                started_at: 77,
            },
            route: route(
                "deepseek-v4.1-flash",
                "p_aaaa0001:deepseek-v4.1-flash",
                "deepseek-v4-1-flash",
                Protocol::OpenAiResponses,
            ),
            expected_revision: base_rev,
            ttl_secs: 300,
        });
        assert_eq!(stale.unwrap_err(), ConsumerInstallError::RevisionDrift);
        assert!(st.snapshot().consumers.is_empty());
        assert!(st.snapshot().consumer_routes.is_empty());
    }

    #[test]
    fn install_consumer_rejects_chatgpt_flavor_and_zero_ttl_and_non_loopback() {
        use crate::gateway::consumer_capability::{
            ConsumerGrantRequest, ConsumerInstallError, MAX_CONSUMER_TTL_SECS,
        };

        let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
        st.swap_snapshot(RouteSnapshot::default());
        let rev = st.snapshot_revision();
        let valid_ep: std::net::SocketAddr = "127.0.0.1:18100".parse().unwrap();
        let proc_id = ProcessIdentity {
            pid: 2001,
            started_at: 88,
        };
        let valid_route = route(
            "deepseek-v4.1-flash",
            "p_aaaa0001:deepseek-v4.1-flash",
            "deepseek-v4-1-flash",
            Protocol::OpenAiResponses,
        );

        // ChatGPT 订阅明确拒绝。
        let mut chatgpt_route = valid_route.clone();
        chatgpt_route.upstream_flavor = Some(UpstreamFlavor::ChatgptResponses);
        assert_eq!(
            st.install_consumer(ConsumerGrantRequest {
                kind: ConsumerKind::CodexMainChat,
                endpoint: valid_ep,
                process: proc_id,
                route: chatgpt_route,
                expected_revision: rev,
                ttl_secs: 300,
            })
            .unwrap_err(),
            ConsumerInstallError::ChatgptNotAllowed
        );

        // TTL 为 0 或超过上限 900s 拒绝。
        for bad_ttl in [0, MAX_CONSUMER_TTL_SECS + 1] {
            assert_eq!(
                st.install_consumer(ConsumerGrantRequest {
                    kind: ConsumerKind::CodexMainChat,
                    endpoint: valid_ep,
                    process: proc_id,
                    route: valid_route.clone(),
                    expected_revision: rev,
                    ttl_secs: bad_ttl,
                })
                .unwrap_err(),
                ConsumerInstallError::InvalidTtl
            );
        }

        // 非 127.0.0.1 或端口 0 拒绝。
        for bad_ep in [
            "127.0.0.1:0",
            "0.0.0.0:18100",
            "192.168.1.10:18100",
            "[::1]:18100",
        ] {
            assert_eq!(
                st.install_consumer(ConsumerGrantRequest {
                    kind: ConsumerKind::CodexMainChat,
                    endpoint: bad_ep.parse().unwrap(),
                    process: proc_id,
                    route: valid_route.clone(),
                    expected_revision: rev,
                    ttl_secs: 300,
                })
                .unwrap_err(),
                ConsumerInstallError::InvalidEndpoint,
                "bad endpoint must be rejected: {bad_ep}"
            );
        }

        // 缺少精确协议拒绝。
        let mut no_proto = valid_route;
        no_proto.protocol = None;
        assert_eq!(
            st.install_consumer(ConsumerGrantRequest {
                kind: ConsumerKind::CodexMainChat,
                endpoint: valid_ep,
                process: proc_id,
                route: no_proto,
                expected_revision: rev,
                ttl_secs: 300,
            })
            .unwrap_err(),
            ConsumerInstallError::MissingProtocol
        );

        assert_eq!(st.snapshot_revision(), rev);
        assert!(st.snapshot().consumers.is_empty());
        assert!(st.snapshot().consumer_routes.is_empty());
    }

    #[test]
    fn oauth_cas_refresh_updates_consumer_routes_without_clearing_consumers() {
        use crate::gateway::consumer_capability::ConsumerGrantRequest;

        let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
        let mut oauth = route(
            "kimi-for-coding",
            "p_aaaa0001:kimi-for-coding",
            "kimi",
            Protocol::OpenAiChat,
        );
        oauth.provider_id = "p_aaaa0001".into();
        oauth.api_key = Some("OLD-ACCESS".into());
        oauth.auth = RouteAuth::Bearer;
        oauth.oauth_bearer = true;
        oauth.oauth_preset_id = Some("kimi-code-plan-cn".into());

        let mut snap = RouteSnapshot::default();
        snap.routes.insert("kimi-code".into(), oauth.clone());
        snap.catalog.insert(
            oauth.route_id.clone(),
            CatalogEntry {
                routes: [(Protocol::OpenAiChat, oauth.clone())].into(),
                ..CatalogEntry::default()
            },
        );
        st.swap_snapshot(snap);
        let rev = st.snapshot_revision();

        let grant = st
            .install_consumer(ConsumerGrantRequest {
                kind: ConsumerKind::NativeKayaChat,
                endpoint: "127.0.0.1:18100".parse().unwrap(),
                process: ProcessIdentity {
                    pid: 3001,
                    started_at: 99,
                },
                route: oauth,
                expected_revision: rev,
                ttl_secs: 300,
            })
            .expect("install oauth consumer must succeed");

        let select =
            |snapshot: &RouteSnapshot| snapshot.consumer_routes.get(&grant.scope_id).cloned();
        let refreshed = RefreshedBearer {
            token: "NEW-ACCESS".into(),
            account_id: None,
        };

        // 拒绝陈旧凭据发起的重放。
        assert!(!st.approve_oauth_replay(select, "STALE-ACCESS", None, &refreshed, None));
        assert_eq!(
            st.snapshot().consumer_routes[&grant.scope_id]
                .api_key
                .as_deref(),
            Some("OLD-ACCESS")
        );

        // 匹配 CAS 同步刷新 consumer_routes,保留 consumers 与 revision。
        assert!(st.approve_oauth_replay(select, "OLD-ACCESS", None, &refreshed, None));
        let held = st.snapshot();
        assert_eq!(held.revision, rev);
        assert!(held.consumers.contains_key(&grant.token_key));
        assert_eq!(
            held.consumer_routes[&grant.scope_id].api_key.as_deref(),
            Some("NEW-ACCESS")
        );
        assert_eq!(
            held.routes.get("kimi-code").unwrap().api_key.as_deref(),
            Some("NEW-ACCESS")
        );

        // 登出同步清理 consumer_routes，保留 OAuth 身份以便后续拒绝无凭据转发。
        st.revoke_provider_oauth("p_aaaa0001");
        let held = st.snapshot();
        assert_eq!(held.revision, rev);
        assert!(held.consumers.contains_key(&grant.token_key));
        let cleared = &held.consumer_routes[&grant.scope_id];
        assert!(cleared.api_key.is_none());
        assert_eq!(cleared.auth, RouteAuth::Passthrough);
        assert!(!cleared.oauth_bearer);
        assert_eq!(
            cleared.oauth_preset_id.as_deref(),
            Some("kimi-code-plan-cn")
        );
    }

    #[test]
    fn oauth_consumer_install_rechecks_credentials_after_same_revision_revocation() {
        let state = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
        let mut oauth = route("model", "p_oauth:model", "", Protocol::OpenAiChat);
        oauth.provider_id = "p_oauth".into();
        oauth.oauth_bearer = true;
        oauth.oauth_preset_id = Some("kimi-code-plan-cn".into());
        let mut snapshot = RouteSnapshot::default();
        snapshot.catalog.insert(
            oauth.route_id.clone(),
            CatalogEntry {
                routes: [(Protocol::OpenAiChat, oauth)].into(),
                ..CatalogEntry::default()
            },
        );
        state.swap_snapshot(snapshot);
        let resolved = state.snapshot();
        let mut route = resolved.catalog["p_oauth:model"].routes[&Protocol::OpenAiChat].clone();
        // Native Chat 在目录 alias 为空时使用 provider ID。
        route.alias.clone_from(&route.provider_id);
        let request = ConsumerGrantRequest {
            kind: ConsumerKind::NativeKayaChat,
            endpoint: "127.0.0.1:18100".parse().unwrap(),
            process: ProcessIdentity {
                pid: 3001,
                started_at: 99,
            },
            route,
            expected_revision: resolved.revision(),
            ttl_secs: 300,
        };
        assert!(state.approve_oauth_replay(
            |snapshot| snapshot.catalog["p_oauth:model"]
                .route_for(Protocol::OpenAiChat)
                .cloned(),
            "real-key",
            None,
            &RefreshedBearer {
                token: "rotated-access".into(),
                account_id: None,
            },
            None,
        ));
        let existing = state.install_consumer(request.clone()).unwrap();
        assert_eq!(existing.alias, "p_oauth");
        assert_eq!(
            state.snapshot().consumer_routes[&existing.scope_id]
                .api_key
                .as_deref(),
            Some("rotated-access")
        );
        state.revoke_provider_oauth("p_oauth");
        assert_eq!(state.snapshot_revision(), request.expected_revision);

        assert_eq!(
            state.install_consumer(request).unwrap_err(),
            ConsumerInstallError::RevisionDrift
        );
        let live = state.snapshot();
        assert_eq!(live.consumer_routes.len(), 1);
        assert!(live.consumer_routes[&existing.scope_id].api_key.is_none());
    }

    #[test]
    fn install_consumer_with_token_binds_preissued_token_and_rejects_malformed_token() {
        use crate::gateway::consumer_capability::{
            consumer_token_key, issue_production_token, ConsumerGrantRequest, ConsumerInstallError,
            ZeroizingToken,
        };

        let st = GatewayState::new(Tokenizer::new([7u8; 32], vec![]));
        st.swap_snapshot(RouteSnapshot::default());
        let rev = st.snapshot_revision();
        let ep: std::net::SocketAddr = "127.0.0.1:18101".parse().unwrap();
        let proc_id = ProcessIdentity {
            pid: 5100,
            started_at: 1234,
        };
        let valid_route = route(
            "deepseek-v4.1-flash",
            "p_ds:deepseek-v4.1-flash",
            "deepseek-v4-1-flash",
            Protocol::OpenAiResponses,
        );

        // 合法预签发 token：精确绑定同一 token 与其 SHA-256 token_key。
        let preissued = issue_production_token();
        let expected_token_str = preissued.as_str().to_string();
        let expected_key = consumer_token_key(&expected_token_str);
        let grant = st
            .install_consumer_with_token(
                preissued,
                ConsumerGrantRequest {
                    kind: ConsumerKind::CodexMainChat,
                    endpoint: ep,
                    process: proc_id,
                    route: valid_route.clone(),
                    expected_revision: rev,
                    ttl_secs: 300,
                },
            )
            .expect("valid pre-issued token must install");
        assert_eq!(grant.token.as_str(), expected_token_str);
        assert_eq!(grant.token_key, expected_key);
        assert_eq!(grant.revision, rev);
        let snap = st.snapshot();
        assert!(snap.consumers.contains_key(&expected_key));
        assert_eq!(snap.consumers[&expected_key].process, proc_id);
        assert!(snap.consumer_routes.contains_key(&grant.scope_id));

        // 畸形 token（旧前缀 / 长度不足 / 大写 hex）一律拒绝为 TokenShape，不留脏条目。
        for bad in [
            format!("kayagw_{}", "a".repeat(64)),
            format!("kayap0_{}", "a".repeat(64)),
            format!("kayacp_{}", "A".repeat(64)),
            "kayacp_short".to_string(),
        ] {
            let err = st
                .install_consumer_with_token(
                    ZeroizingToken::new(bad),
                    ConsumerGrantRequest {
                        kind: ConsumerKind::CodexMainChat,
                        endpoint: ep,
                        process: proc_id,
                        route: valid_route.clone(),
                        expected_revision: rev,
                        ttl_secs: 300,
                    },
                )
                .unwrap_err();
            assert_eq!(err, ConsumerInstallError::TokenShape);
        }
        assert_eq!(st.snapshot().consumers.len(), 1);
        assert_eq!(st.snapshot().consumer_routes.len(), 1);
    }

    #[test]
    fn install_consumer_with_token_reinstall_same_token_cleans_up_old_scope_route() {
        use crate::gateway::consumer_capability::{
            issue_production_token, ConsumerGrantRequest, ZeroizingToken,
        };

        let st = GatewayState::new(Tokenizer::new([9u8; 32], vec![]));
        st.swap_snapshot(RouteSnapshot::default());
        let rev = st.snapshot_revision();
        let ep: std::net::SocketAddr = "127.0.0.1:18102".parse().unwrap();
        let proc_id = ProcessIdentity {
            pid: 5101,
            started_at: 2345,
        };
        let route_a = route(
            "deepseek-v4.1-flash",
            "p_ds:deepseek-v4.1-flash",
            "deepseek-v4-1-flash",
            Protocol::OpenAiResponses,
        );
        let route_b = route(
            "gpt-5.4-mini",
            "p_oai:gpt-5.4-mini",
            "gpt-5-4-mini",
            Protocol::OpenAiResponses,
        );

        let token = issue_production_token();
        let raw = token.as_str().to_string();
        let first = st
            .install_consumer_with_token(
                token,
                ConsumerGrantRequest {
                    kind: ConsumerKind::CodexMainChat,
                    endpoint: ep,
                    process: proc_id,
                    route: route_a,
                    expected_revision: rev,
                    ttl_secs: 300,
                },
            )
            .expect("first install");
        let second = st
            .install_consumer_with_token(
                ZeroizingToken::new(raw),
                ConsumerGrantRequest {
                    kind: ConsumerKind::CodexMainChat,
                    endpoint: ep,
                    process: proc_id,
                    route: route_b,
                    expected_revision: rev,
                    ttl_secs: 300,
                },
            )
            .expect("second install with same token");

        assert_ne!(first.scope_id, second.scope_id);
        assert_eq!(first.token_key, second.token_key);
        let snap = st.snapshot();
        assert_eq!(snap.consumers.len(), 1);
        assert_eq!(snap.consumer_routes.len(), 1);
        assert!(
            !snap.consumer_routes.contains_key(&first.scope_id),
            "superseded scope_id must be removed from consumer_routes"
        );
        assert!(snap.consumer_routes.contains_key(&second.scope_id));
        assert_eq!(snap.consumers[&second.token_key].scope_id, second.scope_id);
    }

    #[test]
    fn install_consumer_builtin_chat_allows_only_native_kaya_chat_and_empty_or_explicit_model() {
        use crate::gateway::consumer_capability::{ConsumerGrantRequest, ConsumerInstallError};
        use crate::gateway::pipeline::{Protocol, BUILTIN_CHAT_PROVIDER_ID};

        let st = GatewayState::new(Tokenizer::new([5u8; 32], vec![]));
        st.swap_snapshot(RouteSnapshot::default());
        let rev = st.snapshot_revision();
        let ep: std::net::SocketAddr = "127.0.0.1:18103".parse().unwrap();
        let proc_id = ProcessIdentity {
            pid: 6100,
            started_at: 3456,
        };
        let builtin_default_route = EntryRoute {
            base_url: "https://yunhouai.com".into(),
            model: String::new(),
            api_key: Some("jwt".into()),
            auth: RouteAuth::Bearer,
            oauth_bearer: true,
            oauth_preset_id: None,
            provider_id: BUILTIN_CHAT_PROVIDER_ID.into(),
            protocol: Some(Protocol::BuiltinChat),
            adapter: None,
            route_id: "builtin:default".into(),
            alias: String::new(),
            extra_headers: Vec::new(),
            session_fallback: None,
            account_id: None,
            upstream_flavor: None,
        };

        // CodexMainChat / CodexSidecar 不得签发 BuiltinChat grant。
        for kind in [ConsumerKind::CodexMainChat, ConsumerKind::CodexSidecar] {
            let err = st
                .install_consumer(ConsumerGrantRequest {
                    kind,
                    endpoint: ep,
                    process: proc_id,
                    route: builtin_default_route.clone(),
                    expected_revision: rev,
                    ttl_secs: 300,
                })
                .unwrap_err();
            assert_eq!(err, ConsumerInstallError::MissingProtocol);
        }

        // ChatgptResponses 即使配 BuiltinChat 也拒绝。
        let mut chatgpt_builtin = builtin_default_route.clone();
        chatgpt_builtin.upstream_flavor = Some(UpstreamFlavor::ChatgptResponses);
        assert_eq!(
            st.install_consumer(ConsumerGrantRequest {
                kind: ConsumerKind::NativeKayaChat,
                endpoint: ep,
                process: proc_id,
                route: chatgpt_builtin,
                expected_revision: rev,
                ttl_secs: 300,
            })
            .unwrap_err(),
            ConsumerInstallError::ChatgptNotAllowed
        );

        // NativeKayaChat 支持默认省略（空 model）与显式 model，且只写入 consumer_routes。
        let grant_default = st
            .install_consumer(ConsumerGrantRequest {
                kind: ConsumerKind::NativeKayaChat,
                endpoint: ep,
                process: proc_id,
                route: builtin_default_route.clone(),
                expected_revision: rev,
                ttl_secs: 300,
            })
            .expect("NativeKayaChat BuiltinChat default must succeed");
        let mut explicit_route = builtin_default_route;
        explicit_route.model = "deepseek-v4-flash".into();
        explicit_route.route_id = "builtin:deepseek-v4-flash".into();
        let grant_explicit = st
            .install_consumer(ConsumerGrantRequest {
                kind: ConsumerKind::NativeKayaChat,
                endpoint: ep,
                process: proc_id,
                route: explicit_route,
                expected_revision: rev,
                ttl_secs: 300,
            })
            .expect("NativeKayaChat BuiltinChat explicit model must succeed");

        let snap = st.snapshot();
        assert!(snap.consumer_routes.contains_key(&grant_default.scope_id));
        assert!(snap.consumer_routes.contains_key(&grant_explicit.scope_id));
        assert!(snap.routes.is_empty());
        assert!(snap.catalog.is_empty());
    }

    #[test]
    fn install_consumer_codex_main_chat_builtin_requires_responses_to_chat_and_auth() {
        use crate::gateway::consumer_capability::{
            issue_production_token, BuiltinChatAuthorization, ConsumerGrantRequest,
            ConsumerInstallError,
        };
        use crate::gateway::pipeline::{Protocol, BUILTIN_CHAT_PROVIDER_ID};

        let st = GatewayState::new(Tokenizer::new([6u8; 32], vec![]));
        st.swap_snapshot(RouteSnapshot::default());
        let rev = st.snapshot_revision();
        let ep: std::net::SocketAddr = "127.0.0.1:18104".parse().unwrap();
        let proc_id = ProcessIdentity {
            pid: 6101,
            started_at: 3457,
        };
        let mk_auth = || {
            Arc::new(BuiltinChatAuthorization::new(
                Arc::new(|step| {
                    step();
                    true
                }),
                Arc::new(|_, _| Box::pin(async { Ok("jwt-new".into()) })),
                Arc::new(|_| {}),
            ))
        };
        let valid_route = EntryRoute {
            base_url: "https://yunhouai.com".into(),
            model: String::new(),
            api_key: Some("jwt-initial".into()),
            auth: RouteAuth::Bearer,
            oauth_bearer: true,
            oauth_preset_id: None,
            provider_id: BUILTIN_CHAT_PROVIDER_ID.into(),
            protocol: Some(Protocol::OpenAiResponses),
            adapter: Some(AdapterKind::ResponsesToChat),
            route_id: "builtin:default".into(),
            alias: "builtin".into(),
            extra_headers: Vec::new(),
            session_fallback: None,
            account_id: None,
            upstream_flavor: None,
        };

        // 1. 缺 builtin_auth（走普通 install_consumer_with_token）必须拒绝。
        assert_eq!(
            st.install_consumer_with_token(
                issue_production_token(),
                ConsumerGrantRequest {
                    kind: ConsumerKind::CodexMainChat,
                    endpoint: ep,
                    process: proc_id,
                    route: valid_route.clone(),
                    expected_revision: rev,
                    ttl_secs: 300,
                },
            )
            .unwrap_err(),
            ConsumerInstallError::MissingProtocol
        );

        // 2. 缺 ResponsesToChat 适配器 / 错误协议 / oauth_preset_id 非空 / 非 CodexMainChat 均拒绝。
        let mut no_adapter = valid_route.clone();
        no_adapter.adapter = None;
        assert_eq!(
            st.install_consumer_with_token_and_builtin_auth(
                issue_production_token(),
                ConsumerGrantRequest {
                    kind: ConsumerKind::CodexMainChat,
                    endpoint: ep,
                    process: proc_id,
                    route: no_adapter,
                    expected_revision: rev,
                    ttl_secs: 300,
                },
                mk_auth(),
            )
            .unwrap_err(),
            ConsumerInstallError::MissingProtocol
        );

        let mut with_preset = valid_route.clone();
        with_preset.oauth_preset_id = Some("openai".into());
        assert_eq!(
            st.install_consumer_with_token_and_builtin_auth(
                issue_production_token(),
                ConsumerGrantRequest {
                    kind: ConsumerKind::CodexMainChat,
                    endpoint: ep,
                    process: proc_id,
                    route: with_preset,
                    expected_revision: rev,
                    ttl_secs: 300,
                },
                mk_auth(),
            )
            .unwrap_err(),
            ConsumerInstallError::MissingProtocol
        );

        assert_eq!(
            st.install_consumer_with_token_and_builtin_auth(
                issue_production_token(),
                ConsumerGrantRequest {
                    kind: ConsumerKind::CodexSidecar,
                    endpoint: ep,
                    process: proc_id,
                    route: valid_route.clone(),
                    expected_revision: rev,
                    ttl_secs: 300,
                },
                mk_auth(),
            )
            .unwrap_err(),
            ConsumerInstallError::MissingProtocol
        );

        // 2b. 凭据形态或含 URL-safe 高熵长 token 的非法内置模型 ID 在网关快照安装边界即被拒绝，
        // 绝不进入 consumer_routes、请求观测事件或用量记录。
        for bad_model in [
            "vendor.ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "aB3dE5fG7hI9_jK1lM3nO5pQ7-rS9tU1vW3xY5",
        ] {
            let mut bad_route = valid_route.clone();
            bad_route.model = bad_model.into();
            bad_route.route_id = format!("builtin:{bad_model}");
            assert_eq!(
                st.install_consumer_with_token_and_builtin_auth(
                    issue_production_token(),
                    ConsumerGrantRequest {
                        kind: ConsumerKind::CodexMainChat,
                        endpoint: ep,
                        process: proc_id,
                        route: bad_route,
                        expected_revision: rev,
                        ttl_secs: 300,
                    },
                    mk_auth(),
                )
                .unwrap_err(),
                ConsumerInstallError::MissingProtocol
            );
        }

        // 3. 合法 CodexMainChat + OpenAiResponses + ResponsesToChat + builtin_auth 安装成功。
        let grant = st
            .install_consumer_with_token_and_builtin_auth(
                issue_production_token(),
                ConsumerGrantRequest {
                    kind: ConsumerKind::CodexMainChat,
                    endpoint: ep,
                    process: proc_id,
                    route: valid_route,
                    expected_revision: rev,
                    ttl_secs: 300,
                },
                mk_auth(),
            )
            .expect("CodexMainChat builtin ResponsesToChat grant must succeed");
        let snap = st.snapshot();
        assert!(snap.consumer_routes.contains_key(&grant.scope_id));
        assert!(snap
            .native_chat_send_gates
            .get(&grant.scope_id)
            .and_then(|gate| gate.builtin.as_ref())
            .is_some());
    }
}
