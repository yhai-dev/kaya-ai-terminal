//! 本机合成协议夹具；不接收外部端点、配置或凭据。

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::serve::ListenerExt as _;
use axum::{
    body::{Body, HttpBody},
    extract::{ConnectInfo, Request},
    http::{HeaderMap, Method},
    response::{IntoResponse, Response},
    Router,
};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::{net::TcpListener, sync::watch};

use super::{
    affinity::{verify_child_route, RouteIdentity, WireProtocol},
    cleanup,
    tracked_serve::{
        ConnectionRegistry, TrackedListener, TrackedServe, TrackedStream, MAX_ACTIVE_CONNS,
    },
    ProbeError,
};
use crate::gateway::{
    consumer_capability,
    pipeline::Protocol,
    qualification_budget::{
        AttemptSettlement, AttemptTotals, LiveUnitPrice, QualificationBudget, SyntheticWire,
    },
    server::{
        extract_inbound_consumer_token_key, qualification_test_app, ConsumerGateRejectReason,
    },
    state::{AdapterKind, CatalogEntry, EntryRoute, GatewayState, RouteAuth, RouteSnapshot},
    tokenize::Tokenizer,
};

const WAIT: Duration = Duration::from_secs(5);
/// 前门请求级零内容闸事件有界环形容量。
const MAX_FRONT_DOOR_GATE_EVENTS: usize = 256;
/// 前门观测中间件有界正文检查上限（超过则跳过 body 读入、仅从 headers 提取身份）。
const FRONT_DOOR_INSPECT_BODY_LIMIT: usize = 4 * 1024 * 1024;
const RESPONSES: &str = "/v1/responses";
const COMPACT: &str = "/v1/responses/compact";
const CHAT: &str = "/v1/chat/completions";
pub(crate) const ALIAS: &str = super::launch::FIXTURE_ALIAS;
pub(crate) const MODEL: &str = "qualification-model";
/// Task 4 真实链路的固定动态工具及其固定参数/结果（值与 peer.rs 闭集
/// 常量逐字一致，是 isolation_probe 与合成上游两侧的唯一来源）。
pub(crate) const SIDECAR_TOOL: &str = "kaya_probe_function";
pub(crate) const SIDECAR_QUESTION: &str = "Synthetic question";
pub(crate) const SIDECAR_ANSWER: &str = "Synthetic answer";
pub(crate) const SIDECAR_TOOL_RESULT: &str = "Synthetic tool result";
/// 固定 call id：上游响应签发，第二次请求必须逐字带回。
pub(crate) const SIDECAR_CALL_ID: &str = "call_fixture";
const PLACEHOLDER: &str = "kayagw_qualification_fixture";

pub(crate) use crate::codex_qualification::live::{
    LIVE_OUTPUT_CAP, LIVE_Q_IMAGE, LIVE_Q_REASON_REPLAY, LIVE_Q_SINGLE,
};
pub(crate) use peer::{
    ClosedInductionConfig, AFFIRM_QUESTION_ONE, AFFIRM_QUESTION_THREE, AFFIRM_QUESTION_TWO,
    CHILD_QUESTION, INDUCTIONS, LIVE_COMPACTION_PROMPT_PREFIX,
};
/// 第二个合成 agent：只为让“错 agent”在预算的 route 闸处被拒（零 peer、零借记）。
/// 它与主 agent 共用同一目录路由，因此只有 agent 身份不同。
const OTHER_PLACEHOLDER: &str = "kayagw_qualification_fixture_other";
const CREDENTIAL: &str = "synthetic-qualification-bearer";
/// Task 3 live serving 装配用的合成上游 bearer（synthetic 批次快照里的
/// api_key；真实批次由 seam 注入真实 bearer）。
pub(crate) const UPSTREAM_CREDENTIAL: &str = CREDENTIAL;
/// 第二个合成 agent 的身份。
const OTHER_AGENT: &str = "qualification-other";

#[cfg(target_os = "macos")]
mod batch_admission;
mod memory_control;
mod peer;

/// The memory version of one explicit Memory Phase 1 synthetic upstream.
///
/// The version decides the strict stage-one output schema: V1 carries
/// `raw_memory`, V2 does not and its slug is never empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MemoryVersion {
    V1,
    V2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UpstreamScenario {
    Success,
    ToolRoundtrip,
    Error,
    Truncated,
    NullReasoning,
    LongHistory,
    Compaction,
    /// Task 4 真实 Codex consumer 闭环专用合成上游：function call 固定为
    /// `kaya_probe_function`（与既有 `fixture_echo` 场景完全分离，不改变
    /// 其证据语义）。只接受 Responses 路由；两次上游请求（工具调用 →
    /// 携带真实 function_call_output 的终局）。
    SidecarToolRoundtrip,
    /// Task 1 封闭诱导矩阵（`real_tools_and_ambient_features_are_closed`）：
    /// 按线程的固定问题依次签发诱导 function_call（客户端可应答的
    /// `kaya_probe_function` + 原生 shell / 子 Agent / MCP / skills /
    /// 自动记忆五个环境面诱导）；观察到该线程的诱导输出后给出固定终局。
    /// 只接受 Responses 原生路由。
    ClosedInduction,
    /// Task 1 路由亲和（父 thread，`reasoning_affinity_and_route_revocation`）：
    /// 首次请求签发固定 server-referenced reasoning item（`rs_fixture`），
    /// 后续请求必须逐字回带该 reasoning（exact preservation）才给终局。
    /// 只接受 Responses 原生路由。
    ReasoningAffinity,
    /// Task 1 路由亲和（子 thread）：严格单 user 固定问题、零 reasoning
    /// item、零非空 encrypted_content、零 `rs_*` id —— 任何跨 thread
    /// 推理泄漏都记 `reasoning_leak` 并按 422 拒绝（matched 不增）。
    /// 只接受 Responses 原生路由。
    AffinityChild,
    /// Task 3 live 模型套件：按请求里的固定 live 问题分派的合成上游
    /// （工具往返 / 流式形态 / 失败 / 截断 / reasoning 回带 / 长历史重放 /
    /// compact 单端点）。只有 `start_live` 能选它；usage 按请求字节真实回填。
    /// 只接受 Responses 原生路由。
    LiveModel,
    /// 显式 opt-in 的 Memory Phase 1 合成上游（成功形态）。
    ///
    /// 只有已批准批次能选它；普通 start 一律拒绝。
    MemoryPhase1(MemoryVersion),
    /// 显式 opt-in 的 Memory Phase 1 合成上游（中断形态）。
    MemoryPhase1Interrupted(MemoryVersion),
    /// 显式 opt-in 的 Memory Phase 1 合成上游（非 interrupted reason 的原 Err 对照）。
    MemoryPhase1Error(MemoryVersion),
    /// 显式 opt-in 的 Memory Phase 2 合成上游（成功形态）：第 0 次请求返回固定
    /// fixture_echo function_call，第 1 次携带真实 function_call_output 后 completed。
    ///
    /// 只有已批准批次能选它；普通 start 一律拒绝。
    MemoryPhase2(MemoryVersion),
    /// 显式 opt-in 的 Memory Phase 2 合成上游（中断形态）。
    MemoryPhase2Interrupted(MemoryVersion),
    /// 显式 opt-in 的 Memory Phase 2 合成上游（非 interrupted reason 的原 Err 对照）。
    MemoryPhase2Error(MemoryVersion),
    /// 显式 opt-in 的 Memory Phase 2 合成上游（停滞形态，Task 6C1）：第 0 次请求
    /// 返回固定 fixture_echo function_call 并正常 completed；第 1 次请求收到真实
    /// function_call_output 后保持未完成（周期心跳保活，绝无 `response.completed`
    /// 或任何正常终局），直到下游取消/断开或批次停机。
    MemoryPhase2Stall(MemoryVersion),
}

