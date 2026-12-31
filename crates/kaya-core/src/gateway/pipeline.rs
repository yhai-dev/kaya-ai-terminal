//! 请求管线与协议分类(模型网关 Phase 1 Task 5)。
//!
//! 设计:`docs/superpowers/specs/2026-10-13-model-gateway-design.md` §5(hook 管线)、
//! §14.2(端点白名单三档)、§16-E1/E3 与「model 别名重写是网关职责」补充定案;
//! 实施依据 `.superpowers/sdd/2026-10-13-model-gateway-phase1/task-5-brief.md`。

use serde_json::Value;

use crate::gateway::action::{ContentKind, FieldContext};
use crate::gateway::pipeline::media::{inspect_inline_media, is_media_candidate, MediaInspection};
use crate::gateway::state::{CatalogEntry, EntryRoute};
use crate::gateway::tokenize::{RequestRestore, TokenHit, TokenizeError, Tokenizer};
use crate::llm::scrub::ScrubLevel;
use std::collections::{HashMap, HashSet};

pub mod fields;
pub mod media;

/// 内置 `/chat` 受控内部网关路径（仅获准的本机 consumer POST 可达）。
pub const BUILTIN_CHAT_GATEWAY_PATH: &str = "/_kaya/builtin/chat";
/// 内置 `/chat` 路由虚拟 provider_id(401 刷新挂钩与静态路由身份用)。
pub const BUILTIN_CHAT_PROVIDER_ID: &str = "__kaya_builtin__";

/// 上游协议(spec §14.2:内容承载端点按协议分流;2026-10-19 Task 3 起
/// 选路按**精确协议**切片 —— chat / responses / anthropic 互不代偿)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Protocol {
    Anthropic,
    OpenAiChat,
    OpenAiResponses,
    BuiltinChat,
}

/// 路径分类(§14.2):内容承载端点过 hook 管线;元数据端点直通;
/// 未知路径走 D8 默认(透传 + warn,strict 拒绝是独立开关,§16-E1)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteClass {
    Content(Protocol),
    Metadata,
    Unknown,
}

/// 路径归一(剥 query/fragment、剥前导 `/`、剥可选 `v1/` 前缀):分类 /
/// 清单 / retrieve 三处共用(openai 系客户端会把 `/v1` 并进 base_url,
/// 形成直连形态)。
fn normalize_path(path: &str) -> &str {
    let p = path.split(['?', '#']).next().unwrap_or(path);
    let p = p.strip_prefix('/').unwrap_or(p);
    p.strip_prefix("v1/").unwrap_or(p)
}

/// 分类请求路径。`/v1` 前缀可缺(openai 系客户端会把 /v1 并进 base_url,
/// 形成直连形态),分类前剥离;query/fragment 不参与判定。
/// `BUILTIN_CHAT_GATEWAY_PATH` 不剥 `/v1/`,仅剥 query/fragment 后严格精确匹配。
pub fn classify_path(path: &str) -> RouteClass {
    let raw_path = path.split(['?', '#']).next().unwrap_or(path);
    if raw_path == BUILTIN_CHAT_GATEWAY_PATH {
        return RouteClass::Content(Protocol::BuiltinChat);
    }
    let p = normalize_path(path);
    // /v1/messages/count_tokens 与 /v1/messages 同族(claude-code auto-compact
    // 依赖,内容与 messages 同源,必须过同一令牌化,§14.2)
    if p == "messages" || p.starts_with("messages/") {
        return RouteClass::Content(Protocol::Anthropic);
    }
    if p == "chat/completions" {
        return RouteClass::Content(Protocol::OpenAiChat);
    }
    // /responses/compact 同族(§14.2)
    if p == "responses" || p.starts_with("responses/") {
        return RouteClass::Content(Protocol::OpenAiResponses);
    }
    if p == "models" || p.starts_with("models/") {
        return RouteClass::Metadata;
    }
    RouteClass::Unknown
}

/// 提取请求体顶层 `model` 字段的 `kaya/` 别名(spec §18.3):非 JSON /
/// 无顶层 `model` / model 非 `kaya/` 前缀 → `None`;否则返回别名后缀段
/// (可能为空串 = 畸形,交给 `resolve_alias_route` 裁决层判拒)。
///
/// 窄规范化(2026-10-15,Task 8):claude-code 可能把别名带 context 变体
/// 后缀出站(`kaya/deepseek[1m]`),此处剥掉尾部 `[...]` 段。剥离条件保守:
/// 含 `[`、以 `]` 结尾、括号内非空且全是 word 字符(`[A-Za-z0-9_]`);
/// 不满足任一条件则原样保留(合法别名 slug 字符集为 `[a-z0-9-]`,永不含
/// `[`,剥离对合法别名是恒等变换)。剥完为空串仍当畸形交裁决层,剥完仍走
/// 精确匹配,不放宽未知别名放行。
pub fn extract_model_alias(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    model_alias(value.get("model")?).map(str::to_owned)
}

fn model_alias(model: &Value) -> Option<&str> {
    model
        .as_str()?
        .strip_prefix("kaya/")
        .map(strip_context_suffix)
}

/// 剥尾部 context 变体后缀:形如 `name[1m]` 且括号内非空全 word 字符时
/// 返回 `name`,否则原样返回。
pub(crate) fn strip_context_suffix(alias: &str) -> &str {
    let Some(open) = alias.find('[') else {
        return alias;
    };
    if !alias.ends_with(']') {
        return alias;
    }
    let inner = &alias[open + 1..alias.len() - 1];
    if inner.is_empty() || !inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return alias;
    }
    &alias[..open]
}

/// 按请求选路裁决结果(spec §18.3;2026-10-19 Task 3 fail-closed 收紧):
/// `Bound` = 走绑定 (provider, model) 直连;`Catalog` = 改用目录行的**精确
/// 协议**切片;`RejectUnmanaged` = body 带 `model` 但不是可解析的 `kaya/`
/// 别名(裸模型名 / 非字符串);`RejectUnknown` = alias 形态但目录无此别名;
/// `RejectProtocol` = 别名在目录但入站协议无切片;`RejectAmbiguous` =
/// 同协议命中多条。后四者一律 fail-closed(未解析 alias 绝不出网关),
/// server 层按变体分 reason 记 warn 日志与 400 错误码。
#[derive(Debug)]
pub enum AliasResolution {
    Bound,
    Catalog(EntryRoute),
    RejectUnknown,
    RejectProtocol,
    /// 同协议命中多条(歧义):fail-closed,不随机挑一条。
    RejectAmbiguous,
    /// body 带 `model` 字段但不是 `kaya/` 别名(裸模型名 / 非字符串):
    /// 网关只接受别名,一律拒绝(2026-10-19 Task 3)。
    RejectUnmanaged,
}

/// 裁决请求体的模型别名对应的 effective route(2026-10-16
/// model-provider-hierarchy Task 9 模型级化;2026-10-19 Task 3 精确协议):
/// - body 无 `model` 字段 → `Bound`(元数据类 / 无模型的 Content 请求);
/// - 有 `model` 但不是 `kaya/` 别名(含非字符串)→ `RejectUnmanaged`;
/// - alias == 绑定路由别名(`bound.alias`;slug 或 legacy `kaya/<m_id>` 或
///   `kaya/<p_id>` 形态,壳层按 `provider_model_alias` 口径填入)→ `Bound`
///   (bound 优先,即使目录里有行的 slug 撞名);
/// - 按 `legacy_entry_id` 精确命中(老 `kaya/<m_id>` 永久有效);
/// - 按 `provider_id` 精确命中(全新 provider 无 slug 模型的
///   `kaya/<p_id>` 回退别名;v1 parity:目录行的身份别名恒可解析,
///   /v1/models 广告即可路由 —— fix round 1);
/// - 按模型级 slug 命中;
/// - id 两分支与 slug 分支共用同一裁决(见 [`protocol_pick`]):命中行按
///   **入站协议**精确过滤,恰好一条 → `Catalog`;本协议皆无切片 →
///   `RejectProtocol`;同协议多条 → `RejectAmbiguous` fail-closed;
/// - 其余(三查都不中 / 空串 alias)→ `RejectUnknown`。
///
/// (legacy `m_` id 与 provider `p_` id 前缀天然不相交,两分支顺序不影响
/// 结果;保持「老别名优先」的阅读顺序。slug 分支与 provider_id 分支的
/// 理论撞名(slug 恰好等于某 provider 的 `p_` id → pid 分支短路、slug
/// 被 shadow)实践不可达:合法 slug 字符集是 `[a-z0-9-]`(见
/// `extract_model_alias` 与壳层 `derive_slug`),而 `p_` id 恒含 `_`,
/// 两个命名空间不相交。)
pub fn resolve_alias_route(
    bound: &EntryRoute,
    catalog: &HashMap<String, CatalogEntry>,
    body: &[u8],
    inbound: Protocol,
) -> AliasResolution {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    resolve_alias_route_value(bound, catalog, parsed.as_ref(), inbound)
}

pub(super) fn resolve_alias_route_value(
    bound: &EntryRoute,
    catalog: &HashMap<String, CatalogEntry>,
    body: Option<&Value>,
    inbound: Protocol,
) -> AliasResolution {
    let Some(model) = body.and_then(|body| body.get("model")) else {
        return AliasResolution::Bound;
    };
    let Some(alias) = model_alias(model) else {
        return AliasResolution::RejectUnmanaged;
    };
    // 空 alias(`kaya/` 畸形)不得命中同样缺省为空的 bound.alias(测试
    // 手工构造场景)—— 空串一律留给裁决尾部判 RejectUnknown。
    if !alias.is_empty() && !bound.alias.is_empty() && alias == bound.alias {
        return AliasResolution::Bound;
    }
    // 目录规模小,线性扫可接受;若后续行上百再换索引。id 精确命中短路
    // slug 分支(与旧 entry_id 精确命中优先的语义一致)。
    let legacy_hits: Vec<&CatalogEntry> = catalog
        .values()
        .filter(|e| e.legacy_entry_id.as_deref() == Some(alias))
        .collect();
    if !legacy_hits.is_empty() {
        return protocol_pick(&legacy_hits, inbound);
    }
    let pid_hits: Vec<&CatalogEntry> = catalog
        .values()
        .filter(|e| e.provider_id == alias)
        .collect();
    if !pid_hits.is_empty() {
        return protocol_pick(&pid_hits, inbound);
    }
    let slug_hits: Vec<&CatalogEntry> = catalog
        .values()
        .filter(|e| e.slug.as_deref() == Some(alias))
        .collect();
    if slug_hits.is_empty() {
        return AliasResolution::RejectUnknown;
    }
    protocol_pick(&slug_hits, inbound)
}

/// 命中行集的三分支裁决(legacy_entry_id / provider_id / slug 分支共用):
/// 按**入站协议**精确过滤(该行在该协议有切片的才候选 —— 跨协议同名 slug
/// 合法共存与多 model 共享 provider 级 id 的歧义都靠这一步分流),恰好
/// 一条 → `Catalog`;本协议皆无切片 → `RejectProtocol`(别名认识但协议
/// 不符);同协议多条 → `RejectAmbiguous` fail-closed(不随机挑一条;与
/// 「别名不在目录」的 RejectUnknown 分语义,server 层据此分 reason 记日志)。
fn protocol_pick(hits: &[&CatalogEntry], inbound: Protocol) -> AliasResolution {
    let matched: Vec<&EntryRoute> = hits.iter().filter_map(|e| e.route_for(inbound)).collect();
    match matched.len() {
        1 => AliasResolution::Catalog(matched[0].clone()),
        0 => AliasResolution::RejectProtocol,
        _ => AliasResolution::RejectAmbiguous,
    }
}

/// 是否 `GET /v1/models` 列表路径(spec §18.4:网关按协议过滤自答)。
/// 归一逻辑与 `classify_path` 同款(剥 query/fragment、剥前导 `/`、
/// 剥 `v1/`)后 == "models";`models/{id}` retrieve 返回 false(自答见
/// [`models_retrieve_id`])。
pub fn is_models_list_path(path: &str) -> bool {
    normalize_path(path) == "models"
}

/// `GET /v1/models/{id}` 的 `{id}` 段(spec §5.4;2026-10-19 Task 5):
/// 归一后按 `models/` 前缀取余段 —— 别名 `kaya/<slug>` 含斜杠,不能用
/// 单段路径参数捕获。列表路径(无余段)/ 空段 / 非 `models/` 前缀 → None。
pub fn models_retrieve_id(path: &str) -> Option<&str> {
    let id = normalize_path(path).strip_prefix("models/")?;
    (!id.is_empty()).then_some(id)
}

/// 是否**精确** `/v1/responses` 端点(2026-10-19 Task 7 fix round 1):归一
/// 逻辑与 `classify_path` 同款(剥 query/fragment、剥前导 `/`、剥可选
/// `v1/`)后 == "responses"。`responses/*` 子路径(compact 等)返回 false ——
/// Responses→Chat 适配形态只服务该端点,子路径在适配路由上由 server 层
/// 400 fail-closed(避免把 compact 请求转成 chat completion 回一个形状
/// 错位的 200)。
pub fn is_responses_endpoint(path: &str) -> bool {
    normalize_path(path) == "responses"
}

/// 精确的 Anthropic Messages 端点(`/v1/messages`,无子路径)。2026-10-28:
/// `messages/*`(count_tokens 等)与 messages 同族但**上游 Responses 没有
/// 对应端点** —— 走 Anthropic→Responses 适配时必须在构造上游请求之前
/// fail-closed(否则回一个错形状的 200)。
pub fn is_messages_endpoint(path: &str) -> bool {
    normalize_path(path) == "messages"
}