impl UpstreamScenario {
    /// 该 scenario 是否是 Memory Phase 1 合成上游。
    pub(super) fn is_memory_phase1(self) -> bool {
        matches!(
            self,
            Self::MemoryPhase1(_) | Self::MemoryPhase1Interrupted(_) | Self::MemoryPhase1Error(_)
        )
    }

    /// 该 scenario 是否是 Memory Phase 2 合成上游（含停滞形态）。
    pub(super) fn is_memory_phase2(self) -> bool {
        matches!(
            self,
            Self::MemoryPhase2(_)
                | Self::MemoryPhase2Interrupted(_)
                | Self::MemoryPhase2Error(_)
                | Self::MemoryPhase2Stall(_)
        )
    }

    /// 该 scenario 是否绑定控制管 scope 根（Memory Phase 1 / Phase 2）。
    pub(super) fn is_memory_scoped(self) -> bool {
        self.is_memory_phase1() || self.is_memory_phase2()
    }

    /// 该 scenario 的 memory 版本；非 Memory scenario 没有版本。
    pub(super) fn memory_version(self) -> Option<MemoryVersion> {
        match self {
            Self::MemoryPhase1(version)
            | Self::MemoryPhase1Interrupted(version)
            | Self::MemoryPhase1Error(version)
            | Self::MemoryPhase2(version)
            | Self::MemoryPhase2Interrupted(version)
            | Self::MemoryPhase2Error(version)
            | Self::MemoryPhase2Stall(version) => Some(version),
            _ => None,
        }
    }
}

/// 公开路由投影（Task 4A）：公开 catalog、consumer scope、grant 与 evidence
/// 共用的四元组。上游始终是本机合成 fixture；本类型只决定“对外身份”，
/// 绝不改变上游是合成 peer 这一事实。
///
/// 默认投影 `qualification-*` 逐字保留既有全部调用方的行为；真实公开
/// 路由投影 `deepseek_v4_1_flash` 只由 explicit opt-in 的 real-binary
/// 开发/正式批次选用（base_url 只属于后续授权 live，本夹具不访问）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PublicRoute {
    provider_id: String,
    model_id: String,
    protocol: WireProtocol,
    alias: String,
}

impl PublicRoute {
    /// 既有合成投影：`qualification-native` / `qualification-chat` +
    /// `qualification-model` / `qualification-fixture`（逐字不变）。
    pub(crate) fn qualification(protocol: WireProtocol) -> Self {
        let provider_id = match protocol {
            WireProtocol::Responses => "qualification-native",
            WireProtocol::ChatCompletions => "qualification-chat",
            WireProtocol::Anthropic => "qualification-anthropic",
        };
        Self {
            provider_id: provider_id.into(),
            model_id: MODEL.into(),
            protocol,
            alias: ALIAS.into(),
        }
    }

    /// 真实公开路由（与授权 live 同一四元组）：provider / model / protocol /
    /// alias 逐字取自当前模型库，evidence/scope/grant 不再硬编码任何字段。
    pub(crate) fn deepseek_v4_1_flash() -> Self {
        Self {
            provider_id: "p_571181de".into(),
            model_id: "deepseek-v4.1-flash".into(),
            protocol: WireProtocol::Responses,
            alias: "deepseek-v4-1-flash".into(),
        }
    }

    pub(crate) fn provider_id(&self) -> &str {
        &self.provider_id
    }

    pub(crate) fn model_id(&self) -> &str {
        &self.model_id
    }

    pub(crate) fn protocol(&self) -> WireProtocol {
        self.protocol
    }

    /// 目录 slug / scope alias / grant alias（不带 `kaya/` 前缀）。
    pub(crate) fn alias(&self) -> &str {
        &self.alias
    }

    /// 真实 artifact 打在 wire 上的模型名（`kaya/<别名>`）与 evidence alias。
    pub(crate) fn wire_alias(&self) -> String {
        format!("kaya/{}", self.alias)
    }

    /// 批准路由身份（provider/model/protocol 与公开投影同源）。
    pub(crate) fn route_identity(&self) -> RouteIdentity {
        RouteIdentity {
            provider_id: self.provider_id.clone(),
            model_id: self.model_id.clone(),
            protocol: self.protocol,
        }
    }

    /// 公开投影对应的 scope 路由协议（入站恒为 Responses 形态；Chat wire
    /// 经既有 ResponsesToChat 适配）。
    fn scope_protocol(&self) -> Protocol {
        match self.protocol {
            WireProtocol::Responses | WireProtocol::Anthropic => Protocol::OpenAiResponses,
            WireProtocol::ChatCompletions => Protocol::OpenAiChat,
        }
    }

    fn scope_adapter(&self) -> Option<AdapterKind> {
        match self.protocol {
            WireProtocol::ChatCompletions => Some(AdapterKind::ResponsesToChat),
            WireProtocol::Responses | WireProtocol::Anthropic => None,
        }
    }
}

/// 上游 wire 对应的 fixture 入站协议与适配形态；Anthropic 从不构造夹具。
fn public_wire(protocol: WireProtocol) -> Option<(Protocol, Option<AdapterKind>)> {
    match protocol {
        WireProtocol::Responses => Some((Protocol::OpenAiResponses, None)),
        WireProtocol::ChatCompletions => {
            Some((Protocol::OpenAiChat, Some(AdapterKind::ResponsesToChat)))
        }
        WireProtocol::Anthropic => None,
    }
}

enum BudgetMode {
    CountOnly(RouteIdentity, UpstreamScenario),
    Live(RouteIdentity, AttemptTotals, LiveUnitPrice),
    #[cfg(target_os = "macos")]
    Claimed(batch_admission::BatchStart, Arc<peer::Seen>),
}

/// 零内容固定长度 SHA-256 摘要，用于前门请求身份关联（绝不存原始 thread_id/turn_id/token）。
pub(crate) fn sha256_bytes(input: &str) -> [u8; 32] {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// 前门每条 HTTP 请求的零内容闸事件（兼容 HTTP/1.1 keep-alive 复用连接）：
/// 不存原始 token / thread_id / turn_id / 正文，仅存哈希、进程属主与精确拒绝原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FrontDoorGateEvent {
    pub(crate) seq: u64,
    pub(crate) method_is_post: bool,
    pub(crate) path_is_responses: bool,
    pub(crate) token_key: Option<String>,
    pub(crate) owner: Option<crate::process::identity::ProcessIdentity>,
    pub(crate) thread_id_hash: Option<[u8; 32]>,
    pub(crate) turn_id_hash: Option<[u8; 32]>,
    pub(crate) http_status: u16,
    pub(crate) consumer_reject: Option<ConsumerGateRejectReason>,
}

#[derive(Default)]
struct FrontDoorGateLog {
    total_recorded: u64,
    events: VecDeque<FrontDoorGateEvent>,
}

impl FrontDoorGateLog {
    fn push(&mut self, mut event: FrontDoorGateEvent) {
        event.seq = self.total_recorded;
        self.total_recorded = self.total_recorded.saturating_add(1);
        if self.events.len() >= MAX_FRONT_DOOR_GATE_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    fn since(&self, before: usize) -> Vec<FrontDoorGateEvent> {
        let before = before as u64;
        self.events
            .iter()
            .filter(|event| event.seq >= before)
            .cloned()
            .collect()
    }
}

fn single_header_nonempty<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?;
    if values.next().is_some() {
        return None;
    }
    first.to_str().ok().filter(|s| !s.is_empty())
}

fn parse_turn_metadata_json(raw: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    match serde_json::from_str::<serde_json::Value>(raw).ok()? {
        serde_json::Value::Object(map) => Some(map),
        _ => None,
    }
}

fn turn_meta_str<'a>(
    meta: &'a Option<serde_json::Map<String, serde_json::Value>>,
    key: &str,
) -> Option<&'a str> {
    meta.as_ref()
        .and_then(|m| m.get(key))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
}

fn extract_request_identity_hashes(
    headers: &HeaderMap,
    body: Option<&[u8]>,
) -> (Option<[u8; 32]>, Option<[u8; 32]>) {
    let parsed = body.and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok());
    let client_meta = parsed
        .as_ref()
        .and_then(|v| v.get("client_metadata"))
        .and_then(serde_json::Value::as_object);
    let meta_str = |key: &str| {
        client_meta
            .and_then(|m| m.get(key))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let canonical_turn_meta = meta_str("x-codex-turn-metadata").and_then(parse_turn_metadata_json);
    let header_turn_meta =
        single_header_nonempty(headers, "x-codex-turn-metadata").and_then(parse_turn_metadata_json);

    let thread_id = meta_str("thread_id")
        .or_else(|| single_header_nonempty(headers, "thread-id"))
        .or_else(|| single_header_nonempty(headers, "x-codex-thread-id"))
        .or_else(|| meta_str("session_id"))
        .or_else(|| single_header_nonempty(headers, "session-id"))
        .or_else(|| single_header_nonempty(headers, "session_id"))
        .or_else(|| turn_meta_str(&canonical_turn_meta, "thread_id"))
        .or_else(|| turn_meta_str(&header_turn_meta, "thread_id"));

    let turn_id = meta_str("turn_id")
        .or_else(|| single_header_nonempty(headers, "turn-id"))
        .or_else(|| single_header_nonempty(headers, "x-codex-turn-id"))
        .or_else(|| turn_meta_str(&canonical_turn_meta, "turn_id"))
        .or_else(|| turn_meta_str(&header_turn_meta, "turn_id"))
        .or_else(|| meta_str("root_turn_id"));

    (thread_id.map(sha256_bytes), turn_id.map(sha256_bytes))
}

async fn observe_front_door_gate(
    req: Request,
    next: axum::middleware::Next,
    local_addr: SocketAddr,
    gate_log: Arc<Mutex<FrontDoorGateLog>>,
) -> Response {
    let method_is_post = *req.method() == Method::POST;
    let path_is_responses = matches!(req.uri().path(), "/responses" | "/v1/responses");
    let token_key = extract_inbound_consumer_token_key(req.headers());
    let owner = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .and_then(|ConnectInfo(peer)| {
            crate::process::identity::find_socket_owner(*peer, local_addr).ok()
        });

    let (req, thread_id_hash, turn_id_hash) = if token_key.is_some()
        && method_is_post
        && path_is_responses
        && req.body().size_hint().lower() <= FRONT_DOOR_INSPECT_BODY_LIMIT as u64
    {
        let (parts, body) = req.into_parts();
        match axum::body::to_bytes(body, FRONT_DOOR_INSPECT_BODY_LIMIT).await {
            Ok(bytes) => {
                let (thread_hash, turn_hash) =
                    extract_request_identity_hashes(&parts.headers, Some(bytes.as_ref()));
                (
                    Request::from_parts(parts, Body::from(bytes)),
                    thread_hash,
                    turn_hash,
                )
            }
            Err(_) => {
                let (thread_hash, turn_hash) =
                    extract_request_identity_hashes(&parts.headers, None);
                (
                    Request::from_parts(parts, Body::empty()),
                    thread_hash,
                    turn_hash,
                )
            }
        }
    } else {
        let (thread_hash, turn_hash) = extract_request_identity_hashes(req.headers(), None);
        (req, thread_hash, turn_hash)
    };

    let response = next.run(req).await;
    let http_status = response.status().as_u16();
    let consumer_reject = response
        .extensions()
        .get::<ConsumerGateRejectReason>()
        .copied();
    gate_log.lock().push(FrontDoorGateEvent {
        seq: 0,
        method_is_post,
        path_is_responses,
        token_key,
        owner,
        thread_id_hash,
        turn_id_hash,
        http_status,
        consumer_reject,
    });
    response
}