/// 精确的 Chat Completions 端点(`/v1/chat/completions`,无子路径)。
///
/// 2026-10-28(第七轮 review):ChatGPT 订阅路由的上游 URL 由 origin + 固定
/// 路径重拼,只放行三种**内容协议精确端点** —— 这个 helper 让「精确」在
/// server 层显式可查(而不是依赖 `classify_path` 只对精确路径分类这一隐含
/// 事实)。
pub fn is_chat_completions_endpoint(path: &str) -> bool {
    normalize_path(path) == "chat/completions"
}

/// hook 结果三态(§5,Portkey 式 transform 一等公民契约)。
/// `Block` 本 task 仅定义,Task 7 的 strict_unknown / 未来 block 动作使用。
#[derive(Debug)]
pub enum HookOutcome {
    Pass,
    Transform(Vec<u8>),
    Block { status: u16, message: String },
}

/// JSON walk:只对字符串标量值跑 `f`(数字 / bool / null / key 不动),完成后
/// 重序列化(key 排序归一,§16-E3 —— 确定性变换,跨请求前缀稳定)。
/// 非 JSON 输入原样返回(直通,不干预二进制 / 表单等形态)。
pub fn transform_body_strings(body: &[u8], f: &mut dyn FnMut(&str) -> String) -> Vec<u8> {
    transform_body_strings_keyed(body, &mut |_, s| f(s))
}

/// 携带 JSON key 的 walk:object 成员的 value 收到 `Some(key)`,数组元素与
/// 顶层标量收到 `None`。生产路径已切到协议 walker
/// (`fields::transform_body_with_context`,2026-10-26 Task 2/3);本函数
/// 保留给只需 key 上下文的调用方与测试。
pub fn transform_body_strings_keyed(
    body: &[u8],
    f: &mut dyn FnMut(Option<&str>, &str) -> String,
) -> Vec<u8> {
    let Ok(mut v) = serde_json::from_slice::<Value>(body) else {
        return body.to_vec();
    };
    walk_strings_keyed(None, &mut v, f);
    serde_json::to_vec(&v).unwrap_or_else(|_| body.to_vec())
}

fn walk_strings_keyed(
    key: Option<&str>,
    v: &mut Value,
    f: &mut dyn FnMut(Option<&str>, &str) -> String,
) {
    match v {
        Value::String(s) => *s = f(key, s),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| walk_strings_keyed(None, item, f)),
        Value::Object(map) => map
            .iter_mut()
            .for_each(|(k, item)| walk_strings_keyed(Some(k.as_str()), item, f)),
        _ => {}
    }
}

/// before_request 的报告形态(2026-10-26 Task 5,spec §10.2):除变换后
/// body 与命中表外,另带零内容记账计数(既有占位符保护段数 / 逐字节保真
/// 的媒体字段数),供 server 侧落请求事件(`request_log`)。
#[derive(Debug)]
pub struct BeforeRequestReport {
    /// 变换后 body(令牌化 + model 别名重写)。
    pub body: Vec<u8>,
    /// 令牌化命中表。
    pub hits: Vec<TokenHit>,
    /// 请求内被保护的既有占位符段数。
    pub existing_placeholders: u64,
    /// 精确媒体校验通过、逐字节保真的内联媒体字段数。
    pub media_preserved: u64,
}

#[derive(Default)]
pub(super) struct BeforeRequestChanges {
    pub hits: Vec<TokenHit>,
    pub existing_placeholders: u64,
    pub media_preserved: u64,
}

/// before_request 主 hook:body 字符串令牌化 + model 别名重写(§16:alias
/// 绝不出网关,与占位符 key 同口径)。返回 [`BeforeRequestReport`]。
///
/// 顶层 `model` 别名直接换成已选路由的真实 model，不生成隐私命中。
/// 正文和嵌套的同名字段仍按协议语境扫描。
///
/// **令牌映射冲突 fail-closed(2026-10-26 Task 1,spec §7.1)**:`token → truth`
/// 必须唯一;同一 token 指向不同 truth 时整个请求以固定哨兵
/// `kaya_gateway_token_conflict` 被拒(**不转发上游**),错误体不含
/// token / truth。既有占位符作用域按请求构建一次(多段文本复用)。
///
/// **协议字段上下文(2026-10-26 Task 2,spec §5/§6)**:walker 按**入站
/// 协议**遍历 body,给每个字符串算出字段上下文(散文 / 工具载荷 / 工具
/// 结果 / 协议元数据 / 内联媒体 / 未知),动作裁决统一走
/// `action::decide_action` —— 工具入参 / 工具结果里的形态 PII 只观察不
/// 改写,协议元数据不改写,具名 secret 仍一律令牌化。
///
/// **精确媒体校验(2026-10-26 Task 3,spec §8)**:InlineMedia 路径上呈媒体
/// 形态的值走 `media::inspect_inline_media` —— 声明与 magic 一致的二进制
/// 媒体逐字节 Preserve(不过文本规则);UTF-8 文本载体解码后按 Prose 语境
/// 过动作矩阵、按原编码形态重建;不支持 / 声明冲突 / 验证失败一律
/// `BeforeRequestError::Media`(server 映射固定 400 哨兵,**不退化成对
/// base64 字符流做随机片段替换**)。旧「通用键名 + alphabet」豁免
/// (BINARY_CARRIER_KEYS)已退出生产路径。
///
/// **首个错误即止(真短路)**:首个失败(Tokenize / Media)后后续字符串
/// 不再过令牌化 —— 不改写,也不产生 vault 注册等副作用(整请求已被拒)。
pub fn before_request(
    body: &[u8],
    tok: &mut Tokenizer,
    level: ScrubLevel,
    real_model: &str,
    protocol: Protocol,
) -> Result<BeforeRequestReport, BeforeRequestError> {
    let mut value = serde_json::from_slice::<Value>(body).ok();
    let changes = tok.with_vault_transaction(|tok| {
        before_request_value(value.as_mut(), tok, level, real_model, protocol)
    })?;
    Ok(BeforeRequestReport {
        body: value
            .and_then(|value| serde_json::to_vec(&value).ok())
            .unwrap_or_else(|| body.to_vec()),
        hits: changes.hits,
        existing_placeholders: changes.existing_placeholders,
        media_preserved: changes.media_preserved,
    })
}

/// 生产入口只解析一次,并把序列化留在 tokenizer 锁之外。
pub(super) fn prepare_request_value(
    value: Option<&mut Value>,
    tok: &mut Tokenizer,
    level: ScrubLevel,
    real_model: &str,
    protocol: Protocol,
) -> Result<(BeforeRequestChanges, RequestRestore), BeforeRequestError> {
    tok.with_vault_transaction(|tok| {
        let changes = before_request_value(value, tok, level, real_model, protocol)?;
        let vault = tok
            .restore_plan_for_request()
            .map_err(BeforeRequestError::Tokenize)?;
        Ok((changes, vault))
    })
}

fn before_request_value(
    value: Option<&mut Value>,
    tok: &mut Tokenizer,
    level: ScrubLevel,
    real_model: &str,
    protocol: Protocol,
) -> Result<BeforeRequestChanges, BeforeRequestError> {
    tok.begin_request();
    let Some(value) = value else {
        return Ok(BeforeRequestChanges::default());
    };
    let mut hits = Vec::new();
    let mut media_preserved = 0u64;
    // 既有占位符作用域:一次构建,请求内多段文本复用(构建成本随 vault 条目
    // 数线性增长,逐段重建会放大成「段数 × 构建」)。
    let scope = tok.placeholder_scope();
    validate_json_keys(value, tok, &scope)?;
    if protocol == Protocol::OpenAiResponses
        && (value
            .get("previous_response_id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| !id.trim().is_empty())
            || value
                .get("conversation")
                .and_then(|conversation| match conversation {
                    serde_json::Value::String(id) => Some(id.as_str()),
                    serde_json::Value::Object(map) => {
                        map.get("id").and_then(serde_json::Value::as_str)
                    }
                    _ => None,
                })
                .is_some_and(|id| !id.trim().is_empty()))
    {
        tok.allow_historical_restore();
    }
    let mut failure: Option<BeforeRequestError> = None;
    fields::transform_value_with_context(protocol, value, &mut |ctx, s| {
        // 首个错误即止:后续字符串原样穿过(结果随即被整体丢弃),不再
        // 调用令牌化 —— 避免在被拒请求里继续注册 vault 等副作用。
        if failure.is_some() {
            return None;
        }
        // 内置 `/chat` 由 handler 校验显式 model / 默认省略,此处绝不改写或插入 `model`。
        if protocol != Protocol::BuiltinChat && ctx.json_path == "/model" && s.starts_with("kaya/")
        {
            return Some(real_model.to_string());
        }
        // 精确音频叶始终严格校验，没有普通文本或远程 URL 语义。
        // 其它媒体路径的非媒体形态(https 图片 URL / 短字符串)不享受
        // 豁免，按 Prose 语境走普通文本规则(spec §8.2)。
        if ctx.content_kind == ContentKind::InlineMedia {
            if ctx.allow_audio
                || ctx.media_declaration_issue.is_some()
                || is_media_candidate(ctx, s)
            {
                return match inspect_inline_media(ctx, s) {
                    Ok(MediaInspection::Preserve) => {
                        media_preserved += 1;
                        None
                    }
                    Ok(MediaInspection::DecodedText {
                        text,
                        data_url_prefix,
                        no_pad,
                    }) => {
                        let prose_ctx = FieldContext {
                            content_kind: ContentKind::Prose,
                            ..ctx.clone()
                        };
                        match tok
                            .replace_scoped_with_context(&scope, &text, level, true, &prose_ctx)
                        {
                            Ok((out, h)) => {
                                hits.extend(h);
                                let Some(out) = out else {
                                    media_preserved += 1;
                                    return None;
                                };
                                // 有改写时按原编码形态重建，保证载体仍合法。
                                let carrier_size = base64::encoded_len(out.len(), !no_pad)
                                    .and_then(|encoded| encoded.checked_add(data_url_prefix.len()));
                                let reserve = carrier_size
                                    .ok_or(TokenizeError::RequestExpansionLimit)
                                    .and_then(|size| {
                                        let decoded_growth = out.len().saturating_sub(text.len());
                                        let carrier_growth = size.saturating_sub(s.len());
                                        tok.reserve_carrier_expansion(
                                            carrier_growth.saturating_sub(decoded_growth),
                                        )
                                    });
                                if let Err(error) = reserve {
                                    failure = Some(BeforeRequestError::Tokenize(error));
                                    return None;
                                }
                                Some(media::rebuild_text_carrier(&data_url_prefix, &out, no_pad))
                            }
                            Err(e) => {
                                failure = Some(BeforeRequestError::Tokenize(e));
                                None
                            }
                        }
                    }
                    Err(e) => {
                        failure = Some(BeforeRequestError::Media {
                            error: e,
                            media_preserved,
                        });
                        None
                    }
                };
            }
            let prose_ctx = FieldContext {
                content_kind: ContentKind::Prose,
                ..ctx.clone()
            };
            return match tok.replace_scoped_with_context(&scope, s, level, true, &prose_ctx) {
                Ok((out, h)) => {
                    hits.extend(h);
                    out
                }
                Err(e) => {
                    failure = Some(BeforeRequestError::Tokenize(e));
                    None
                }
            };
        }
        match tok.replace_scoped_with_context(&scope, s, level, true, ctx) {
            Ok((Some(_), h)) if ctx.content_kind == ContentKind::SignedThinking => {
                let diagnostic = h
                    .iter()
                    .find(|hit| hit.action == crate::gateway::tokenize::HitAction::Tokenized)
                    .and_then(|hit| {
                        let path = &hit.context.json_path;
                        let end = path.find("/thinking").map(|idx| idx + "/thinking".len())?;
                        Some(ProtocolIntegrityDiagnostic {
                            field_path: path[..end].to_string(),
                            content_kind: crate::gateway::privacy_log::content_kind_label(
                                hit.context.content_kind,
                            )
                            .into(),
                            category: hit.category.into(),
                            action: "tokenized".into(),
                            decision_reason: hit.decision_reason.into(),
                        })
                    });
                failure = Some(match diagnostic {
                    Some(diagnostic) => BeforeRequestError::SignedThinkingIntegrity(diagnostic),
                    None => BeforeRequestError::ProtocolIntegrity,
                });
                None
            }
            Ok((out, h)) => {
                hits.extend(h);
                out
            }
            Err(e) => {
                failure = Some(BeforeRequestError::Tokenize(e));
                None
            }
        }
    });
    if let Some(e) = failure {
        return Err(e);
    }
    Ok(BeforeRequestChanges {
        hits,
        existing_placeholders: tok.take_existing_placeholder_count(),
        media_preserved,
    })
}

#[cfg(test)]
thread_local! {
    static JSON_KEY_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn validate_json_keys(
    value: &Value,
    tok: &mut Tokenizer,
    scope: &crate::gateway::tokenize::PlaceholderScope,
) -> Result<(), BeforeRequestError> {
    const JSON_KEY_CACHE_LIMIT: usize = 256;

    fn visit<'a>(
        value: &'a Value,
        tok: &mut Tokenizer,
        scope: &crate::gateway::tokenize::PlaceholderScope,
        clean_keys: &mut HashSet<&'a str>,
    ) -> Result<(), BeforeRequestError> {
        match value {
            serde_json::Value::Object(map) => {
                for (key, item) in map {
                    let key = key.as_str();
                    if !clean_keys.contains(key) {
                        let ctx = FieldContext {
                            content_kind: ContentKind::ProtocolMetadata,
                            ..FieldContext::default()
                        };
                        let remaining = tok.request_match_budget_remaining();
                        #[cfg(test)]
                        JSON_KEY_CHECKS.with(|count| count.set(count.get() + 1));
                        let (out, hits) = tok
                            .replace_scoped_with_context(
                                scope,
                                key,
                                ScrubLevel::Minimal,
                                false,
                                &ctx,
                            )
                            .map_err(BeforeRequestError::Tokenize)?;
                        if out.is_some() {
                            return Err(BeforeRequestError::ProtocolIntegrity);
                        }
                        // 只复用无命中、无计费的判定。受保护片段和公开 ID
                        // 补扫逐次扣费；恢复引用已在首次检查时登记为集合。
                        if hits.is_empty()
                            && remaining == tok.request_match_budget_remaining()
                            && clean_keys.len() < JSON_KEY_CACHE_LIMIT
                        {
                            clean_keys.insert(key);
                        }
                    }
                    visit(item, tok, scope, clean_keys)?;
                }
                Ok(())
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    visit(item, tok, scope, clean_keys)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
    visit(value, tok, scope, &mut HashSet::new())
}

/// 签名 thinking 拒绝的零内容诊断:只含字段定位与决策,不含命中原文或令牌。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolIntegrityDiagnostic {
    pub field_path: String,
    pub content_kind: String,
    pub category: String,
    pub action: String,
    pub decision_reason: String,
}

/// before_request 错误(2026-10-26 Task 3 升级;2026-11-02 补协议完整性):
/// 令牌化失败(映射冲突)、签名/密文或 JSON key 无法安全改写、精确媒体
/// 校验失败,server 层按变体映射固定 400 哨兵。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BeforeRequestError {
    Tokenize(TokenizeError),
    ProtocolIntegrity,
    SignedThinkingIntegrity(ProtocolIntegrityDiagnostic),
    Media {
        error: media::MediaError,
        media_preserved: u64,
    },
}

impl std::fmt::Display for BeforeRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tokenize(e) => e.fmt(f),
            Self::ProtocolIntegrity | Self::SignedThinkingIntegrity(_) => {
                f.write_str("kaya_gateway_protocol_integrity")
            }
            Self::Media { error, .. } => error.fmt(f),
        }
    }
}