#[must_use = "合成网关须经 stop 排空"]
pub(crate) struct GatewayFixture {
    port: u16,
    front_server: TrackedServe,
    peer_server: TrackedServe,
    peer_addr: SocketAddr,
    stream_error: watch::Sender<bool>,
    state: GatewayState,
    /// 公开路由投影：catalog / consumer scope / grant / evidence 的唯一
    /// 来源（上游仍是本机合成 peer）。
    public: PublicRoute,
    seen: Arc<peer::Seen>,
    /// 前门真实 accepted 连接计数（TCP accept 级；与合成上游收单计数
    /// `seen` 相互独立）。用于证明拒绝回合没有把流量改道前门。
    front_door_accepted: Arc<AtomicUsize>,
    /// 前门每条 HTTP 请求的零内容闸事件日志（覆盖 keep-alive 复用连接）。
    front_door_gate_events: Arc<Mutex<FrontDoorGateLog>>,
}

/// 前门 listener 的连接信息:`tap_io` 让 axum 的 `L::Addr = SocketAddr`
/// blanket `Connected` 生效 —— `ConnectInfo<SocketAddr>` 携带 accepted
/// 连接的 **peer** 地址(与生产 `serve` 的 TcpListener 路径同一语义)。
fn front_door_tap(_: &mut TrackedStream) {}

impl GatewayFixture {
    /// 调用方在 current_thread runtime 中持代理 guard，直到 stop 完成。
    pub(crate) async fn start(
        route: RouteIdentity,
        scenario: UpstreamScenario,
    ) -> Result<Self, ProbeError> {
        let public = PublicRoute::qualification(route.protocol);
        Self::start_with_options(
            BudgetMode::CountOnly(route, scenario),
            public,
            None,
            MAX_ACTIVE_CONNS,
        )
        .await
    }

    /// Task 4A：显式 test-only 公开路由投影。批准路由与公开投影必须逐字
    /// 同源（provider / model / protocol），否则 fail-closed；上游仍是本机
    /// 合成 fixture。
    pub(crate) async fn start_projected(
        approved: RouteIdentity,
        public: PublicRoute,
        scenario: UpstreamScenario,
    ) -> Result<Self, ProbeError> {
        if public.route_identity() != approved {
            return Err(ProbeError::FixtureRoute);
        }
        Self::start_with_options(
            BudgetMode::CountOnly(approved, scenario),
            public,
            None,
            MAX_ACTIVE_CONNS,
        )
        .await
    }

    /// 封闭诱导场景专用：显式注入每次运行的专属临时路径与临时端口配置（绝不回退固定路径）。
    pub(crate) async fn start_projected_closed_induction(
        approved: RouteIdentity,
        public: PublicRoute,
        induction: ClosedInductionConfig,
    ) -> Result<Self, ProbeError> {
        if public.route_identity() != approved {
            return Err(ProbeError::FixtureRoute);
        }
        induction.validate()?;
        Self::start_with_options(
            BudgetMode::CountOnly(approved, UpstreamScenario::ClosedInduction),
            public,
            Some(Arc::new(induction)),
            MAX_ACTIVE_CONNS,
        )
        .await
    }

    /// 仅单测使用：以可配置连接上限启动夹具，验证有界登记表超限 fail-closed。
    #[cfg(test)]
    async fn start_with_max_active_for_test(
        route: RouteIdentity,
        scenario: UpstreamScenario,
        max_active: usize,
    ) -> Result<Self, ProbeError> {
        let public = PublicRoute::qualification(route.protocol);
        Self::start_with_options(
            BudgetMode::CountOnly(route, scenario),
            public,
            None,
            max_active,
        )
        .await
    }

    /// Task 3 live 套件专用：live 单价计量的 settle 预算 + usage 回填。
    /// 调用方在 current_thread runtime 中持代理 guard，直到 stop 完成。
    pub(crate) async fn start_live(
        route: RouteIdentity,
        limits: AttemptTotals,
        price: LiveUnitPrice,
    ) -> Result<Self, ProbeError> {
        let public = PublicRoute::qualification(route.protocol);
        Self::start_with_options(
            BudgetMode::Live(route, limits, price),
            public,
            None,
            MAX_ACTIVE_CONNS,
        )
        .await
    }

    /// Task 4C：公开路由投影 + live 单价计量（真实 usage 回填）。供真实
    /// 私有 binary 的正向 compact/image 开发证据使用；上游仍是本机合成
    /// fixture，公开投影与批准路由必须逐字同源，否则 fail-closed。
    pub(crate) async fn start_live_projected(
        approved: RouteIdentity,
        public: PublicRoute,
        limits: AttemptTotals,
        price: LiveUnitPrice,
    ) -> Result<Self, ProbeError> {
        if public.route_identity() != approved {
            return Err(ProbeError::FixtureRoute);
        }
        Self::start_with_options(
            BudgetMode::Live(approved, limits, price),
            public,
            None,
            MAX_ACTIVE_CONNS,
        )
        .await
    }

    #[cfg(target_os = "macos")]
    async fn start_batch(
        start: batch_admission::BatchStart,
        seen: Arc<peer::Seen>,
    ) -> Result<Self, ProbeError> {
        let public = PublicRoute::qualification(start.route().protocol);
        Self::start_with_options(
            BudgetMode::Claimed(start, seen),
            public,
            None,
            MAX_ACTIVE_CONNS,
        )
        .await
    }

    async fn start_with_options(
        mode: BudgetMode,
        public: PublicRoute,
        induction_config: Option<Arc<ClosedInductionConfig>>,
        max_active: usize,
    ) -> Result<Self, ProbeError> {
        #[cfg(target_os = "macos")]
        let approved;
        #[cfg(target_os = "macos")]
        let memory_scope_root;
        let (route, scenario) = match &mode {
            BudgetMode::CountOnly(route, scenario) => {
                // 普通 start 不选 Memory 合成上游：它只能由已批准批次选。
                if scenario.is_memory_scoped() {
                    return Err(ProbeError::FixtureRoute);
                }
                #[cfg(target_os = "macos")]
                {
                    memory_scope_root = None;
                }
                (route, *scenario)
            }
            BudgetMode::Live(route, _, _) => {
                #[cfg(target_os = "macos")]
                {
                    memory_scope_root = None;
                }
                (route, UpstreamScenario::LiveModel)
            }
            #[cfg(target_os = "macos")]
            BudgetMode::Claimed(ticket, _) => {
                approved = ticket.route();
                memory_scope_root = ticket
                    .memory_scope_root()
                    .map(|root| Arc::new(root.to_path_buf()));
                (&approved, ticket.scenario())
            }
        };
        let (_, adapter) = public_wire(public.protocol).ok_or(ProbeError::FixtureRoute)?;
        // SidecarToolRoundtrip 是 Responses 原生合成上游：其它 wire 一律拒绝。
        if matches!(
            scenario,
            UpstreamScenario::SidecarToolRoundtrip
                | UpstreamScenario::ClosedInduction
                | UpstreamScenario::ReasoningAffinity
                | UpstreamScenario::AffinityChild
                | UpstreamScenario::LiveModel
        ) && route.protocol != WireProtocol::Responses
        {
            return Err(ProbeError::FixtureRoute);
        }
        if scenario == UpstreamScenario::ClosedInduction && induction_config.is_none() {
            return Err(ProbeError::FixtureRoute);
        }
        if let Some(config) = induction_config.as_deref() {
            config.validate()?;
        }
        let fixed = RouteIdentity {
            provider_id: public.provider_id().into(),
            model_id: public.model_id().into(),
            protocol: public.protocol,
        };
        verify_child_route(&fixed, route).map_err(|_| ProbeError::FixtureRoute)?;

        cleanup::fence().await?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| ProbeError::FixtureStart)?;
        let peer_addr = listener
            .local_addr()
            .map_err(|_| ProbeError::FixtureStart)?;
        let origin = format!("http://{peer_addr}");
        let (budget, seen, report_usage) = match mode {
            BudgetMode::CountOnly(_, _) => {
                let limit = match scenario {
                    UpstreamScenario::ToolRoundtrip
                    | UpstreamScenario::Compaction
                    | UpstreamScenario::SidecarToolRoundtrip => 2,
                    // 父 thread 三次回合（A1/A2/A3），跨 route 前 reasoning
                    // 已真实进入 artifact 历史。
                    UpstreamScenario::ReasoningAffinity => 3,
                    // 六个 thread 各一问一答（诱导 → 输出 → 终局）。
                    UpstreamScenario::ClosedInduction => 12,
                    _ => 1,
                };
                (
                    QualificationBudget::new(&origin, limit),
                    Arc::default(),
                    false,
                )
            }
            #[cfg(target_os = "macos")]
            BudgetMode::Claimed(ticket, seen) => (ticket.budget(&origin), seen, true),
            BudgetMode::Live(_, limits, price) => (
                QualificationBudget::new_live_priced(
                    &origin,
                    limits,
                    SyntheticWire::Responses,
                    public.model_id(),
                    price,
                ),
                Arc::default(),
                true,
            ),
        };
        let budget = budget.map_err(|_| ProbeError::FixtureStart)?;
        let state =
            GatewayState::new_with_qualification_budget(Tokenizer::new([9; 32], vec![]), budget);
        state.set_app_log(false);
        state.set_audit(false);
        state.set_usage(false);
        state.set_privacy(false);
        state.set_headers_timeout(Some(WAIT));
        state.set_non_stream_timeout(Some(WAIT));
        let route_id = format!("{}:{}", public.provider_id(), public.model_id());
        let entry = EntryRoute {
            base_url: origin,
            model: fixed.model_id.clone(),
            api_key: Some(CREDENTIAL.into()),
            auth: RouteAuth::Bearer,
            provider_id: fixed.provider_id.clone(),
            protocol: Some(Protocol::OpenAiResponses),
            adapter,
            alias: public.alias().into(),
            route_id: route_id.clone(),
            ..EntryRoute::default()
        };
        state.swap_snapshot(RouteSnapshot {
            tokens: [
                (PLACEHOLDER.into(), "qualification".into()),
                (OTHER_PLACEHOLDER.into(), OTHER_AGENT.into()),
            ]
            .into(),
            // 绑定只提供认证入口；缺 model 的回退没有 URL 或凭据，不能发送。
            routes: [
                ("qualification".into(), EntryRoute::default()),
                (OTHER_AGENT.into(), EntryRoute::default()),
            ]
            .into(),
            catalog: [(
                route_id,
                CatalogEntry {
                    provider_id: fixed.provider_id,
                    model_id: fixed.model_id,
                    slug: Some(public.alias().into()),
                    routes: [(Protocol::OpenAiResponses, entry)].into(),
                    ..CatalogEntry::default()
                },
            )]
            .into(),
            strict_unknown: true,
            stream_idle_timeout_secs: WAIT.as_secs(),
            ..RouteSnapshot::default()
        });