impl std::error::Error for BeforeRequestError {}

/// Chat 协议流式请求补 `stream_options.include_usage`(OpenAI Chat 流式
/// 不请求就不给 usage)。仅 `stream == true` 且尚无 `stream_options` 时注入;
/// 非 JSON / 非流式 / 已有该键一律原样返回。
///
/// 2026-10-21 用量统计(spec §3.2e / §3.6):注入只对**上游是 Chat** 的
/// 内容路由做(直连 chat 内容路由 + Responses→Chat 适配);上游 400 时
/// server 层去注入原体重试一次,并把该 route 记进内存黑名单(不落盘)。
pub fn inject_include_usage(body: &[u8]) -> Vec<u8> {
    let Ok(mut value) = serde_json::from_slice::<Value>(body) else {
        return body.to_vec();
    };
    if !add_include_usage(&mut value) {
        return body.to_vec();
    }
    serde_json::to_vec(&value).unwrap_or_else(|_| body.to_vec())
}

pub(super) fn add_include_usage(value: &mut Value) -> bool {
    let Some(map) = value.as_object_mut() else {
        return false;
    };
    if map.get("stream").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    if map.contains_key("stream_options") {
        return false;
    }
    map.insert(
        "stream_options".into(),
        serde_json::json!({ "include_usage": true }),
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_clean_json_keys_are_checked_once_per_request() {
        let messages = vec![serde_json::json!({"role":"user", "content":"ordinary"}); 120];
        let body = serde_json::to_vec(&serde_json::json!({"messages": messages})).unwrap();
        let mut tokenizer = Tokenizer::new([5; 32], vec![]);
        JSON_KEY_CHECKS.with(|count| count.set(0));
        let report = before_request(
            &body,
            &mut tokenizer,
            ScrubLevel::Strict,
            "model",
            Protocol::OpenAiChat,
        )
        .unwrap();
        assert!(report.hits.is_empty());
        assert_eq!(JSON_KEY_CHECKS.with(|count| count.replace(0)), 3);
    }

    #[test]
    fn repeated_json_keys_still_charge_candidate_budget() {
        let key = "call_aaaaaaaaaaaaaaaa";
        let body =
            serde_json::to_vec(&serde_json::json!({"items": [{(key): 1}, {(key): 2}]})).unwrap();
        let mut tokenizer = Tokenizer::new([5; 32], vec![]);
        tokenizer.request_match_limit = 1;
        let report = before_request(
            &body,
            &mut tokenizer,
            ScrubLevel::Minimal,
            "model",
            Protocol::OpenAiChat,
        );
        assert!(matches!(
            report,
            Err(BeforeRequestError::Tokenize(
                TokenizeError::RequestMatchLimit
            ))
        ));
    }

    #[test]
    fn unchanged_request_text_and_media_keep_their_allocation() {
        let mut value = serde_json::json!({
            "model": "kaya/local",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "ordinary terminal output\n".repeat(4096)},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}},
                {"type": "text", "text": "local private fixture"},
                {"type": "text", "text": "aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG"}
            ]}]
        });
        let paths = [
            "/messages/0/content/0/text",
            "/messages/0/content/1/image_url/url",
            "/messages/0/content/3/text",
        ];
        let pointers = paths.map(|path| value.pointer(path).unwrap().as_str().unwrap().as_ptr());
        let mut tokenizer = Tokenizer::new(
            [7; 32],
            vec![("local private fixture".into(), "replacement".into())],
        );
        let (changes, _) = prepare_request_value(
            Some(&mut value),
            &mut tokenizer,
            ScrubLevel::Minimal,
            "real-model",
            Protocol::OpenAiChat,
        )
        .unwrap();

        assert_eq!(
            paths.map(|path| value.pointer(path).unwrap().as_str().unwrap().as_ptr()),
            pointers
        );
        assert_eq!(value["model"], "real-model");
        assert_eq!(value["messages"][0]["content"][2]["text"], "replacement");
        assert_eq!(changes.hits.len(), 2);
        assert_eq!(
            changes.hits[1].action,
            crate::gateway::tokenize::HitAction::Warned
        );
        assert_eq!(changes.media_preserved, 1);
    }
    use crate::gateway::action::MatchConfidence;
    use crate::gateway::state::{CatalogEntry, EntryRoute};
    use crate::gateway::tokenize::{HitAction, TokenHit};
    use std::collections::{BTreeMap, HashMap};

    #[test]
    fn classify_matrix() {
        use RouteClass::*;
        assert_eq!(classify_path("/v1/messages"), Content(Protocol::Anthropic));
        assert_eq!(
            classify_path("/v1/messages/count_tokens"),
            Content(Protocol::Anthropic)
        ); // §14.2 同族
        assert_eq!(
            classify_path("/chat/completions"),
            Content(Protocol::OpenAiChat)
        ); // 无 /v1 形态
        assert_eq!(
            classify_path("/v1/chat/completions?stream=1"),
            Content(Protocol::OpenAiChat)
        );
        assert_eq!(
            classify_path("/v1/responses"),
            Content(Protocol::OpenAiResponses)
        );
        assert_eq!(
            classify_path("/responses/compact"),
            Content(Protocol::OpenAiResponses)
        );
        assert_eq!(classify_path("/v1/models"), Metadata);
        assert_eq!(classify_path("/v1/audio/transcriptions"), Unknown);
    }

    #[test]
    fn json_walk_only_touches_string_scalars() {
        let body = br#"{"model":"kaya/m_1a2b3c4d","n":42,"messages":[{"role":"user","content":"sk-abcdefgh"}],"flag":true}"#;
        let out = transform_body_strings(body, &mut |s| {
            if s.contains("sk-") {
                "TOK".into()
            } else {
                s.into()
            }
        });
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["messages"][0]["content"], "TOK");
        assert_eq!(v["n"], 42);
        assert_eq!(v["flag"], true);
    }

    #[test]
    fn model_alias_is_replaced_without_a_privacy_hit() {
        const ALIAS: &str = "kaya/sk-examplemodel2026";
        for protocol in [
            Protocol::Anthropic,
            Protocol::OpenAiChat,
            Protocol::OpenAiResponses,
        ] {
            let mut tokenizer =
                Tokenizer::new([3u8; 32], vec![(ALIAS.into(), "local_model_token".into())]);
            let body = serde_json::json!({
                "model": ALIAS,
                "metadata": {"model": ALIAS}
            });
            let report = before_request(
                &serde_json::to_vec(&body).unwrap(),
                &mut tokenizer,
                ScrubLevel::Minimal,
                "provider-model",
                protocol,
            )
            .unwrap();

            let forwarded: Value = serde_json::from_slice(&report.body).unwrap();
            assert_eq!(forwarded["model"], "provider-model");
            assert_eq!(forwarded["metadata"]["model"], "local_model_token");
            assert_eq!(report.hits.len(), 1);
            assert_eq!(report.hits[0].context.json_path, "/metadata/model");
        }
    }

    #[test]
    fn schema_references_keep_matching_keys_without_exempting_business_values() {
        // 可同时命中身份证规则的字段名，必须与未改写的属性键一致。
        const NAME: &str = "11010519491231002X";
        const SECRET: &str = "sk-yEKuO27EB5XXuCbI";
        let reference = format!("#/$defs/{NAME}");
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                (NAME): {"$ref": reference},
                "result": {"allOf": [
                    {"type": "object", "required": [NAME]},
                    {"$ref": format!("https://schema.internal/{NAME}")},
                    {"$ref": format!("#/$defs/missing-{NAME}")}
                ]}
            },
            "$defs": {(NAME): {"type": "string", "enum": [NAME, SECRET]}},
            "required": [NAME, {"unexpected": SECRET}, format!("missing-{NAME}")]
        });
        let cases = [
            (
                Protocol::Anthropic,
                serde_json::json!({
                    "tools": [{"name": "lookup", "input_schema": schema}]
                }),
                "/tools/0/input_schema",
            ),
            (
                Protocol::OpenAiChat,
                serde_json::json!({
                    "tools": [{"type": "function", "function": {"name": "lookup", "parameters": schema}}]
                }),
                "/tools/0/function/parameters",
            ),
            (
                Protocol::OpenAiChat,
                serde_json::json!({
                    "functions": [{"name": "lookup", "parameters": schema}]
                }),
                "/functions/0/parameters",
            ),
            (
                Protocol::OpenAiResponses,
                serde_json::json!({
                    "tools": [{"type": "function", "name": "lookup", "parameters": schema}]
                }),
                "/tools/0/parameters",
            ),
            (
                Protocol::OpenAiResponses,
                serde_json::json!({
                    "tools": [{"type": "namespace", "name": "mcp", "tools": [
                        {"type": "function", "name": "lookup", "parameters": schema}
                    ]}]
                }),
                "/tools/0/tools/0/parameters",
            ),
            (
                Protocol::OpenAiChat,
                serde_json::json!({
                    "response_format": {"type": "json_schema", "json_schema": {"name": "result", "schema": schema}}
                }),
                "/response_format/json_schema/schema",
            ),
            (
                Protocol::OpenAiResponses,
                serde_json::json!({
                    "text": {"format": {"type": "json_schema", "name": "result", "schema": schema}}
                }),
                "/text/format/schema",
            ),
            (
                Protocol::Anthropic,
                serde_json::json!({
                    "output_config": {"format": {"type": "json_schema", "schema": schema}}
                }),
                "/output_config/format/schema",
            ),
        ];
        for (protocol, mut body, path) in cases {
            body["metadata"] = serde_json::json!({"payload": {"required": [SECRET]}});
            let report = before_request(
                &serde_json::to_vec(&body).unwrap(),
                &mut Tokenizer::new([3u8; 32], vec![]),
                ScrubLevel::Strict,
                "provider-model",
                protocol,
            )
            .unwrap();

            let forwarded: Value = serde_json::from_slice(&report.body).unwrap();
            let transformed = forwarded.pointer(path).unwrap();
            assert_eq!(transformed["required"][0], NAME, "{path}");
            assert_eq!(transformed["properties"][NAME]["$ref"], reference, "{path}");
            assert_eq!(
                transformed["properties"]["result"]["allOf"][0]["required"][0], NAME,
                "{path}"
            );
            assert_ne!(transformed["$defs"][NAME]["enum"][0], NAME);
            assert_ne!(transformed["$defs"][NAME]["enum"][1], SECRET);
            assert_ne!(transformed["required"][1]["unexpected"], SECRET);
            assert_ne!(transformed["required"][2], format!("missing-{NAME}"));
            assert_ne!(
                transformed["properties"]["result"]["allOf"][1]["$ref"],
                format!("https://schema.internal/{NAME}")
            );
            assert_ne!(
                transformed["properties"]["result"]["allOf"][2]["$ref"],
                format!("#/$defs/missing-{NAME}")
            );
            assert_ne!(forwarded["metadata"]["payload"]["required"][0], SECRET);
        }
    }

    #[test]
    fn percent_encoded_local_schema_references_keep_their_target() {
        const NAME: &str = "11010519491231002X";
        const SECRET: &str = "sk-yEKuO27EB5XXuCbI";
        let reference = format!("#/%24defs/{NAME}");
        let missing = format!("#/%24defs/missing-{NAME}");
        let malformed = format!("#/%24defs%ZZ/{NAME}");
        let invalid_utf8 = format!("#/%24defs/%FF/{NAME}");
        let encoded_separator = format!("#%2F%24defs%2F{NAME}");
        let secret_ref = format!("#/%24defs/{SECRET}");
        let invalid_tilde = format!("#/$defs/bad~2/$defs/{NAME}");
        let trailing_tilde = format!("#/$defs/bad~/$defs/{NAME}");
        let encoded_invalid_tilde = format!("#/$defs/bad%7E2/$defs/{NAME}");
        let valid_tilde = format!("#/$defs/good~0key/$defs/{NAME}");
        let valid_slash = format!("#/$defs/good~1key/$defs/{NAME}");
        let schema = serde_json::json!({
            "$defs": {(NAME): {"type": "string"}, "bad~2": {"$defs": {(NAME): {"type": "string"}}}, "bad~": {"$defs": {(NAME): {"type": "string"}}}, "good~key": {"$defs": {(NAME): {"type": "string"}}}, "good/key": {"$defs": {(NAME): {"type": "string"}}}},
            "allOf": [{"$ref": reference}, {"$ref": missing}, {"$ref": malformed}, {"$ref": secret_ref}, {"$ref": invalid_utf8}, {"$ref": encoded_separator}, {"$ref": invalid_tilde}, {"$ref": trailing_tilde}, {"$ref": encoded_invalid_tilde}, {"$ref": valid_tilde}, {"$ref": valid_slash}],
            "description": NAME
        });
        for (protocol, body, path) in [
            (
                Protocol::Anthropic,
                serde_json::json!({"tools":[{"name":"lookup","input_schema":schema}]}),
                "/tools/0/input_schema",
            ),
            (
                Protocol::OpenAiChat,
                serde_json::json!({"tools":[{"type":"function","function":{"name":"lookup","parameters":schema}}]}),
                "/tools/0/function/parameters",
            ),
            (
                Protocol::OpenAiResponses,
                serde_json::json!({"text":{"format":{"type":"json_schema","schema":schema}}}),
                "/text/format/schema",
            ),
        ] {
            let report = before_request(
                &serde_json::to_vec(&body).unwrap(),
                &mut Tokenizer::new([3u8; 32], vec![]),
                ScrubLevel::Strict,
                "provider-model",
                protocol,
            )
            .unwrap();
            let forwarded: Value = serde_json::from_slice(&report.body).unwrap();
            let actual = forwarded.pointer(path).unwrap();
            assert_eq!(actual["allOf"][0]["$ref"], reference, "{protocol:?}");
            assert_ne!(actual["allOf"][1]["$ref"], missing, "{protocol:?}");
            assert_ne!(actual["allOf"][2]["$ref"], malformed, "{protocol:?}");
            assert_ne!(actual["allOf"][3]["$ref"], secret_ref, "{protocol:?}");
            assert_ne!(actual["allOf"][4]["$ref"], invalid_utf8, "{protocol:?}");
            assert_eq!(
                actual["allOf"][5]["$ref"], encoded_separator,
                "{protocol:?}"
            );
            assert_ne!(actual["allOf"][6]["$ref"], invalid_tilde, "{protocol:?}");
            assert_ne!(actual["allOf"][7]["$ref"], trailing_tilde, "{protocol:?}");
            assert_ne!(
                actual["allOf"][8]["$ref"], encoded_invalid_tilde,
                "{protocol:?}"
            );
            assert_eq!(actual["allOf"][9]["$ref"], valid_tilde, "{protocol:?}");
            assert_eq!(actual["allOf"][10]["$ref"], valid_slash, "{protocol:?}");
            assert_ne!(actual["description"], NAME, "{protocol:?}");
        }
    }

    #[test]
    fn before_request_tokenizes_and_rewrites_model_alias() {
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        // brief 夹具是 br#""#,但 Rust 字节串字面量只允许 ASCII —— 改普通串 .as_bytes(),语义不变
        let body =
            r#"{"model":"kaya/m_1a2b3c4d","messages":[{"role":"user","content":"邮箱 a@b.com"}]}"#
                .as_bytes();
        let BeforeRequestReport {
            body: out, hits, ..
        } = before_request(
            body,
            &mut t,
            ScrubLevel::Balanced,
            "deepseek-v4-flash",
            Protocol::OpenAiChat,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["model"], "deepseek-v4-flash"); // alias 重写,不出网关
        assert!(!out.windows(7).any(|w| w == b"a@b.com")); // 内容已令牌化
        assert!(hits.iter().any(|h| h.category == "email"));
    }

    #[test]
    fn non_json_body_passthrough() {
        let body = b"not json at all";
        assert_eq!(transform_body_strings(body, &mut |s| s.into()), body);
    }

    #[test]
    fn reserialization_is_deterministic_for_cache() {
        // §16-E3:同输入两次 → 逐字节相同
        let body = br#"{"b":1,"a":"x@y.com","c":[1,2]}"#;
        let a = transform_body_strings(body, &mut |s| s.into());
        let b = transform_body_strings(body, &mut |s| s.into());
        assert_eq!(a, b);
    }

    // ─── 媒体逐字节保真 + 超长文本不过熵规则(2026-10-14 Critical-1 起点,
    //     2026-10-26 起由精确媒体校验保证;旧「通用承载键」豁免已删除)────

    /// 真实 PNG 头 + 确定性压缩噪声(xorshift)的 base64 夹具 —— 复审事故的
    /// 同款形态:熵字符类不含 `/`,base64 被切成大量 ≥20 字符段,Strict 档
    /// 旧实现逐段替换为 `kaytok_entropy-string_…`(上游 400 / 图片损毁)。
    fn png_noise_base64(byte_len: usize) -> String {
        use base64::Engine as _;
        let mut bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        while bytes.len() < byte_len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            bytes.push((x & 0xff) as u8);
        }
        base64::engine::general_purpose::STANDARD.encode(&bytes)
    }

    #[test]
    fn base64_image_payload_byte_identical_under_strict() {
        // 小于 ENTROPY_TEXT_CAP 的载荷:只能靠精确媒体校验先 Preserve 活下来
        // (~1.6KB base64;若校验失效,Strict 档熵规则必然吃掉其中若干段,
        // 下方对照分支证明该夹具确有熵命中能力)。
        let b64 = png_noise_base64(1200);
        // Anthropic 形态:`source.data` 是无前缀纯 base64。
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"image","source":{{"type":"base64","media_type":"image/png","data":"{b64}"}}}}]}}]}}"#
        );
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let BeforeRequestReport {
            body: out, hits, ..
        } = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Strict,
            "claude-sonnet-4-5",
            Protocol::Anthropic,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            v["messages"][0]["content"][0]["source"]["data"]
                .as_str()
                .unwrap(),
            b64,
            "Strict 档下 source.data 必须逐字节不变"
        );
        assert!(
            !hits
                .iter()
                .any(|h| h.category == "entropy-string" && h.action == HitAction::Tokenized),
            "二进制承载字段不得记 entropy Tokenized 命中: {hits:?}"
        );
        // OpenAI 形态:`image_url.url` 是 data URL(`;base64,` 标记)。
        let body2 = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"image_url","image_url":{{"url":"data:image/png;base64,{b64}"}}}}]}}]}}"#
        );
        let BeforeRequestReport {
            body: out2,
            hits: hits2,
            ..
        } = before_request(
            body2.as_bytes(),
            &mut t,
            ScrubLevel::Strict,
            "gpt-5",
            Protocol::OpenAiChat,
        )
        .unwrap();
        let v2: serde_json::Value = serde_json::from_slice(&out2).unwrap();
        assert_eq!(
            v2["messages"][0]["content"][0]["image_url"]["url"]
                .as_str()
                .unwrap(),
            format!("data:image/png;base64,{b64}"),
            "Strict 档下 image_url data URL 必须逐字节不变"
        );
        assert!(!hits2
            .iter()
            .any(|h| h.category == "entropy-string" && h.action == HitAction::Tokenized));
        // 对照:同一 base64 放进普通文本字段(content)且低于超长上限时,
        // Strict 档熵规则确实命中 —— 上面两个字段存活靠的是承载字段判定,
        // 不是三守卫恰好全灭。
        let body3 =
            format!(r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":"{b64}"}}]}}"#);
        let BeforeRequestReport {
            body: _o3,
            hits: hits3,
            ..
        } = before_request(
            body3.as_bytes(),
            &mut t,
            ScrubLevel::Strict,
            "gpt-5",
            Protocol::OpenAiChat,
        )
        .unwrap();
        assert!(
            hits3
                .iter()
                .any(|h| h.category == "entropy-string" && h.action == HitAction::Tokenized),
            "对照夹具在普通文本字段必须能被熵规则命中(否则回归测试无判别力): {hits3:?}"
        );
    }

    #[test]
    fn openai_image_base64_with_phone_shaped_fragment_stays_byte_identical() {
        let b64 = format!("{}13800138000{}", png_noise_base64(1200), "B".repeat(65));
        let original = format!("data:image/png;base64,{b64}");
        let body = format!(
            r#"{{"model":"kaya/kimi","messages":[{{"role":"user","content":[{{"type":"image_url","image_url":{{"url":"{original}"}}}}]}}]}}"#
        );
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let BeforeRequestReport {
            body: out, hits, ..
        } = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "kimi-k3.1-pro",
            Protocol::OpenAiChat,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        let actual = v["messages"][0]["content"][0]["image_url"]["url"]
            .as_str()
            .unwrap();
        assert_eq!(actual, original);
        assert!(hits.is_empty(), "{hits:?}");
    }

    #[test]
    fn overlong_string_skips_entropy_even_outside_carrier_keys() {
        // 大于 ENTROPY_TEXT_CAP 的字符串在任何字段(含非承载键)都整段跳过
        // 高熵兜底:不 redact 也不 Warned(perf 放大器同案收口 —— 上万段
        // 候选 × 逐段守卫在 MB 级载荷上是纯浪费)。
        let b64 = png_noise_base64(6000); // ~8KB base64 > 4096B 上限
        let body =
            format!(r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":"{b64}"}}]}}"#);
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let BeforeRequestReport {
            body: out, hits, ..
        } = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Strict,
            "gpt-5",
            Protocol::OpenAiChat,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            v["messages"][0]["content"].as_str().unwrap(),
            b64,
            "超长字符串必须逐字节不变"
        );
        assert!(
            !hits.iter().any(|h| h.category == "entropy-string"),
            "超长字符串连 Warned 都不记: {hits:?}"
        );
    }

    #[test]
    fn malformed_carrier_field_still_tokenizes_named_secrets() {
        // 含 `-` 的 payload 不是合法 base64,不享受二进制豁免。
        let body =
            br#"{"model":"kaya/m_1","file":"data:application/octet-stream;base64,sk-ant-api03-abcdef123456abcdef123456ab"}"#;
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let BeforeRequestReport {
            body: out, hits, ..
        } = before_request(body, &mut t, ScrubLevel::Strict, "m", Protocol::OpenAiChat).unwrap();
        assert!(
            hits.iter().any(|h| h.category == "anthropic-key"),
            "畸形载荷仍须过具名规则: {hits:?}"
        );
        assert_ne!(out, body);
    }

    /// 2026-10-26 Task 1(冲突 fail-closed):`token → truth` 不唯一时,
    /// `before_request` 必须以 `Err` 上抛 —— 静默吞掉会让上游收到可能被
    /// 还原成错误真值的内容。
    #[test]
    fn before_request_propagates_token_conflict() {
        let truth = "user-4cwvHrmW@realmail.net";
        let mut probe = Tokenizer::new([3u8; 32], vec![]);
        let (auto_token, _) = probe.tokenize(truth, ScrubLevel::Balanced).unwrap();
        // 用户目标 token 与自动令牌同形 → 运行期同 token 不同 truth。
        let mut t = Tokenizer::new([3u8; 32], vec![("alpha".into(), auto_token)]);
        t.tokenize("alpha", ScrubLevel::Balanced).unwrap();
        let body =
            format!(r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":"{truth}"}}]}}"#);
        let err = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap_err();
        assert_eq!(err, BeforeRequestError::Tokenize(TokenizeError::Conflict));
    }

    #[test]
    fn rejected_inline_media_rolls_back_earlier_token_registration() {
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        t.tokenize("first@realmail.net", ScrubLevel::Balanced)
            .unwrap();
        let existing = t.vault_entries();
        let body = br#"{"model":"kaya/m_1","messages":[{"role":"user","content":[{"type":"text","text":"second@realmail.net"},{"type":"image_url","image_url":{"url":"data:image/png;base64,YWJj"}}]}]}"#;
        let error = before_request(
            body,
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap_err();

        assert!(matches!(error, BeforeRequestError::Media { .. }));
        assert_eq!(t.vault_entries(), existing);

        let valid =
            br#"{"model":"kaya/m_1","messages":[{"role":"user","content":"third@realmail.net"}]}"#;
        before_request(
            valid,
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        assert_eq!(t.vault_len(), 2);
        assert_eq!(t.restore_entries_for_request().unwrap().len(), 1);
    }

    #[test]
    fn request_expansion_counts_repeated_aliases_across_history_fields() {
        let truth = "fixture-name";
        let alias = "replacement-label".repeat(16);
        let mut t = Tokenizer::new([3; 32], vec![(truth.into(), alias.clone())]);
        t.request_expansion_limit = 1300;
        let existing = t
            .tokenize("first@realmail.net", ScrubLevel::Balanced)
            .unwrap()
            .0;
        let existing_entries = t.vault_entries();
        // 两条消息各增长 780 字节，单字段不过界。重复同一映射也必须逐次记账。
        let content = format!("{truth} ").repeat(3);
        let report = before_request(
            &serde_json::to_vec(&serde_json::json!({
                "messages": [
                    {"role": "user", "content": content},
                    {"role": "assistant", "content": content},
                ],
            }))
            .unwrap(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        );
        assert_eq!(
            report.err().map(|err| err.to_string()).as_deref(),
            Some("kaya_gateway_request_expansion_limit"),
        );
        assert_eq!(t.vault_entries(), existing_entries);

        let retry = serde_json::to_vec(&serde_json::json!({
            "messages": [{"role": "user", "content": format!("{existing} {truth}")}],
        }))
        .unwrap();
        let report = before_request(
            &retry,
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        let output: Value = serde_json::from_slice(&report.body).unwrap();
        assert_eq!(
            output["messages"][0]["content"],
            format!("{existing} {alias}")
        );
        let entries = t.restore_entries_for_request().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.contains(&(alias, truth.into())));
        assert!(entries.contains(&(existing, "first@realmail.net".into())));
    }

    #[test]
    fn server_history_reuses_full_restore_snapshot_until_mapping_changes() {
        let mut tokenizer =
            Tokenizer::new([3; 32], vec![("fixture-name".into(), "maskedx".into())]);
        let prepare = |tokenizer: &mut Tokenizer| {
            let mut request =
                serde_json::json!({"previous_response_id": "resp_last", "input": "go"});
            prepare_request_value(
                Some(&mut request),
                tokenizer,
                ScrubLevel::Balanced,
                "m",
                Protocol::OpenAiResponses,
            )
            .unwrap()
            .1
            .into_matcher()
        };
        let first = prepare(&mut tokenizer);
        let second = prepare(&mut tokenizer);
        assert_eq!(tokenizer.full_restore_builds.get(), 1);
        tokenizer
            .set_user_map(vec![("new-name".into(), "maskedx".into())])
            .unwrap();
        let next = prepare(&mut tokenizer);
        assert_eq!(tokenizer.full_restore_builds.get(), 2);
        for (snapshot, expected) in [
            (first, "fixture-name"),
            (second, "fixture-name"),
            (next, "new-name"),
        ] {
            let (restored, counts) =
                crate::gateway::restore::TokenRestorer::restore_document("maskedx", snapshot, 128)
                    .unwrap();
            assert_eq!(restored, expected.as_bytes());
            assert_eq!(counts, vec![("maskedx".into(), 1)]);
        }
    }

    #[test]
    fn replayed_alias_history_does_not_spend_expansion_budget() {
        let alias = "replacement-label".repeat(16);
        let mut t = Tokenizer::new([3; 32], vec![("fixture-name".into(), alias.clone())]);
        t.request_expansion_limit = 1;
        let content = format!("{alias} ").repeat(32);
        let mut value = serde_json::json!({
            "messages": [{"role": "user", "content": content}],
        });
        let (changes, vault) = prepare_request_value(
            Some(&mut value),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        assert_eq!(value["messages"][0]["content"], content);
        assert!(changes.hits.is_empty());
        assert!(
            matches!(vault, RequestRestore::Referenced(entries) if entries == vec![(alias, "fixture-name".into())])
        );
    }

    #[test]
    fn request_expansion_counts_rebuilt_text_carrier_bytes() {
        let mut t = Tokenizer::new(
            [3; 32],
            vec![("name".into(), "abcdefghijklmnopqrst".into())],
        );
        // 原文 4 字节 → 20 字节，base64 载体则从 8 字节增长至 28 字节。
        t.request_expansion_limit = 18;
        let mut value = serde_json::json!({
            "messages": [{"role": "user", "content": [{
                "type": "file",
                "file": {"file_data": "data:text/plain;base64,bmFtZQ=="},
            }]}],
        });
        let result = prepare_request_value(
            Some(&mut value),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        );
        assert!(matches!(
            result,
            Err(BeforeRequestError::Tokenize(
                TokenizeError::RequestExpansionLimit
            ))
        ));
        assert!(t.vault_entries().is_empty());
    }

    #[test]
    fn equal_length_dense_replacements_share_a_request_match_budget() {
        let mut t = Tokenizer::new([3; 32], vec![("fixture".into(), "maskedx".into())]);
        t.request_match_limit = 5;
        let mut value = serde_json::json!({
            "messages": [
                {"role": "user", "content": "fixture fixture fixture"},
                {"role": "user", "content": "fixture fixture fixture"}
            ]
        });
        let result = prepare_request_value(
            Some(&mut value),
            &mut t,
            ScrubLevel::Minimal,
            "m",
            Protocol::OpenAiChat,
        );
        assert!(matches!(
            result,
            Err(BeforeRequestError::Tokenize(
                TokenizeError::RequestMatchLimit
            ))
        ));
        assert!(t.vault_entries().is_empty());
        let mut retry = serde_json::json!({
            "messages": [{"role": "user", "content": "fixture fixture"}]
        });
        let (changes, _) = prepare_request_value(
            Some(&mut retry),
            &mut t,
            ScrubLevel::Minimal,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        assert_eq!(changes.hits.len(), 2);
        assert_eq!(retry["messages"][0]["content"], "maskedx maskedx");
    }

    #[test]
    fn long_repeated_alias_round_trips_through_request_and_response() {
        let alias = "x".repeat(64 * 1024);
        let mut t = Tokenizer::new([3; 32], Vec::new());
        t.set_user_map(vec![
            ("fixture-name".into(), alias.clone()),
            ("another-name".into(), "short-alias".into()),
        ])
        .unwrap();
        let mut request = serde_json::json!({
            "messages": [{"role": "user", "content": "fixture-name another-name"}],
        });
        let (_, vault) = prepare_request_value(
            Some(&mut request),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        let text = request["messages"][0]["content"].as_str().unwrap();
        assert_eq!(text, format!("{alias} short-alias"));
        let (restored, counts) = crate::gateway::restore::TokenRestorer::restore_document(
            text,
            vault.into_matcher(),
            256,
        )
        .unwrap();
        assert_eq!(restored, b"fixture-name another-name");
        assert!(counts.contains(&(alias, 1)));
        assert!(counts.contains(&("short-alias".into(), 1)));
    }

    #[test]
    fn before_request_rejects_user_secret_enclosing_existing_placeholder() {
        let token = "user-iBlhewnh@example.com".to_string();
        let mut t = Tokenizer::new(
            [3u8; 32],
            vec![("user-PR9gG6rA@example.com".to_string(), token.clone())],
        );
        let (_out, _) = t
            .tokenize(
                &"user-oQtPDvWY@example.com".to_string(),
                ScrubLevel::Balanced,
            )
            .unwrap();
        let real = _out;
        let mut t = Tokenizer::new([3u8; 32], vec![(real.clone(), token.clone())]);
        let (_out, _) = t.tokenize(&real, ScrubLevel::Balanced).unwrap();
        assert_eq!(_out, token);
        assert_eq!(t.vault_len(), 1);
        let outer = format!("!{token}?");
        t.set_user_map(vec![(outer.clone(), "user-token".into())])
            .unwrap();
        assert_eq!(t.placeholder_scope().spans(&outer).len(), 1);
        let body =
            format!(r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":"{outer}"}}]}}"#);

        let err = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap_err();

        assert_eq!(
            err,
            BeforeRequestError::Tokenize(TokenizeError::ProtectedSecretOverlap)
        );
    }

    #[test]
    fn restore_scope_contains_only_tokens_referenced_by_this_request() {
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let first = r#"{"model":"kaya/m_1","messages":[{"role":"user","content":"mail user-9zFCwERe@realmail.net"}]}"#;
        let report = before_request(
            first.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        let token = report.hits[0].token.clone().unwrap();
        assert_eq!(t.restore_entries_for_request().unwrap().len(), 1);

        before_request(
            br#"{"model":"kaya/m_1","messages":[{"role":"user","content":"unrelated"}]}"#,
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        assert!(t.restore_entries_for_request().unwrap().is_empty());

        let replay =
            format!(r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":"{token}"}}]}}"#);
        before_request(
            replay.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        assert_eq!(t.restore_entries_for_request().unwrap().len(), 1);
    }

    #[test]
    fn responses_server_history_keeps_restore_mappings_available() {
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        before_request(
            br#"{"model":"kaya/m_1","input":"mail user-9zFCwERe@realmail.net"}"#,
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiResponses,
        )
        .unwrap();
        before_request(
            br#"{"model":"kaya/m_1","previous_response_id":"resp_previous","input":"continue"}"#,
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiResponses,
        )
        .unwrap();
        assert_eq!(t.restore_entries_for_request().unwrap().len(), 1);
    }

    #[test]
    fn responses_history_ids_remain_opaque_at_every_level() {
        let previous = "resp_13800138000sk-yEKuO27EB5XXuCbI";
        let conversation = "conv_13800138000sk-yEKuO27EB5XXuCbI";
        for level in [
            ScrubLevel::Minimal,
            ScrubLevel::Balanced,
            ScrubLevel::Strict,
        ] {
            let body = serde_json::json!({
                "model": "kaya/m_1",
                "previous_response_id": previous,
                "conversation": {"id": conversation},
                "input": "continue"
            });
            let mut t = Tokenizer::new([3u8; 32], vec![]);
            let report = before_request(
                body.to_string().as_bytes(),
                &mut t,
                level,
                "m",
                Protocol::OpenAiResponses,
            )
            .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&report.body).unwrap();
            assert_eq!(value["previous_response_id"], previous);
            assert_eq!(value["conversation"]["id"], conversation);
        }
    }

    #[test]
    fn only_valid_conversation_reference_enables_historical_restore() {
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        before_request(
            br#"{"model":"kaya/m_1","input":"mail user-9zFCwERe@realmail.net"}"#,
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiResponses,
        )
        .unwrap();
        for conversation in [
            serde_json::Value::Null,
            serde_json::Value::String(String::new()),
            serde_json::Value::Number(1.into()),
            serde_json::json!({}),
            serde_json::json!({"id": ""}),
        ] {
            let body = serde_json::json!({
                "model": "kaya/m_1",
                "conversation": conversation,
                "input": "continue"
            });
            before_request(
                body.to_string().as_bytes(),
                &mut t,
                ScrubLevel::Minimal,
                "m",
                Protocol::OpenAiResponses,
            )
            .unwrap();
            assert!(t.restore_entries_for_request().unwrap().is_empty());
        }
        before_request(
            br#"{"model":"kaya/m_1","conversation":{"id":"conv_1"},"input":"continue"}"#,
            &mut t,
            ScrubLevel::Minimal,
            "m",
            Protocol::OpenAiResponses,
        )
        .unwrap();
        assert_eq!(t.restore_entries_for_request().unwrap().len(), 1);
    }

    #[test]
    fn historical_token_before_sentence_punctuation_joins_restore_scope() {
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let first = r#"{"model":"kaya/m_1","messages":[{"role":"user","content":"mail user-9zFCwERe@realmail.net"}]}"#;
        let report = before_request(
            first.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        let token = report.hits[0].token.clone().unwrap();
        let replay = serde_json::json!({
            "model": "kaya/m_1",
            "messages": [{"role": "user", "content": format!("{token}.")}]
        });
        before_request(
            replay.to_string().as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        assert_eq!(t.restore_entries_for_request().unwrap().len(), 1);
    }

    #[test]
    fn ordinary_user_token_in_request_joins_restore_scope_without_being_protected() {
        let mut t = Tokenizer::new([3u8; 32], vec![("secret".into(), "prod".into())]);
        before_request(
            br#"{"model":"kaya/m_1","messages":[{"role":"user","content":"prod"}]}"#,
            &mut t,
            ScrubLevel::Minimal,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        let entries = t.restore_entries_for_request().unwrap();
        assert_eq!(entries, vec![("prod".into(), "secret".into())]);
    }

    #[test]
    fn named_secret_in_json_key_is_rejected_instead_of_leaked() {
        let body = r#"{"model":"kaya/m_1","messages":[{"role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"lookup","input":{"sk-yEKuO27EB5XXuCbI":"x"}}]}]}"#;
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let err = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Minimal,
            "m",
            Protocol::Anthropic,
        )
        .unwrap_err();
        assert_eq!(err, BeforeRequestError::ProtocolIntegrity);
    }

    #[test]
    fn signed_thinking_history_is_opaque_at_every_level_without_restore_references() {
        const THOUGHT: &str = "Co-Authored-By: Agent <developer@realmail.net>\nAKIA3l5rMIAii0JCT3Ug project-secret kaytok_history 思考";
        const SIGNATURE: &str = "sig-private-fixture";
        for level in [
            ScrubLevel::Minimal,
            ScrubLevel::Balanced,
            ScrubLevel::Strict,
        ] {
            let mut t = Tokenizer::new(
                [3; 32],
                vec![("project-secret".into(), "kaytok_history".into())],
            );
            let body = serde_json::json!({"model":"kaya/m", "messages":[{
                "role":"assistant", "content":[{
                    "type":"thinking", "thinking":THOUGHT, "signature":SIGNATURE
                }]
            }]});
            let report = before_request(
                &serde_json::to_vec(&body).unwrap(),
                &mut t,
                level,
                "m",
                Protocol::Anthropic,
            )
            .expect("合法历史思考正文与签名必须原样上行");
            let value: Value = serde_json::from_slice(&report.body).unwrap();
            assert_eq!(value["messages"][0]["content"][0]["thinking"], THOUGHT);
            assert_eq!(value["messages"][0]["content"][0]["signature"], SIGNATURE);
            assert!(report.hits.is_empty(), "opaque 正文不产生隐私明细");
            assert_eq!(report.existing_placeholders, 0);
            assert!(t.restore_entries_for_request().unwrap().is_empty());
        }
    }

    #[test]
    fn signed_thinking_history_does_not_exempt_sensitive_json_keys() {
        let body = serde_json::json!({"messages":[{"role":"assistant", "content":[{
            "type":"thinking", "thinking":"unchanged", "signature":"sig",
            "sk-yEKuO27EB5XXuCbI":"value"
        }]}]});
        let mut t = Tokenizer::new([3; 32], vec![]);
        let err = before_request(
            &serde_json::to_vec(&body).unwrap(),
            &mut t,
            ScrubLevel::Minimal,
            "m",
            Protocol::Anthropic,
        )
        .unwrap_err();
        assert_eq!(err, BeforeRequestError::ProtocolIntegrity);
    }

    #[test]
    fn signed_thinking_integrity_has_zero_content_diagnostic() {
        const SECRET: &str = "AKIArnHTZ1ZDgkxjo4i7";
        let body = serde_json::json!({"model":"kaya/m_1","messages":[{
            "role":"assistant","content":[{
                "type":"thinking","thinking":{"value":SECRET},"signature":"sig-private-fixture"
            }]
        }]});
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let err = before_request(
            body.to_string().as_bytes(),
            &mut t,
            ScrubLevel::Strict,
            "m",
            Protocol::Anthropic,
        )
        .unwrap_err();
        let BeforeRequestError::SignedThinkingIntegrity(diagnostic) = err else {
            panic!("签名拒绝必须携带零内容诊断: {err:?}");
        };
        assert_eq!(diagnostic.field_path, "/messages/0/content/0/thinking");
        assert_eq!(diagnostic.content_kind, "signed_thinking");
        assert_eq!(diagnostic.category, "aws-access-key");
        assert_eq!(diagnostic.action, "tokenized");
        assert_eq!(diagnostic.decision_reason, "named_secret_tokenized");
        let debug = format!("{diagnostic:?}");
        assert!(!debug.contains(SECRET));
        assert!(!debug.contains("sig-private-fixture"));
    }

    #[test]
    fn signed_thinking_diagnostic_uses_only_the_fixed_protocol_path() {
        const SECRET: &str = "AKIArnHTZ1ZDgkxjo4i7";
        const CUSTOM_KEY: &str = "customer-controlled-key";
        let body = serde_json::json!({"model":"kaya/m_1","messages":[{
            "role":"assistant","content":[{
                "type":"thinking","thinking":{CUSTOM_KEY:SECRET},"signature":"sig-private-fixture"
            }]
        }]});
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let err = before_request(
            body.to_string().as_bytes(),
            &mut t,
            ScrubLevel::Strict,
            "m",
            Protocol::Anthropic,
        )
        .unwrap_err();
        let BeforeRequestError::SignedThinkingIntegrity(diagnostic) = err else {
            panic!("异常结构仍需扫描并保持签名完整性拒绝: {err:?}");
        };
        assert_eq!(diagnostic.field_path, "/messages/0/content/0/thinking");
        assert!(!format!("{diagnostic:?}").contains(CUSTOM_KEY));
        assert!(!format!("{diagnostic:?}").contains(SECRET));
    }

    #[test]
    fn unchanged_text_media_counts_as_preserved() {
        use base64::Engine as _;
        let inner = "hello world 你好";
        let encoded = base64::engine::general_purpose::STANDARD.encode(inner.as_bytes());
        let url = format!("data:text/plain;base64,{encoded}");
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"file","file":{{"file_data":"{url}","filename":"a.txt"}}}}]}}]}}"#
        );
        let mut t = Tokenizer::new([3u8; 32], vec![]);

        let report = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();

        assert!(report.hits.is_empty(), "{report:?}");
        assert_eq!(report.media_preserved, 1);
    }

    /// 2026-10-26 fix round 1(Important-2):**生产路径**(`before_request`)
    /// 的既有占位符作用域按映射代际复用 —— 重复请求不重建自动机;映射变化
    /// 后必须重建(绝不用陈旧作用域)。
    #[test]
    fn before_request_reuses_placeholder_scope_across_requests() {
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let body = r#"{"model":"kaya/m_1","messages":[{"role":"user","content":"mail user-DysEQiG1@realmail.net"}]}"#
            .as_bytes();
        before_request(
            body,
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        let builds = t.scope_build_count();
        assert_eq!(builds, 1, "首次请求构建一次作用域");
        // 第二次请求:第一次请求登记了新令牌 → 映射代际变化 → 必须重建
        // (**绝不用陈旧作用域**:新登记的令牌要能被保护)。
        before_request(
            body,
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        assert_eq!(t.scope_build_count(), builds + 1, "映射变化后必须重建");
        // 第三次请求:映射未变(同一真值 → 同一令牌 → vault 不变)→ 复用作用域
        before_request(
            body,
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        assert_eq!(t.scope_build_count(), builds + 1, "重复请求不得重建作用域");
        assert!(t.scope_cache_hit_count() >= 1);
        // 映射变化(新真值 → 新令牌)→ 必须重建
        let body2 = br#"{"model":"kaya/m_1","messages":[{"role":"user","content":"key sk-2uoAWwbWX6rmjcA4"}]}"#;
        before_request(
            body2,
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        assert!(t.scope_build_count() > builds, "映射更新后必须重建作用域");
    }

    // ─── 2026-10-26 Task 4(spec §9):端到端数值精度与公开夹具 ────────────

    /// 散文字段(user message content)跑 `before_request` 的便捷封装。
    fn run_prose(content: &str, level: ScrubLevel) -> (String, Vec<TokenHit>) {
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":"{content}"}}]}}"#
        );
        let BeforeRequestReport {
            body: out, hits, ..
        } = before_request(body.as_bytes(), &mut t, level, "m", Protocol::OpenAiChat).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        (
            v["messages"][0]["content"].as_str().unwrap().to_string(),
            hits,
        )
    }

    /// spec §9 端到端:合法 PII 保护不退化;epoch-ms / 低置信 id-cn /
    /// 公开夹具(测试卡 + RFC 文档域名)不令牌化;非 Luhn 数字串不命中。
    /// 数字夹具由脚本生成并经算法镜像复核(长数字串不手工转录)。
    #[test]
    fn before_request_numeric_precision_and_public_fixtures() {
        // brief 固定合法身份证(校验位 + 日期双合法)。
        const VALID_ID: &str = "11010519491231002X";
        // 合法日期 + 错误校验位 + 非 Luhn 的 18 位(隔离 id-cn 单机制)。
        const BAD_ID_18: &str = "110101199003077710";
        // 17 / 19 位非标形态(非 Luhn)。
        const ID_17: &str = "11010119900307120";
        const ID_19: &str = "1101011990030712340";
        // 13 位、范围内、Luhn 合法的 epoch-ms(裸值不过 Luhn,规则层不命中,
        // 必须用 Luhn 合法变体才能走到动作层的 epoch 排除)。
        const EPOCH_LUHN: &str = "1761460000009";
        // brief:非 Luhn 的 16 位数字串不命中 credit-card。
        const NOT_LUHN: &str = "4111111111111112";
        // Luhn 合法、非 epoch、非夹具的普通卡号。
        const OTHER_CARD: &str = "3226866589277637";

        // 1. 合法身份证 → ValidatedPii:Prose Balanced 令牌化(保护不退化)。
        let (out, hits) = run_prose(&format!("证件 {VALID_ID}"), ScrubLevel::Balanced);
        assert!(!out.contains(VALID_ID), "合法身份证必须令牌化: {out}");
        let h = hits.iter().find(|h| h.category == "id-cn").unwrap();
        assert_eq!(h.action, HitAction::Tokenized);
        assert_eq!(h.confidence, MatchConfidence::ValidatedPii);

        // 2. 低置信 id-cn(校验位错 / 17 位 / 19 位):Prose Balanced 仅
        //    Warned(原文保留),Strict 令牌化(spec §9.2)。
        for cand in [BAD_ID_18, ID_17, ID_19] {
            let (out, hits) = run_prose(&format!("号码 {cand}"), ScrubLevel::Balanced);
            assert!(out.contains(cand), "低置信 id-cn 在 Balanced 保留: {out}");
            let h = hits.iter().find(|h| h.category == "id-cn").unwrap();
            assert_eq!(h.action, HitAction::Warned, "{cand}");
            assert_eq!(h.confidence, MatchConfidence::PatternPii, "{cand}");
            assert_eq!(h.decision_reason, "prose_low_confidence_id_cn_observed");
            let (out, hits) = run_prose(&format!("号码 {cand}"), ScrubLevel::Strict);
            assert!(!out.contains(cand), "Strict 令牌化: {out}");
            assert!(hits
                .iter()
                .any(|h| h.category == "id-cn" && h.action == HitAction::Tokenized));
        }

        // 3. epoch-ms(Luhn 合法变体):命中 credit-card 规则但被 epoch
        //    排除 —— 保留原文,记 Warned + epoch_ms_excluded。
        let (out, hits) = run_prose(&format!("时间 {EPOCH_LUHN}"), ScrubLevel::Balanced);
        assert!(out.contains(EPOCH_LUHN), "epoch-ms 保留: {out}");
        let h = hits.iter().find(|h| h.category == "credit-card").unwrap();
        assert_eq!(h.action, HitAction::Warned);
        assert_eq!(h.decision_reason, "epoch_ms_excluded");

        // 4. 公开支付测试卡:精确常量豁免,保留原文、不记命中。
        for card in crate::gateway::action::PUBLIC_PAYMENT_TEST_CARDS {
            let (out, hits) = run_prose(&format!("卡号 {card}"), ScrubLevel::Strict);
            assert!(out.contains(card), "公开测试卡保留: {out}");
            assert!(
                !hits.iter().any(|h| h.category == "credit-card"),
                "公开测试卡不记命中: {hits:?}"
            );
        }

        // 5. 非 Luhn 的 16 位数字串:credit-card 规则层就不命中。
        let (out, hits) = run_prose(&format!("序号 {NOT_LUHN}"), ScrubLevel::Strict);
        assert!(out.contains(NOT_LUHN), "非 Luhn 数字串保留: {out}");
        assert!(!hits.iter().any(|h| h.category == "credit-card"));

        // 6. 公开文档域名邮箱保留(不记命中);普通邮箱不连带豁免。
        for ok in ["user-ptgUzEjf@example.com", "user-ebzJ6sZW@example.net"] {
            let (out, hits) = run_prose(&format!("邮箱 {ok}"), ScrubLevel::Strict);
            assert!(out.contains(ok), "夹具邮箱保留: {out}");
            assert!(!hits.iter().any(|h| h.category == "email"), "{hits:?}");
        }
        let (out, hits) = run_prose("邮箱 user-doHIxrXl@realmail.net", ScrubLevel::Balanced);
        assert!(
            !out.contains("user-doHIxrXl@realmail.net"),
            "普通邮箱仍令牌化: {out}"
        );
        assert!(hits
            .iter()
            .any(|h| h.category == "email" && h.action == HitAction::Tokenized));

        // 7. 其它 Luhn 合法卡号:ValidatedPii,照常令牌化。
        let (out, hits) = run_prose(&format!("卡号 {OTHER_CARD}"), ScrubLevel::Balanced);
        assert!(!out.contains(OTHER_CARD), "普通卡号令牌化: {out}");
        let h = hits.iter().find(|h| h.category == "credit-card").unwrap();
        assert_eq!(h.action, HitAction::Tokenized);
        assert_eq!(h.confidence, MatchConfidence::ValidatedPii);
    }

    // ─── Phase 1.6(spec §18.3/§18.4):alias 提取 + 按请求选路 + /v1/models ────

    #[test]
    fn extract_alias_matrix() {
        assert_eq!(
            extract_model_alias(br#"{"model":"kaya/m_aaaa0001","messages":[]}"#),
            Some("m_aaaa0001".to_string())
        );
        assert_eq!(
            extract_model_alias(br#"{"model":"deepseek-v4-flash"}"#),
            None
        );
        assert_eq!(extract_model_alias(b"not json"), None);
        assert_eq!(extract_model_alias(br#"{"messages":[]}"#), None);
        assert_eq!(
            extract_model_alias(br#"{"model":"kaya/"}"#),
            Some(String::new())
        ); // 畸形
        assert_eq!(extract_model_alias(br#"{"model":42}"#), None);
    }

    #[test]
    fn extract_alias_strips_context_suffix() {
        // claude-code 可能把别名带 context 变体后缀出站(kaya/deepseek[1m]),
        // 剥掉尾部 [...] 段后按裸别名精确匹配。
        let body = br#"{"model":"kaya/deepseek[1m]"}"#;
        assert_eq!(extract_model_alias(body).as_deref(), Some("deepseek"));
        // 非 kaya 前缀不动
        let body = br#"{"model":"gpt-5[1m]"}"#;
        assert_eq!(extract_model_alias(body), None);
        // 裸别名不受影响
        let body = br#"{"model":"kaya/deepseek"}"#;
        assert_eq!(extract_model_alias(body).as_deref(), Some("deepseek"));
        // 未闭合括号不剥(保守)
        let body = br#"{"model":"kaya/deepseek[1m"}"#;
        assert_eq!(extract_model_alias(body).as_deref(), Some("deepseek[1m"));
    }

    /// Task 9 fixture:目录行(v2 形状,key = `<provider_id>:<model_id>`)。
    /// 2026-10-19 Task 3:切片按**精确协议**落 `routes` map(协议取自每条
    /// EntryRoute 的 `protocol` 字段)。
    fn row(
        provider_id: &str,
        model_id: &str,
        slug: Option<&str>,
        legacy_entry_id: Option<&str>,
        routes: Vec<EntryRoute>,
    ) -> (String, CatalogEntry) {
        let mut map = BTreeMap::new();
        for r in routes {
            let proto = r.protocol.expect("测试夹具路由必须携带 protocol");
            map.insert(proto, r);
        }
        (
            format!("{provider_id}:{model_id}"),
            CatalogEntry {
                provider_id: provider_id.into(),
                model_id: model_id.into(),
                provider_name: provider_id.into(),
                display_name: format!("{provider_id} ({model_id})"),
                slug: slug.map(str::to_string),
                legacy_entry_id: legacy_entry_id.map(str::to_string),
                routes: map,
            },
        )
    }

    fn slice(model: &str, proto: Protocol) -> EntryRoute {
        EntryRoute {
            model: model.into(),
            protocol: Some(proto),
            ..EntryRoute::default()
        }
    }

    fn mk_bound(alias: &str, proto: Protocol) -> EntryRoute {
        EntryRoute {
            route_id: "p_bound01:m-real".into(),
            alias: alias.into(),
            model: "m-real".into(),
            protocol: Some(proto),
            ..EntryRoute::default()
        }
    }

    #[test]
    fn resolve_alias_route_matrix() {
        let bound = mk_bound("m_bound01", Protocol::OpenAiChat);
        let catalog = HashMap::from([
            row(
                "p_other01",
                "other-model",
                None,
                Some("m_other01"),
                vec![slice("other-model", Protocol::OpenAiChat)],
            ),
            row(
                "p_anthro01",
                "anthro-model",
                None,
                Some("m_anthro01"),
                vec![slice("anthro-model", Protocol::Anthropic)],
            ),
        ]);
        // 裸模型名(无 kaya/ 前缀)→ RejectUnmanaged(Task 3 fail-closed)
        assert!(matches!(
            resolve_alias_route(
                &bound,
                &catalog,
                br#"{"model":"plain"}"#,
                Protocol::OpenAiChat
            ),
            AliasResolution::RejectUnmanaged
        ));
        // 绑定路由自身别名 → Bound
        assert!(matches!(
            resolve_alias_route(
                &bound,
                &catalog,
                br#"{"model":"kaya/m_bound01"}"#,
                Protocol::OpenAiChat
            ),
            AliasResolution::Bound
        ));
        // legacy 别名精确命中同协议目录行 → Catalog
        match resolve_alias_route(
            &bound,
            &catalog,
            br#"{"model":"kaya/m_other01"}"#,
            Protocol::OpenAiChat,
        ) {
            AliasResolution::Catalog(r) => assert_eq!(r.model, "other-model"),
            _ => panic!("应命中目录路由"),
        }
        // 命中行无本协议切片 → RejectProtocol
        assert!(matches!(
            resolve_alias_route(
                &bound,
                &catalog,
                br#"{"model":"kaya/m_anthro01"}"#,
                Protocol::OpenAiChat
            ),
            AliasResolution::RejectProtocol
        ));
        // 未知 / 畸形 → RejectUnknown
        assert!(matches!(
            resolve_alias_route(
                &bound,
                &catalog,
                br#"{"model":"kaya/m_ghost99"}"#,
                Protocol::OpenAiChat
            ),
            AliasResolution::RejectUnknown
        ));
        assert!(matches!(
            resolve_alias_route(
                &bound,
                &catalog,
                br#"{"model":"kaya/"}"#,
                Protocol::OpenAiChat
            ),
            AliasResolution::RejectUnknown
        ));
    }

    /// Task 3 fail-closed 语义:裸模型名(非 `kaya/` 别名)一律
    /// RejectUnmanaged —— 网关只接受别名;别名存在但入站协议无对应切片 →
    /// RejectProtocol(协议精确,不再按族代偿);同协议命中才 Catalog。
    #[test]
    fn resolve_alias_route_rejects_raw_model_and_protocol_mismatch() {
        let bound = mk_bound("bound", Protocol::OpenAiChat);
        let catalog = HashMap::from([row(
            "p_other01",
            "other-model",
            Some("other"),
            None,
            vec![slice("other-model", Protocol::OpenAiResponses)],
        )]);
        // 裸模型名 → RejectUnmanaged
        assert!(matches!(
            resolve_alias_route(
                &bound,
                &catalog,
                br#"{"model":"gpt-5.5"}"#,
                Protocol::OpenAiChat
            ),
            AliasResolution::RejectUnmanaged
        ));
        // 非字符串 model 同判 RejectUnmanaged
        assert!(matches!(
            resolve_alias_route(&bound, &catalog, br#"{"model":42}"#, Protocol::OpenAiChat),
            AliasResolution::RejectUnmanaged
        ));
        // 别名在目录,但入站协议(chat)无切片 → RejectProtocol
        assert!(matches!(
            resolve_alias_route(
                &bound,
                &catalog,
                br#"{"model":"kaya/other"}"#,
                Protocol::OpenAiChat
            ),
            AliasResolution::RejectProtocol
        ));
        // 同别名换 responses 入站 → 精确命中
        match resolve_alias_route(
            &bound,
            &catalog,
            br#"{"model":"kaya/other"}"#,
            Protocol::OpenAiResponses,
        ) {
            AliasResolution::Catalog(r) => assert_eq!(r.model, "other-model"),
            other => panic!("responses 入站应精确命中: {other:?}"),
        }
    }

    /// body 无 `model` 字段(非 JSON / 非 object / 缺键)→ Bound;
    /// 有 `model` 键但非 `kaya/` 别名 → RejectUnmanaged(Task 3)。
    #[test]
    fn resolve_alias_route_bound_only_when_model_field_absent() {
        let bound = mk_bound("bound", Protocol::OpenAiChat);
        let catalog = HashMap::new();
        for body in [
            br#"{"messages":[]}"#.as_slice(),
            b"not json".as_slice(),
            br#"[]"#.as_slice(),
        ] {
            assert!(
                matches!(
                    resolve_alias_route(&bound, &catalog, body, Protocol::OpenAiChat),
                    AliasResolution::Bound
                ),
                "无 model 字段应走 Bound: {body:?}"
            );
        }
        assert!(matches!(
            resolve_alias_route(&bound, &catalog, br#"{"model":null}"#, Protocol::OpenAiChat),
            AliasResolution::RejectUnmanaged
        ));
    }

    #[test]
    fn resolve_alias_route_accepts_slug_and_legacy_entry_id() {
        let bound = mk_bound("m_0000d001", Protocol::OpenAiChat);
        let catalog = HashMap::from([row(
            "p_0000d002",
            "glm-4.6",
            Some("glm-4-6"),
            Some("m_0000d002"),
            vec![slice("glm-4.6", Protocol::OpenAiChat)],
        )]);
        // slug 命中(模型级别名形态)
        match resolve_alias_route(
            &bound,
            &catalog,
            br#"{"model":"kaya/glm-4-6"}"#,
            Protocol::OpenAiChat,
        ) {
            AliasResolution::Catalog(r) => assert_eq!(r.model, "glm-4.6"),
            _ => panic!("slug 应命中目录路由"),
        }
        // legacy_entry_id 命中(老 kaya/<m_id> 永久兼容)
        match resolve_alias_route(
            &bound,
            &catalog,
            br#"{"model":"kaya/m_0000d002"}"#,
            Protocol::OpenAiChat,
        ) {
            AliasResolution::Catalog(r) => assert_eq!(r.model, "glm-4.6"),
            _ => panic!("legacy 别名应命中目录路由"),
        }
        // 未知仍拒
        assert!(matches!(
            resolve_alias_route(
                &bound,
                &catalog,
                br#"{"model":"kaya/nope"}"#,
                Protocol::OpenAiChat
            ),
            AliasResolution::RejectUnknown
        ));
        // slug 命中的行无本协议切片 → RejectProtocol(与 legacy 路径同口径)
        let bound_anthro = mk_bound("m_0000d009", Protocol::Anthropic);
        assert!(matches!(
            resolve_alias_route(
                &bound_anthro,
                &catalog,
                br#"{"model":"kaya/glm-4-6"}"#,
                Protocol::Anthropic
            ),
            AliasResolution::RejectProtocol
        ));
        // legacy 命中但本协议无切片 → 同口径 RejectProtocol
        assert!(matches!(
            resolve_alias_route(
                &bound_anthro,
                &catalog,
                br#"{"model":"kaya/m_0000d002"}"#,
                Protocol::Anthropic
            ),
            AliasResolution::RejectProtocol
        ));
    }

    /// Task 9 brief 测试 4(2026-10-19 Task 3 精确协议化):多 model 共享
    /// provider 级 legacy_entry_id 时,legacy 别名命中按**入站协议**分流
    /// (该协议有切片的行才候选);同协议多条 → RejectAmbiguous fail-closed。
    #[test]
    fn resolve_alias_route_legacy_hit_splits_by_protocol() {
        // 迁移形态 provider:legacy_entry_id = m_legacy1,两个启用模型分别
        // 服务 anthropic / openai-chat 协议。
        let catalog = HashMap::from([
            row(
                "p_legacy1",
                "claude-sonnet-4-5",
                None,
                Some("m_legacy1"),
                vec![slice("claude-sonnet-4-5", Protocol::Anthropic)],
            ),
            row(
                "p_legacy1",
                "deepseek-v4-flash",
                None,
                Some("m_legacy1"),
                vec![slice("deepseek-v4-flash", Protocol::OpenAiChat)],
            ),
        ]);
        let bound_openai = mk_bound("m_bound01", Protocol::OpenAiChat);
        let bound_anthro = mk_bound("m_bound02", Protocol::Anthropic);
        // openai-chat 入站 → 命中 chat 切片行
        match resolve_alias_route(
            &bound_openai,
            &catalog,
            br#"{"model":"kaya/m_legacy1"}"#,
            Protocol::OpenAiChat,
        ) {
            AliasResolution::Catalog(r) => assert_eq!(r.model, "deepseek-v4-flash"),
            _ => panic!("chat 请求应分流到 chat 模型"),
        }
        // anthropic 入站 → 命中 anthropic 切片行
        match resolve_alias_route(
            &bound_anthro,
            &catalog,
            br#"{"model":"kaya/m_legacy1"}"#,
            Protocol::Anthropic,
        ) {
            AliasResolution::Catalog(r) => assert_eq!(r.model, "claude-sonnet-4-5"),
            _ => panic!("anthropic 请求应分流到 anthropic 模型"),
        }
        // 同协议再补一条 → 歧义 fail-closed(不随机挑一条)
        let mut catalog = catalog;
        let (k, r) = row(
            "p_legacy1",
            "gpt-5",
            None,
            Some("m_legacy1"),
            vec![slice("gpt-5", Protocol::OpenAiChat)],
        );
        catalog.insert(k, r);
        assert!(matches!(
            resolve_alias_route(
                &bound_openai,
                &catalog,
                br#"{"model":"kaya/m_legacy1"}"#,
                Protocol::OpenAiChat
            ),
            AliasResolution::RejectAmbiguous
        ));
        // anthropic 仍恰好一条,不受 chat 歧义影响
        assert!(matches!(
            resolve_alias_route(
                &bound_anthro,
                &catalog,
                br#"{"model":"kaya/m_legacy1"}"#,
                Protocol::Anthropic
            ),
            AliasResolution::Catalog(_)
        ));
    }

    #[test]
    fn resolve_alias_route_slug_ambiguity_filtered_by_protocol() {
        // 跨协议同名 slug(防御:v2 库侧 slug 全库唯一,此场景只应来自手改
        // 库文件):按**入站协议**精确过滤后恰好一条 → 命中;同协议多条 →
        // RejectAmbiguous fail-closed(不随机挑一条;语义区别于「别名不在
        // 目录」的 RejectUnknown,server 层据此分 reason 记日志)。
        let mut catalog = HashMap::from([
            row(
                "p_anthro01",
                "ds-anthropic",
                Some("deepseek"),
                None,
                vec![slice("ds-anthropic", Protocol::Anthropic)],
            ),
            row(
                "p_chat01",
                "ds-chat",
                Some("deepseek"),
                None,
                vec![slice("ds-chat", Protocol::OpenAiChat)],
            ),
            row(
                "p_resp01",
                "ds-responses",
                Some("deepseek"),
                None,
                vec![slice("ds-responses", Protocol::OpenAiResponses)],
            ),
        ]);
        // chat 入站 → 跨协议歧义按协议过滤后命中 chat-only 行
        let bound_openai = mk_bound("m_bound01", Protocol::OpenAiChat);
        match resolve_alias_route(
            &bound_openai,
            &catalog,
            br#"{"model":"kaya/deepseek"}"#,
            Protocol::OpenAiChat,
        ) {
            AliasResolution::Catalog(r) => assert_eq!(r.model, "ds-chat"),
            _ => panic!("按协议过滤后应命中 chat-only 行"),
        }
        // responses 入站 → 命中 responses-only 行(与 chat 不互相代偿)
        match resolve_alias_route(
            &bound_openai,
            &catalog,
            br#"{"model":"kaya/deepseek"}"#,
            Protocol::OpenAiResponses,
        ) {
            AliasResolution::Catalog(r) => assert_eq!(r.model, "ds-responses"),
            _ => panic!("responses 入站应命中 responses-only 行"),
        }
        // anthropic 入站 → 命中 anthropic-only 行
        let bound_anthro = mk_bound("m_bound02", Protocol::Anthropic);
        match resolve_alias_route(
            &bound_anthro,
            &catalog,
            br#"{"model":"kaya/deepseek"}"#,
            Protocol::Anthropic,
        ) {
            AliasResolution::Catalog(r) => assert_eq!(r.model, "ds-anthropic"),
            _ => panic!("anthropic 入站应命中 anthropic-only 行"),
        }
        // 再加一条 chat 同 slug 行 → chat 歧义 fail-closed
        let (k, r) = row(
            "p_chat02",
            "ds-chat-2",
            Some("deepseek"),
            None,
            vec![slice("ds-chat-2", Protocol::OpenAiChat)],
        );
        catalog.insert(k, r);
        assert!(matches!(
            resolve_alias_route(
                &bound_openai,
                &catalog,
                br#"{"model":"kaya/deepseek"}"#,
                Protocol::OpenAiChat
            ),
            AliasResolution::RejectAmbiguous
        ));
        // responses 仍恰好一条,不受 chat 歧义影响
        match resolve_alias_route(
            &bound_openai,
            &catalog,
            br#"{"model":"kaya/deepseek"}"#,
            Protocol::OpenAiResponses,
        ) {
            AliasResolution::Catalog(r) => assert_eq!(r.model, "ds-responses"),
            _ => panic!("异协议歧义不应影响本协议唯一命中"),
        }
    }

    #[test]
    fn resolve_alias_route_bound_alias_beats_catalog_slug_and_legacy() {
        // bound 优先级不变:alias 精确命中 bound.alias 时,即使目录里有行的
        // slug / legacy_entry_id 撞名,也一律走 Bound。
        let bound = mk_bound("m_bound01", Protocol::OpenAiChat);
        let catalog = HashMap::from([
            row(
                "p_other01",
                "other-model",
                Some("m_bound01"),
                None,
                vec![slice("other-model", Protocol::OpenAiChat)],
            ),
            row(
                "p_other02",
                "other-model-2",
                None,
                Some("m_bound01"),
                vec![slice("other-model-2", Protocol::OpenAiChat)],
            ),
        ]);
        assert!(matches!(
            resolve_alias_route(
                &bound,
                &catalog,
                br#"{"model":"kaya/m_bound01"}"#,
                Protocol::OpenAiChat
            ),
            AliasResolution::Bound
        ));
    }

    #[test]
    fn resolve_alias_route_empty_alias_never_matches_default_bound() {
        // 畸形 `kaya/`(空段)不得命中缺省空 alias 的 bound(测试手工构造
        // 的 EntryRoute 没有身份)—— 一律 RejectUnknown。
        let bound = EntryRoute::default();
        let catalog = HashMap::new();
        assert!(matches!(
            resolve_alias_route(
                &bound,
                &catalog,
                br#"{"model":"kaya/"}"#,
                Protocol::OpenAiChat
            ),
            AliasResolution::RejectUnknown
        ));
    }

    /// fix round 1(v1 parity):`kaya/<p_id>` 回退别名对**非绑定** agent
    /// 同样可解析 —— provider_id 精确命中分支(单 model 直接中;多 model
    /// 按入站协议分流;同协议多命中 RejectAmbiguous fail-closed,与
    /// legacy / slug 分支同规则)。
    #[test]
    fn resolve_alias_route_provider_id_hit_resolves_for_unbound_agent() {
        let catalog = HashMap::from([
            // 单 model 全新 provider(legacy_entry_id=None,无 slug):
            // p_id 别名直接命中。
            row(
                "p_solo01",
                "only-model",
                None,
                None,
                vec![slice("only-model", Protocol::OpenAiChat)],
            ),
            // 双 model 全新 provider:两模型分服务两协议。
            row(
                "p_fresh01",
                "ds-chat",
                None,
                None,
                vec![slice("ds-chat", Protocol::OpenAiChat)],
            ),
            row(
                "p_fresh01",
                "ds-claude",
                None,
                None,
                vec![slice("ds-claude", Protocol::Anthropic)],
            ),
        ]);
        let bound_openai = mk_bound("unrelated", Protocol::OpenAiChat);
        let bound_anthro = mk_bound("unrelated-a", Protocol::Anthropic);
        match resolve_alias_route(
            &bound_openai,
            &catalog,
            br#"{"model":"kaya/p_solo01"}"#,
            Protocol::OpenAiChat,
        ) {
            AliasResolution::Catalog(r) => assert_eq!(r.model, "only-model"),
            _ => panic!("单 model provider 的 p_id 别名应直接命中"),
        }
        match resolve_alias_route(
            &bound_openai,
            &catalog,
            br#"{"model":"kaya/p_fresh01"}"#,
            Protocol::OpenAiChat,
        ) {
            AliasResolution::Catalog(r) => assert_eq!(r.model, "ds-chat"),
            _ => panic!("chat 请求应分流到 chat 模型"),
        }
        match resolve_alias_route(
            &bound_anthro,
            &catalog,
            br#"{"model":"kaya/p_fresh01"}"#,
            Protocol::Anthropic,
        ) {
            AliasResolution::Catalog(r) => assert_eq!(r.model, "ds-claude"),
            _ => panic!("anthropic 请求应分流到 anthropic 模型"),
        }
        // 同协议再补一条 → 歧义 fail-closed(不随机挑一条)
        let mut catalog = catalog;
        let (k, r) = row(
            "p_fresh01",
            "ds-chat-2",
            None,
            None,
            vec![slice("ds-chat-2", Protocol::OpenAiChat)],
        );
        catalog.insert(k, r);
        assert!(matches!(
            resolve_alias_route(
                &bound_openai,
                &catalog,
                br#"{"model":"kaya/p_fresh01"}"#,
                Protocol::OpenAiChat
            ),
            AliasResolution::RejectAmbiguous
        ));
        // anthropic 仍恰好一条,不受 chat 歧义影响
        assert!(matches!(
            resolve_alias_route(
                &bound_anthro,
                &catalog,
                br#"{"model":"kaya/p_fresh01"}"#,
                Protocol::Anthropic
            ),
            AliasResolution::Catalog(_)
        ));
    }

    #[test]
    fn resolve_alias_route_provider_id_hit_protocol_reject_and_unknown() {
        // p_id 命中但本协议无切片 → RejectProtocol(与 legacy / slug 同口径);
        // 不存在的 p_id → RejectUnknown。
        let catalog = HashMap::from([row(
            "p_fresh02",
            "m1",
            None,
            None,
            vec![slice("m1", Protocol::Anthropic)],
        )]);
        let bound_openai = mk_bound("unrelated", Protocol::OpenAiChat);
        assert!(matches!(
            resolve_alias_route(
                &bound_openai,
                &catalog,
                br#"{"model":"kaya/p_fresh02"}"#,
                Protocol::OpenAiChat
            ),
            AliasResolution::RejectProtocol
        ));
        assert!(matches!(
            resolve_alias_route(
                &bound_openai,
                &catalog,
                br#"{"model":"kaya/p_ghost99"}"#,
                Protocol::OpenAiChat
            ),
            AliasResolution::RejectUnknown
        ));
    }

    #[test]
    fn models_list_path_matching() {
        assert!(is_models_list_path("/v1/models"));
        assert!(is_models_list_path("/models"));
        assert!(is_models_list_path("/v1/models?limit=1"));
        assert!(!is_models_list_path("/v1/models/kaya/m_x")); // retrieve:见 models_retrieve_id
        assert!(!is_models_list_path("/v1/messages"));
    }

    /// 2026-10-26 Task 5(spec §10.2):`before_request` 升级为报告形态,
    /// 供零内容请求事件记账 —— 既有占位符计数 / 媒体保真计数随报告带出。
    #[test]
    fn before_request_report_collects_placeholders_and_media_counts() {
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        // r1:含邮箱的散文请求 —— 首个请求,尚无既有占位符;model 别名重写。
        let body =
            r#"{"model":"kaya/m_1a2b3c4d","messages":[{"role":"user","content":"邮箱 user-2xBl68hk@example.cn"}]}"#
                .as_bytes();
        let r1 = before_request(
            body,
            &mut t,
            ScrubLevel::Balanced,
            "deepseek-v4-flash",
            Protocol::OpenAiChat,
        )
        .unwrap();
        assert_eq!(r1.existing_placeholders, 0, "首个请求无既有占位符");
        assert_eq!(r1.media_preserved, 0, "无媒体字段");
        let token = r1
            .hits
            .iter()
            .find(|h| h.category == "email")
            .and_then(|h| h.token.clone())
            .expect("邮箱必须产生令牌化命中");
        let v: serde_json::Value = serde_json::from_slice(&r1.body).unwrap();
        assert_eq!(v["model"], "deepseek-v4-flash", "别名重写成真实模型");

        // r2:body 携带 r1 已产出的令牌 —— 既件占位符被保护(原样保留,
        // 不被二次改写),计数进报告。
        let body2 = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":"回执 {token}"}}]}}"#
        );
        let r2 = before_request(
            body2.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap();
        assert!(r2.existing_placeholders >= 1, "{r2:?}");
        let v2: serde_json::Value = serde_json::from_slice(&r2.body).unwrap();
        assert_eq!(
            v2["messages"][0]["content"].as_str().unwrap(),
            format!("回执 {token}"),
            "既有占位符必须原样保留"
        );

        // r3:Anthropic PNG base64(Strict 档)逐字节保真 → media_preserved 计数。
        let b64 = png_noise_base64(1200);
        let body3 = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"image","source":{{"type":"base64","media_type":"image/png","data":"{b64}"}}}}]}}]}}"#
        );
        let r3 = before_request(
            body3.as_bytes(),
            &mut t,
            ScrubLevel::Strict,
            "claude-sonnet-4-5",
            Protocol::Anthropic,
        )
        .unwrap();
        assert_eq!(r3.media_preserved, 1, "{r3:?}");
    }

    /// §5.4(2026-10-19 Task 5):retrieve 的 id 段归一口径 —— 别名含斜杠
    /// (`kaya/<slug>`)按前缀取余段;列表 / 空段 / 其它路径 → None。
    #[test]
    fn models_retrieve_id_matching() {
        assert_eq!(
            models_retrieve_id("/v1/models/kaya/deepseek-v4"),
            Some("kaya/deepseek-v4")
        );
        assert_eq!(
            models_retrieve_id("/models/kaya/deepseek"),
            Some("kaya/deepseek")
        );
        assert_eq!(
            models_retrieve_id("models/kaya/deepseek"),
            Some("kaya/deepseek")
        );
        assert_eq!(
            models_retrieve_id("/v1/models/kaya/deepseek?x=1"),
            Some("kaya/deepseek")
        );
        assert_eq!(models_retrieve_id("/v1/models"), None);
        assert_eq!(models_retrieve_id("/v1/models/"), None);
        assert_eq!(models_retrieve_id("/v1/modelsx/k"), None);
        assert_eq!(models_retrieve_id("/v1/foo/models/k"), None);
    }

    #[test]
    fn classify_path_builtin_chat_is_exact() {
        assert_eq!(
            classify_path("/_kaya/builtin/chat"),
            RouteClass::Content(Protocol::BuiltinChat)
        );
        assert_eq!(
            classify_path("/_kaya/builtin/chat?foo=1#frag"),
            RouteClass::Content(Protocol::BuiltinChat)
        );
        for non_match in [
            "/_kaya/builtin/chat/",
            "/_kaya/builtin/chat/foo",
            "/v1/_kaya/builtin/chat",
            "_kaya/builtin/chat",
            "/_kaya/builtin",
        ] {
            assert_eq!(
                classify_path(non_match),
                RouteClass::Unknown,
                "path must classify as Unknown: {non_match}"
            );
        }
    }

    #[test]
    fn before_request_builtin_chat_preserves_model_omission_and_tokenizes_secret() {
        let mut t = Tokenizer::new([5u8; 32], vec![]);
        let omitted = r#"{"messages":[{"role":"user","content":"secret sk-ant-api03-abcdef123456abcdef123456ab"}]}"#;
        let report_omitted = before_request(
            omitted.as_bytes(),
            &mut t,
            ScrubLevel::Strict,
            "should-not-be-injected",
            Protocol::BuiltinChat,
        )
        .unwrap();
        let v_omitted: serde_json::Value = serde_json::from_slice(&report_omitted.body).unwrap();
        assert!(
            v_omitted.get("model").is_none(),
            "omitted model must stay omitted"
        );
        assert!(
            !v_omitted["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("sk-ant-api03-abcdef123456abcdef123456ab"),
            "secret must be tokenized"
        );
        assert!(report_omitted
            .hits
            .iter()
            .any(|h| h.action == HitAction::Tokenized));

        let explicit = r#"{"model":"deepseek-v4.1-flash-thinking-2026","messages":[{"role":"user","content":"邮箱 a@b.com"}]}"#;
        let report_explicit = before_request(
            explicit.as_bytes(),
            &mut t,
            ScrubLevel::Strict,
            "something-else",
            Protocol::BuiltinChat,
        )
        .unwrap();
        let v_explicit: serde_json::Value = serde_json::from_slice(&report_explicit.body).unwrap();
        assert_eq!(
            v_explicit["model"], "deepseek-v4.1-flash-thinking-2026",
            "verified explicit model must not be overwritten or tokenized"
        );
        assert!(
            !v_explicit["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("a@b.com"),
            "prose PII must still be tokenized under Strict"
        );
    }
}