        let (stop_peer, stop) = watch::channel(false);
        let (stream_error, trigger) = watch::channel(false);
        let capture = seen.clone();
        let connection_stop = stop.clone();
        let upstream_model = public.model_id().to_owned();
        #[cfg(target_os = "macos")]
        let scope_root = memory_scope_root.clone();
        #[cfg(not(target_os = "macos"))]
        let scope_root: Option<Arc<std::path::PathBuf>> = None;
        let app = Router::new().fallback(move |request: Request| {
            let stop = connection_stop.clone();
            let capture = capture.clone();
            let trigger = trigger.clone();
            let scope_root = scope_root.clone();
            let induction_config = induction_config.clone();
            let model = upstream_model.clone();
            async move {
                tokio::select! {
                    biased;
                    _ = signaled(stop.clone()) => axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response(),
                    response = peer::respond(request, fixed.protocol, scenario, capture, trigger, stop, report_usage, scope_root, induction_config, &model) => response,
                }
            }
        });

        // 前门与合成上游共用有界 `ConnectionRegistry`：连接关闭即刻回收句柄，
        // 停机窗口到期时可强关卡住的连接并确认在途任务全部退出归零。
        let front = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| ProbeError::FixtureStart)?;
        let front_addr = front.local_addr().map_err(|_| ProbeError::FixtureStart)?;
        let front_registry = ConnectionRegistry::new(max_active);
        let peer_registry = ConnectionRegistry::new(max_active);
        let front_door_accepted = Arc::new(AtomicUsize::new(0));
        let front_door_gate_events = Arc::new(Mutex::new(FrontDoorGateLog::default()));
        let (gateway_shutdown, gateway_stop) = watch::channel(false);
        let gate_log_for_mw = Arc::clone(&front_door_gate_events);
        let gateway_app = qualification_test_app(state.clone(), front_addr).layer(
            axum::middleware::from_fn(move |req: Request, next: axum::middleware::Next| {
                let gate_log = Arc::clone(&gate_log_for_mw);
                async move { observe_front_door_gate(req, next, front_addr, gate_log).await }
            }),
        );
        let gateway_registry = Arc::clone(&front_registry);
        let gateway_accepted_count = Arc::clone(&front_door_accepted);
        let gateway_join = tokio::spawn(async move {
            let door = TrackedListener {
                listener: front,
                registry: gateway_registry,
                accepted_count: Some(gateway_accepted_count),
            };
            axum::serve(
                door.tap_io(front_door_tap),
                gateway_app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let mut stop = gateway_stop;
                let _ = stop.changed().await;
            })
            .await
        });
        let front_server = TrackedServe::new(front_registry, gateway_shutdown, gateway_join);
        // 上游先绑定但不派生任务；若网关启动失败，listener 随栈释放。
        let peer_listener_registry = Arc::clone(&peer_registry);
        let peer = tokio::spawn(async move {
            let peer_door = TrackedListener {
                listener,
                registry: peer_listener_registry,
                accepted_count: None,
            };
            axum::serve(peer_door, app)
                .with_graceful_shutdown(signaled(stop))
                .await
        });
        Ok(Self {
            port: front_addr.port(),
            front_server,
            peer_server: TrackedServe::new(peer_registry, stop_peer, peer),
            peer_addr,
            stream_error,
            state,
            public,
            seen,
            front_door_accepted,
            front_door_gate_events,
        })
    }

    pub(crate) fn endpoint(&self) -> SocketAddr {
        (Ipv4Addr::LOCALHOST, self.port).into()
    }

    /// 公开路由投影（catalog / scope / grant / evidence 的同源身份）。
    pub(crate) fn public_route(&self) -> &PublicRoute {
        &self.public
    }

    /// consumer grant 的 scope 路由（provider/model/protocol/alias 与目录
    /// 条目逐字同源；base_url 指向合成上游，凭据是合成 CREDENTIAL）。
    fn consumer_scope_route(&self) -> EntryRoute {
        EntryRoute {
            base_url: format!("http://{}", self.peer_addr),
            model: self.public.model_id().into(),
            api_key: Some(CREDENTIAL.into()),
            auth: RouteAuth::Bearer,
            provider_id: self.public.provider_id().into(),
            protocol: Some(self.public.scope_protocol()),
            adapter: self.public.scope_adapter(),
            alias: self.public.alias().into(),
            route_id: format!("{}:{}", self.public.provider_id(), self.public.model_id()),
            ..EntryRoute::default()
        }
    }

    /// 与 scope 路由同源的 grant 身份（Task 1 的硬编码已由此派生消除）。
    fn consumer_route_identity(&self) -> consumer_capability::ConsumerRouteIdentity {
        consumer_capability::ConsumerRouteIdentity {
            provider_id: self.public.provider_id().into(),
            model_id: self.public.model_id().into(),
            protocol: self.public.scope_protocol(),
            alias: self.public.alias().into(),
        }
    }

    /// 与公开投影同源的 grant 路由身份；负向用例只在该合法身份上做定向
    /// 变异，不再手写 provider/model/alias。
    pub(crate) fn consumer_route_for_test(&self) -> consumer_capability::ConsumerRouteIdentity {
        self.consumer_route_identity()
    }

    /// Task 4：把随机 scope 的完整路由放进**同一份快照**（克隆当前快照后
    /// swap），返回 scope id。consumer grant 与 scope 路由由此同源。
    pub(crate) fn add_consumer_scope_route_for_test(&self) -> String {
        let scope_id = crate::gateway::consumer_capability::new_scope_id();
        let mut snap = (*self.state.snapshot()).clone();
        snap.routes
            .insert(scope_id.clone(), self.consumer_scope_route());
        self.state.swap_snapshot(snap);
        scope_id
    }

    /// grant 安装/撤销只调用 Task 3 的 `GatewayState` 测试 seam
    /// （写锁优先、复制、递增 revision、发布）；不开放任何生产注册接口。
    pub(crate) fn install_consumer_for_test(
        &self,
        token: &str,
        grant: crate::gateway::consumer_capability::ConsumerGrant,
    ) {
        self.state.install_consumer_for_test(token, grant);
    }

    /// 从同一公开投影派生完整 grant（随机 scope + 同源 scope 路由）。
    /// 调用方只提供真实进程身份；provider/model/protocol/alias 不再手写。
    pub(crate) fn consumer_grant_for_test(
        &self,
        process: crate::process::identity::ProcessIdentity,
    ) -> consumer_capability::ConsumerGrant {
        consumer_capability::ConsumerGrant {
            scope_id: self.add_consumer_scope_route_for_test(),
            endpoint: self.endpoint(),
            process,
            route: self.consumer_route_identity(),
            kind: consumer_capability::ConsumerKind::CodexSidecar,
            expires_at: consumer_capability::now_unix_secs() + 600,
            revision: 0,
        }
    }

    /// 派生并安装 grant，返回随机 scope id（只是不透明锚点，不是秘密）。
    pub(crate) fn install_consumer_grant_for_test(
        &self,
        token: &str,
        process: crate::process::identity::ProcessIdentity,
    ) -> String {
        let grant = self.consumer_grant_for_test(process);
        let scope_id = grant.scope_id.clone();
        self.install_consumer_for_test(token, grant);
        scope_id
    }

    pub(crate) fn revoke_consumer_for_test(&self, token: &str) {
        self.state.revoke_consumer_for_test(token);
    }

    /// 合成上游收单/匹配计数（负向用例的零上游证据）。
    pub(crate) fn upstream_seen(&self) -> (usize, usize) {
        (
            self.seen
                .received
                .load(std::sync::atomic::Ordering::Relaxed),
            self.seen.matched.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// 前门真实 accepted 连接计数（TCP accept 级、单调递增）。与
    /// `upstream_seen` 的合成上游收单数**不是**同一件事：它统计的是到达
    /// 前门的 TCP 连接，用于断言拒绝回合没有把任何流量改道前门。
    pub(crate) fn front_door_accepted_for_test(&self) -> usize {
        self.front_door_accepted
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 前门已记录的 HTTP 闸事件总数（单调递增，作为 `front_door_gate_events_since_for_test` 的游标）。
    pub(crate) fn front_door_gate_events_len_for_test(&self) -> usize {
        self.front_door_gate_events.lock().total_recorded as usize
    }

    /// 返回自 `before` 游标起新增的前门 HTTP 闸事件（兼容 HTTP/1.1 keep-alive 复用连接）。
    pub(crate) fn front_door_gate_events_since_for_test(
        &self,
        before: usize,
    ) -> Vec<FrontDoorGateEvent> {
        self.front_door_gate_events.lock().since(before)
    }

    /// Task 4C：每个上游请求顶层的 `max_output_tokens`（批准 cap 注入实测）。
    pub(crate) fn max_output_tokens_seen_for_test(&self) -> Vec<u64> {
        self.seen
            .max_output_tokens
            .lock()
            .map(|caps| caps.clone())
            .unwrap_or_default()
    }

    /// Task 4C：最近一次上游请求体字节数（预留输入 == provider 实收 body）。
    pub(crate) fn last_body_len_for_test(&self) -> usize {
        self.seen
            .last_body_len
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Task 4C：真实进入上游的 image 载体请求数。
    pub(crate) fn image_carrier_for_test(&self) -> usize {
        self.seen
            .image_carrier
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Task 4C：结构判定为 compaction 的上游请求数。
    pub(crate) fn compaction_requests_for_test(&self) -> usize {
        self.seen
            .compaction_requests
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Task 1 封闭诱导：可控 upstream 实际签发的诱导数（只增不减，
    /// 「诱导未发生不算 PASS」的实测证据）。
    pub(crate) fn induction_issued_for_test(&self) -> usize {
        self.seen
            .induction_issued
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Task 1 路由亲和：跨 route 请求中观测到的推理泄漏数（必须为 0）。
    pub(crate) fn reasoning_leak_for_test(&self) -> usize {
        self.seen
            .reasoning_leak
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Task 1 父 thread：server-referenced reasoning 逐字回带的实测次数
    /// （reasoning 真实进入 artifact 历史的证据）。
    pub(crate) fn server_referenced_for_test(&self) -> usize {
        self.seen
            .server_referenced
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 预算合计（负向用例的零结算零扣账证据）。
    pub(crate) fn budget_totals_for_test(&self) -> AttemptTotals {
        self.state
            .qualification_budget()
            .expect("fixture always carries a qualification budget")
            .totals()
    }

    /// Task 3 live：逐次结算行（runner 的 case 归属与真实计量证据）。
    pub(crate) fn settlements_for_test(&self) -> Vec<AttemptSettlement> {
        self.state
            .qualification_budget()
            .expect("fixture always carries a qualification budget")
            .settlements()
    }

    /// Task 3 live serving：合成上游（peer）端点 —— 故障缝 tap 的目标。
    pub(crate) fn upstream_endpoint(&self) -> SocketAddr {
        self.peer_addr
    }

    #[cfg(test)]
    fn front_door_active_counter_for_test(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.front_server.registry.active_count)
    }

    #[cfg(test)]
    fn peer_active_counter_for_test(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.peer_server.registry.active_count)
    }

    #[cfg(test)]
    fn front_door_active_handles_for_test(&self) -> usize {
        self.front_server.registry.active_handle_len()
    }

    #[cfg(test)]
    fn inject_next_front_door_dup_failure_for_test(&self) {
        self.front_server
            .registry
            .fail_next_dup
            .store(true, Ordering::SeqCst);
    }

    /// 等待两侧 serve 任务退出以及两个连接登记表归零。
    pub(crate) async fn stop(self) -> Result<(), ProbeError> {
        let (front, peer) = tokio::join!(self.front_server.stop(), self.peer_server.stop());
        front.and(peer)
    }
}

async fn signaled(mut signal: watch::Receiver<bool>) {
    let _ = signal.wait_for(|ready| *ready).await;
}

/// 撤销重放的前门 401 强关联判定：
/// 必须存在一条撤销之后新增的 `POST /responses | /v1/responses` 前门事件，
/// 同时逐字匹配 `token_key`、`owner`、`thread_id_hash`、`turn_id_hash`、`http_status == 401`
/// 以及 `consumer_reject == Some(MissingOrRevokedGrant)`。
pub(crate) fn has_correlated_revoked_replay_401(
    events: &[FrontDoorGateEvent],
    token: &str,
    owner: crate::process::identity::ProcessIdentity,
    thread_id: &str,
    replay_turn_id: &str,
) -> bool {
    let expected_token_key = consumer_capability::consumer_token_key(token);
    let expected_thread_hash = sha256_bytes(thread_id);
    let expected_turn_hash = sha256_bytes(replay_turn_id);
    events.iter().any(|event| {
        event.method_is_post
            && event.path_is_responses
            && event.token_key.as_deref() == Some(expected_token_key.as_str())
            && event.owner == Some(owner)
            && event.thread_id_hash == Some(expected_thread_hash)
            && event.turn_id_hash == Some(expected_turn_hash)
            && event.http_status == 401
            && event.consumer_reject == Some(ConsumerGateRejectReason::MissingOrRevokedGrant)
    })
}

mod tests;

#[cfg(test)]
mod front_door_gate_tests {
    use super::*;
    use crate::net::proxy_test_support::ProxyRuntimeTestGuard;
    use serde_json::json;

    #[tokio::test(flavor = "current_thread")]
    async fn front_door_gate_events_correlate_revoked_replay_over_keepalive_and_reject_mismatches()
    {
        let _proxy = ProxyRuntimeTestGuard::new();
        let route = RouteIdentity {
            provider_id: "qualification-native".into(),
            model_id: "qualification-model".into(),
            protocol: WireProtocol::Responses,
        };
        let fixture = GatewayFixture::start(route, UpstreamScenario::Success)
            .await
            .expect("fixture must start");

        let own =
            crate::process::identity::current_process_identity().expect("current process identity");
        let token = format!("kayap0_{}", "a".repeat(64));
        let _scope_id = fixture.install_consumer_grant_for_test(&token, own);

        let client = reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .pool_max_idle_per_host(1)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(WAIT)
            .build()
            .unwrap();

        let thread_id = "th-keepalive-proof-01";
        let turn_ok = "tu-initial-ok-01";
        let turn_replay = "tu-revoked-replay-02";

        // 1) 首跳合法 consumer 请求（建立 keep-alive 连接，返回 200）。
        let r1 = client
            .post(format!("http://{}{RESPONSES}", fixture.endpoint()))
            .header("authorization", format!("Bearer {token}"))
            .header("thread-id", thread_id)
            .json(&json!({
                "model": format!("kaya/{ALIAS}"),
                "input": [peer::message("user", SIDECAR_QUESTION)],
                "stream": true,
                "client_metadata": {
                    "thread_id": thread_id,
                    "turn_id": turn_ok
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), axum::http::StatusCode::OK);
        let _ = r1.bytes().await.unwrap();
        let accepted_after_r1 = fixture.front_door_accepted_for_test();
        assert_eq!(accepted_after_r1, 1);

        // 2) 撤销前拍游标，随后撤销 grant，并在同一 keep-alive 连接上重放新 turn。
        let gate_before = fixture.front_door_gate_events_len_for_test();
        assert_eq!(gate_before, 1);
        fixture.revoke_consumer_for_test(&token);

        let r2 = client
            .post(format!("http://{}{RESPONSES}", fixture.endpoint()))
            .header("authorization", format!("Bearer {token}"))
            .header("thread-id", thread_id)
            .json(&json!({
                "model": format!("kaya/{ALIAS}"),
                "input": [peer::message("user", SIDECAR_QUESTION)],
                "stream": true,
                "client_metadata": {
                    "thread_id": thread_id,
                    "turn_id": turn_replay
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), axum::http::StatusCode::UNAUTHORIZED);
        let _ = r2.bytes().await.unwrap();

        // 证实 keep-alive 复用了同一 TCP 连接（TCP accept 未涨），但前门闸事件捕获了新 401。
        assert_eq!(
            fixture.front_door_accepted_for_test(),
            accepted_after_r1,
            "HTTP/1.1 keep-alive reuse keeps TCP accepted count unchanged"
        );
        let new_events = fixture.front_door_gate_events_since_for_test(gate_before);
        assert_eq!(new_events.len(), 1);
        let ev = &new_events[0];
        assert!(ev.method_is_post);
        assert!(ev.path_is_responses);
        assert_eq!(ev.http_status, 401);
        assert_eq!(
            ev.consumer_reject,
            Some(ConsumerGateRejectReason::MissingOrRevokedGrant)
        );
        // 零内容保证：Debug 出力绝不泄漏原始 token / thread_id / turn_id。
        let debug_text = format!("{ev:?}");
        assert!(!debug_text.contains(&token));
        assert!(!debug_text.contains(thread_id));
        assert!(!debug_text.contains(turn_replay));

        // 正向强关联命中。
        assert!(has_correlated_revoked_replay_401(
            &new_events,
            &token,
            own,
            thread_id,
            turn_replay,
        ));

        // 负向关联全部拒绝：错 turn_id / 错 thread_id / 错 token / 错 owner / 非 401 / 错拒绝原因 / 空事件。
        assert!(!has_correlated_revoked_replay_401(
            &new_events,
            &token,
            own,
            thread_id,
            turn_ok,
        ));
        assert!(!has_correlated_revoked_replay_401(
            &new_events,
            &token,
            own,
            "th-other",
            turn_replay,
        ));
        assert!(!has_correlated_revoked_replay_401(
            &new_events,
            &format!("kayap0_{}", "b".repeat(64)),
            own,
            thread_id,
            turn_replay,
        ));
        let mut wrong_owner = own;
        wrong_owner.pid = wrong_owner.pid.wrapping_add(1);
        assert!(!has_correlated_revoked_replay_401(
            &new_events,
            &token,
            wrong_owner,
            thread_id,
            turn_replay,
        ));
        let mut wrong_reason = ev.clone();
        wrong_reason.consumer_reject = Some(ConsumerGateRejectReason::DisallowedEndpoint);
        assert!(!has_correlated_revoked_replay_401(
            &[wrong_reason],
            &token,
            own,
            thread_id,
            turn_replay,
        ));
        let mut wrong_status = ev.clone();
        wrong_status.http_status = 403;
        assert!(!has_correlated_revoked_replay_401(
            &[wrong_status],
            &token,
            own,
            thread_id,
            turn_replay,
        ));
        assert!(!has_correlated_revoked_replay_401(
            &[],
            &token,
            own,
            thread_id,
            turn_replay,
        ));

        drop(client);
        fixture.stop().await.expect("fixture must drain cleanly");
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore]
async fn serve_memory_fixture() -> Result<(), &'static str> {
    memory_control::serve_stdio().await
}
