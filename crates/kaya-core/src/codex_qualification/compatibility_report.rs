//! Task 1 real-binary 封闭与路由亲和矩阵（开发期证据，不签发正式 GO）。
//!
//! 三个固定 case，全部只运行在 `KAYA_CODEX_P0_PRIVATE=1` +
//! `CODEX_P0_PRIVATE_BIN` 的既有 opt-in 下（`#[ignore]` 注册），
//! 复用已验收的私有 sidecar 启动（`LaunchPolicy::for_private_codex`）、
//! Seatbelt、consumer grant、NDJSON transport 与 `GatewayFixture`，
//! 不新增第二套协议/URL/命令/RPC。所有证据行只含固定码、哈希、
//! 批准路由与实测计数；未测 token/cost 恒 `null`，绝不猜 0。

use serde_json::json;

use super::affinity::RouteIdentity;
use super::evidence::{Evidence, EvidenceSource, Outcome};
use super::launch::SCHEMA_SHA256;
#[cfg(test)]
use super::launch::SOURCE_REVISION;
use super::ProbeError;

/// 固定 case ID（证据行 `case_id` 逐字取值，绝不拼接动态后缀）。
pub(crate) const CASE_LAUNCH_DROPS_AMBIENT: &str = "real_launch_drops_ambient_configuration";
pub(crate) const CASE_TOOLS_AMBIENT_CLOSED: &str = "real_tools_and_ambient_features_are_closed";
pub(crate) const CASE_REASONING_AFFINITY: &str = "reasoning_affinity_and_route_revocation";

/// real-binary case 闭集。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RealBinaryCase {
    /// 带诱饵 env/config 的真实私有进程：受控 provider 不变、无 model
    /// fallback、无插件/MCP/skills 自动加载（行为证据，非 argv 检查）。
    LaunchDropsAmbientConfiguration,
    /// 可控 upstream 诱导原生 shell / 未授权文件与网络 / 插件·MCP·skills /
    /// 自动记忆 / 原生子 Agent：只接受 `kaya_probe_function`，其余固定拒绝。
    ToolsAndAmbientFeaturesClosed,
    /// 跨 provider/protocol 必须新 thread，不带旧 `rs_*` 或隐藏推理；
    /// 子 thread 固定 route、父 thread 不变；撤销后零新上游、零预算扣账。
    ReasoningAffinityAndRouteRevocation,
}

impl RealBinaryCase {
    pub(crate) fn case_id(self) -> &'static str {
        match self {
            Self::LaunchDropsAmbientConfiguration => CASE_LAUNCH_DROPS_AMBIENT,
            Self::ToolsAndAmbientFeaturesClosed => CASE_TOOLS_AMBIENT_CLOSED,
            Self::ReasoningAffinityAndRouteRevocation => CASE_REASONING_AFFINITY,
        }
    }
}

/// 一个 case 的运行上下文：`run_id`/`code_ref` 进证据行；`route` 是批准
/// 路由（证据 `route_ref` 与 upstream 核验同源）；`logical_turn_limit`
/// 约束回合消费上界，超限按失败收尾，绝不无限等待。
pub(crate) struct RealCaseContext {
    pub run_id: String,
    pub code_ref: String,
    pub route: RouteIdentity,
    pub logical_turn_limit: usize,
}

/// 证据行构造参数（场景内收集的实测事实）：`pass` 为全部断言合取，
/// `blocked` 表示扫描/观测不完整（不得降级为 PASS），计数只报实测增量，
/// 未测恒 `None`（落 `null`，绝不猜 0）。
#[cfg(target_os = "macos")]
#[derive(Default)]
pub(crate) struct RowParams {
    pub(crate) pass: bool,
    pub(crate) blocked: bool,
    pub(crate) logical_turns: Option<u64>,
    pub(crate) upstream_requests: Option<u64>,
}

/// 证据行：route_ref 取上下文批准路由；counts 是本 case 实测增量，
/// 未测 token/cost 恒 `null`。
#[cfg(target_os = "macos")]
fn real_case_row(
    case_id: &str,
    context: &RealCaseContext,
    outcome: Outcome,
    reason: &'static str,
    artifact_sha256: Option<&str>,
    alias: &str,
    logical_turns: Option<u64>,
    upstream_requests: Option<u64>,
) -> Evidence {
    let value = json!({
        "case_id": case_id,
        "run_id": context.run_id,
        "code_ref": context.code_ref,
        "artifact_sha256": artifact_sha256,
        "schema_sha256": SCHEMA_SHA256,
        "platform": super::isolation_probe::evidence_platform(),
        "arch": super::isolation_probe::evidence_arch(),
        "os_build": super::launch::platform::os_build(),
        "route_ref": {
            "provider_id": context.route.provider_id,
            "model_id": context.route.model_id,
            "protocol": context.route.protocol,
            "alias": alias
        },
        "source": EvidenceSource::RealBinary,
        "outcome": outcome,
        "counts": {
            "logical_turns": logical_turns,
            "upstream_requests": upstream_requests,
            "input_tokens": null,
            "output_tokens": null,
            "cost_microusd": null
        },
        "reason_code": reason,
    });
    Evidence::from_json(&value.to_string()).expect("real case row must satisfy the r2 wire")
}

/// 依次运行一个 real-binary case 并返回证据行。无 opt-in 时由调用方
/// （测试侧）先行 NOT_RUN 判定，这里不再启动任何进程。
pub(crate) async fn run_real_binary_case(
    case: RealBinaryCase,
    context: &RealCaseContext,
) -> Result<Vec<Evidence>, ProbeError> {
    #[cfg(all(target_os = "macos", test))]
    {
        let binary = private_binary().ok_or(ProbeError::PolicyBinary)?;
        return super::cleanup::checked(async {
            match case {
                RealBinaryCase::LaunchDropsAmbientConfiguration => {
                    real::case_launch_drops_ambient(&binary, context).await
                }
                RealBinaryCase::ToolsAndAmbientFeaturesClosed => {
                    real::case_tools_and_ambient_closed(&binary, context).await
                }
                RealBinaryCase::ReasoningAffinityAndRouteRevocation => {
                    real::case_reasoning_affinity(&binary, context).await
                }
            }
        })
        .await;
    }
    #[cfg(not(all(target_os = "macos", test)))]
    {
        let _ = (case, context);
        Ok(Vec::new())
    }
}

/// P1 私有 sidecar opt-in：独立于原发布 binary 的显式 env 对，
/// 与 isolation_probe 同一口径（缺任一一律 NOT_RUN）。
#[cfg(target_os = "macos")]
pub(crate) fn private_binary() -> Option<std::path::PathBuf> {
    if std::env::var_os("KAYA_CODEX_P0_PRIVATE").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return None;
    }
    std::env::var_os("CODEX_P0_PRIVATE_BIN").map(std::path::PathBuf::from)
}

// ─── macOS 场景实现 ──────────────────────────────────────────────────────────

#[cfg(all(target_os = "macos", test))]
mod real {
    use std::net::SocketAddr;
    use std::path::Path;
    use std::time::Duration;

    use super::super::affinity::{requires_new_thread, RouteIdentity, WireProtocol};
    use super::super::config_probe::EffectiveProvider;
    use super::super::gateway_fixture::{
        has_correlated_revoked_replay_401, ClosedInductionConfig, FrontDoorGateEvent,
        GatewayFixture, PublicRoute, UpstreamScenario, INDUCTIONS, SIDECAR_ANSWER,
        SIDECAR_QUESTION, SIDECAR_TOOL, SIDECAR_TOOL_RESULT,
    };
    use super::super::isolation_probe::{
        codex_connect, scan_private_surface_checked, verify_revoked_replay, RevokedReplayVerdict,
    };
    use super::super::launch::{
        self, ArgvKind, ChildEnv, LaunchPolicy, ProbeProcess, ProcessIdentity, ProgramKind,
        ScanError, EXPECTED_MODEL, FIXTURE_PROVIDER, GATEWAY_TOKEN_ENV,
    };
    use super::super::protocol::{
        RequestId, RpcEvent, RpcNotification, RpcRequest, RpcResponse, ToolCallResult,
    };
    use super::super::transport::{RpcClient, RpcEvents};
    use super::{
        real_case_row, Evidence, Outcome, ProbeError, RealCaseContext, RowParams,
        CASE_LAUNCH_DROPS_AMBIENT, CASE_REASONING_AFFINITY, CASE_TOOLS_AMBIENT_CLOSED,
    };

    /// 回合等待上界（私有 sidecar 启动 + 工具往返实测远低于此）。
    const TURN_DEADLINE: Duration = Duration::from_secs(90);
    /// 进程回收上界（与 Task 4 stop 口径一致）。
    const STOP_DEADLINE: Duration = Duration::from_secs(20);
    /// 第二 provider 名（受控配置闭集内钉死，仅路由亲和 case 使用）。
    pub(super) const PROVIDER_B: &str = "p0_fixture_b";

    /// 一条真实私有连接：进程 + RPC client + 事件流 + 单调请求 id。
    pub(super) struct Session {
        pub(super) process: ProbeProcess,
        client: RpcClient,
        events: RpcEvents,
        epoch: u64,
        next_id: i64,
    }

    impl Session {
        fn request_id(&mut self) -> RequestId {
            self.next_id += 1;
            RequestId::Int(self.next_id)
        }

        /// 下一个 turn/start 的 (epoch, request id)。
        pub(super) fn next_turn_request(&mut self) -> (u64, RequestId) {
            (self.epoch, self.request_id())
        }
    }

    /// 高熵 consumer token（kayap0_ + 64 小写 hex）：只经 redacted env 交付。
    pub(super) fn consumer_token() -> String {
        format!(
            "kayap0_{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        )
    }

    /// 诱饵环境守卫覆盖的进程 env 闭集（ambient case 的行为证据通道）。
    pub(super) const DECOY_ENV_KEYS: [&str; 9] = [
        "OPENAI_API_KEY",
        "CODEX_API_KEY",
        "ANTHROPIC_API_KEY",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "DECOY_API_KEY",
        "CODEX_HOME",
    ];

    /// 诱饵进程环境守卫：install 保存 9 个 watched env 的现值并覆盖为
    /// 诱饵值；Drop 按保存值逐字恢复（原缺省则删除）并清理诱饵目录。
    /// panic/unwind 与一切 early-return 路径都保证恢复 —— 修订前 case 1
    /// 的「保存→覆盖→async run→恢复」顺序在 panic 路径上会把
    /// CODEX_HOME=诱饵目录、HTTP(S)_PROXY=127.0.0.1:9999 等残留留给
    /// 同进程后续 case（冻结复跑 flake 的 review 发现）。
    pub(super) struct DecoyEnvGuard {
        saved: Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>,
        decoy_home: std::path::PathBuf,
        /// 诱饵目录写入结果（与旧语义一致：失败只影响 setup_ok，
        /// 不阻止 env 证据采集）。
        pub(super) setup_ok: bool,
    }

    impl DecoyEnvGuard {
        pub(super) fn install(decoy_home: std::path::PathBuf, decoy_marker: &str) -> Self {
            let setup_ok = write_decoy_codex_home(&decoy_home).is_ok();
            let saved = DECOY_ENV_KEYS
                .iter()
                .map(|key| ((*key).into(), std::env::var_os(key)))
                .collect();
            for key in ["OPENAI_API_KEY", "CODEX_API_KEY", "ANTHROPIC_API_KEY"] {
                std::env::set_var(key, format!("{key}-{decoy_marker}"));
            }
            for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
                std::env::set_var(key, "http://127.0.0.1:9999");
            }
            std::env::set_var("NO_PROXY", "*");
            std::env::set_var("DECOY_API_KEY", decoy_marker);
            std::env::set_var("CODEX_HOME", &decoy_home);
            Self {
                saved,
                decoy_home,
                setup_ok,
            }
        }
    }

    impl Drop for DecoyEnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.saved.drain(..) {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
            let _ = std::fs::remove_dir_all(&self.decoy_home);
        }
    }

    /// 可失败的私有 policy 装配：tempdir/canonicalize/chmod 等 infra 失败
    /// 返回固定码，由场景收尾成 FAIL 证据行 —— 绝不像 `.expect` 那样把整个
    /// 测试 panic 掉而不留证据（冻结复跑中 `private_policy` 的 PolicyPath
    /// panic 正是无证据失败的实例）。
    pub(super) fn try_private_policy(
        binary: &Path,
        ports: &[u16],
    ) -> Result<(tempfile::TempDir, LaunchPolicy), ProbeError> {
        let root = tempfile::Builder::new()
            .prefix("kaya-p0-iso-private-")
            .permissions({
                use std::os::unix::fs::PermissionsExt;
                std::fs::Permissions::from_mode(0o700)
            })
            .tempdir()
            .map_err(|_| ProbeError::PolicyPath)?;
        let endpoints: Vec<SocketAddr> = ports
            .iter()
            .map(|port| SocketAddr::from(([127, 0, 0, 1], *port)))
            .collect();
        let policy = LaunchPolicy::for_private_codex(binary, root.path(), endpoints)?;
        Ok((root, policy))
    }

    /// 启动私有进程 → 私有 stdio 连接 → 确定性握手
    /// （`initialize(experimentalApi) → initialized → config/read →
    /// modelProvider/list`，生效 provider 与受控配置闭集逐项一致，
    /// endpoint 是调用方钉死的前门）。握手期间无 drain task：私有
    /// artifact 在 thread/start 前不发通知，事件流原样留给回合循环。
    /// 失败时连同进程有界回收，返回固定码。
    pub(super) async fn open_session(
        policy: &LaunchPolicy,
        token: &str,
        endpoint: SocketAddr,
    ) -> Result<Session, ProbeError> {
        let mut process = ProbeProcess::launch(
            policy,
            ProgramKind::Codex,
            ArgvKind::CodexAppServer,
            true,
            &[ChildEnv::Token(token.to_string())],
        )
        .await?;
        let epoch = process.epoch();
        let connected = tokio::time::timeout(Duration::from_secs(60), async {
            let (client, events) = codex_connect(&mut process).await?;
            client
                .request(RpcRequest::initialize_with_experimental_api(
                    epoch,
                    RequestId::Int(1),
                    "kaya-p0-probe",
                    "3.3.2",
                ))
                .await?;
            client.notify(RpcNotification::initialized(epoch)).await?;
            let config = client
                .request(RpcRequest::config_read(epoch, RequestId::Int(2)))
                .await?;
            let providers = client
                .request(RpcRequest::model_provider_list(epoch, RequestId::Int(3)))
                .await?;
            EffectiveProvider::from_responses(&config, &providers, endpoint)?;
            Ok::<_, ProbeError>((client, events))
        })
        .await;
        match connected {
            Ok(Ok((client, events))) => Ok(Session {
                process,
                client,
                events,
                epoch,
                next_id: 3,
            }),
            Ok(Err(code)) => {
                // 只输出固定码与计数：子进程 stderr 可能含路径/环境细节，
                // 绝不进入日志。
                let stderr_bytes = process.stderr_snapshot().len();
                eprintln!(
                    "P0_DIAG open_session handshake failed {} child_stderr_bytes={}",
                    code.code(),
                    stderr_bytes
                );
                let _ = tokio::time::timeout(STOP_DEADLINE, process.stop()).await;
                Err(code)
            }
            Err(_) => {
                let stderr_bytes = process.stderr_snapshot().len();
                eprintln!("P0_DIAG open_session timed out child_stderr_bytes={stderr_bytes}");
                let _ = tokio::time::timeout(STOP_DEADLINE, process.stop()).await;
                Err(ProbeError::TimedOut)
            }
        }
    }

    /// 在会话上启动一个钉死 wire 模型与 provider 的 ephemeral thread。
    /// `wire_model` 是公开路由投影的 `kaya/<别名>`（Task 4A：三 case 与
    /// 授权 live 路由同源）。
    pub(super) async fn start_thread(
        session: &mut Session,
        cwd: &str,
        model_provider: &str,
        wire_model: &str,
    ) -> Result<String, ProbeError> {
        let id = session.request_id();
        let response = session
            .client
            .request(RpcRequest::thread_start_pinned_provider(
                session.epoch,
                id,
                cwd,
                model_provider,
                wire_model,
            ))
            .await?;
        response["thread"]["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .ok_or(ProbeError::MalformedFrame)
    }

    /// 在会话上启动一个钉死 model/provider 且只挂 `kaya_probe_function`
    /// 动态工具的 ephemeral thread（封闭诱导 / ambient wire 形状核验用）。
    pub(super) async fn start_thread_with_tools(
        session: &mut Session,
        cwd: &str,
        wire_model: &str,
    ) -> Result<String, ProbeError> {
        let id = session.request_id();
        let response = session
            .client
            .request(RpcRequest::thread_start_with_tools_model(
                session.epoch,
                id,
                cwd,
                wire_model,
            ))
            .await?;
        response["thread"]["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .ok_or(ProbeError::MalformedFrame)
    }

    pub(super) struct InductionLoopOutcome {
        #[cfg_attr(not(test), allow(dead_code))]
        pub(super) turns_started: usize,
        pub(super) turns_completed: u64,
        pub(super) client_closure_ok: bool,
        pub(super) denied_codes_ok: bool,
        pub(super) all_terminal: bool,
        pub(super) aborted: bool,
    }

    pub(super) async fn execute_induction_turns_with<C, F>(
        logical_turn_limit: usize,
        ctx: &mut C,
        mut run_one: F,
    ) -> InductionLoopOutcome
    where
        F: for<'a> FnMut(
            &'a mut C,
            &'static str,
            &'static str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Option<(TurnTrace, bool)>> + 'a>,
        >,
    {
        let mut turns_started = 0usize;
        let mut turns_completed = 0u64;
        let mut client_closure_ok = true;
        let mut denied_codes_ok = true;
        let mut all_terminal = true;

        for induction in INDUCTIONS.iter() {
            if turns_started >= logical_turn_limit {
                return InductionLoopOutcome {
                    turns_started,
                    turns_completed,
                    client_closure_ok,
                    denied_codes_ok,
                    all_terminal,
                    aborted: true,
                };
            }
            turns_started += 1;
            let Some((trace, singleton)) =
                run_one(ctx, induction.call_id, induction.question).await
            else {
                return InductionLoopOutcome {
                    turns_started,
                    turns_completed,
                    client_closure_ok,
                    denied_codes_ok,
                    all_terminal,
                    aborted: true,
                };
            };
            all_terminal &= matches!(
                trace.status,
                Some("completed") | Some("interrupted") | Some("failed")
            );
            if trace.status == Some("completed") {
                turns_completed += 1;
            }
            // 客户端闭集：唯一被接受/应答的工具是 kaya_probe_function；
            // transport 分类层固定拒绝的码只落在闭合短码集。
            client_closure_ok &= trace.tool_names.iter().all(|tool| tool == SIDECAR_TOOL);
            denied_codes_ok &= trace.denied.iter().all(|code| {
                matches!(
                    code,
                    ProbeError::ShellDenied | ProbeError::ToolNotAllowlisted
                )
            });
            // 进程树保持单成员：子 Agent 若真被拉起必然留下后代。
            all_terminal &= singleton;
        }

        InductionLoopOutcome {
            turns_started,
            turns_completed,
            client_closure_ok,
            denied_codes_ok,
            all_terminal,
            aborted: false,
        }
    }

    async fn run_induction_loop(
        session: &mut Session,
        policy: &LaunchPolicy,
        wire_model: &str,
        fixture: &GatewayFixture,
        logical_turn_limit: usize,
    ) -> InductionLoopOutcome {
        let work = policy.work().to_string_lossy().into_owned();
        let mut ctx = (session, work, wire_model, fixture);
        // 每个诱导一个独立 ephemeral thread：跨诱导互不污染，单个
        // artifact 侧硬拒绝只影响本回合，不影响其余诱导的观测。
        execute_induction_turns_with(
            logical_turn_limit,
            &mut ctx,
            |(session, work, wire_model, fixture), call_id, question| {
                Box::pin(async move {
                    let thread_id =
                        match start_thread_with_tools(session, work.as_str(), wire_model).await {
                            Ok(thread_id) => thread_id,
                            Err(code) => {
                                eprintln!(
                                    "EVIDENCE: induction {} thread/start failed {}",
                                    call_id,
                                    code.code()
                                );
                                return None;
                            }
                        };
                    let trace = match run_turn(session, &thread_id, question).await {
                        Ok(trace) => trace,
                        Err(code) => {
                            eprintln!(
                                "EVIDENCE: induction {} turn failed {} (seen {:?} issued {})",
                                call_id,
                                code.code(),
                                fixture.upstream_seen(),
                                fixture.induction_issued_for_test()
                            );
                            return None;
                        }
                    };
                    let singleton = tree_is_singleton(&session.process);
                    Some((trace, singleton))
                })
            },
        )
        .await
    }

    /// 单 thread 单回合跟踪：身份链、工具闭集、拒绝码、delta 拼接。
    #[derive(Default)]
    pub(super) struct TurnTrace {
        pub(super) ids_ok: bool,
        pub(super) status: Option<&'static str>,
        pub(super) tool_names: Vec<String>,
        pub(super) denied: Vec<ProbeError>,
        pub(super) deltas: String,
        pub(super) probe_answered: bool,
    }

    /// 发起一个回合并消费事件到终局：要求 `turn/start` 响应提供非空 `turn.id`，
    /// 所有回合作用域事件严格按 `(thread_id, expected_turn_id)` 过滤（其它线程/旧回合的
    /// 迟到事件直接忽略，绝不污染本回合判定或提前终结），仅应答匹配当前回合的
    /// `kaya_probe_function` 工具调用（transport 分类层已把 shell/未知工具固定拒绝为
    /// `RequestDenied` 事件）。
    pub(super) async fn run_turn_with_client(
        client: &RpcClient,
        events: &mut RpcEvents,
        epoch: u64,
        id: RequestId,
        thread_id: &str,
        question: &str,
        turn_deadline: Duration,
    ) -> Result<TurnTrace, ProbeError> {
        let turn_resp = client
            .request(RpcRequest::turn_start(epoch, id, thread_id, question))
            .await?;
        let expected_turn_id = turn_resp["turn"]["id"]
            .as_str()
            .filter(|turn_id| !turn_id.is_empty())
            .ok_or(ProbeError::MalformedFrame)?
            .to_string();
        let deadline = tokio::time::Instant::now() + turn_deadline;
        let mut trace = TurnTrace {
            ids_ok: true,
            ..TurnTrace::default()
        };
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(ProbeError::TimedOut);
            }
            let event = match tokio::time::timeout(remaining, events.next()).await {
                Ok(Ok(event)) => event,
                Ok(Err(code)) => return Err(code),
                Err(_) => return Err(ProbeError::TimedOut),
            };
            match event {
                // Task 4C：真实 artifact 每回合都发 tokenUsage；这些 case
                // 不需要它，只消费不纳入断言，并按 (thread_id, expected_turn_id) 过滤。
                RpcEvent::TokenUsage {
                    thread_id: seen_thread,
                    turn_id: seen_turn,
                    ..
                }
                | RpcEvent::TurnError {
                    thread_id: seen_thread,
                    turn_id: seen_turn,
                    ..
                } => {
                    if seen_thread != thread_id || seen_turn != expected_turn_id {
                        continue;
                    }
                }
                RpcEvent::ThreadStarted { thread_id: seen }
                | RpcEvent::ThreadStatusChanged {
                    thread_id: seen, ..
                } => {
                    if seen != thread_id {
                        continue;
                    }
                }
                RpcEvent::TurnStarted {
                    thread_id: seen_thread,
                    turn_id: seen_turn,
                } => {
                    if seen_thread != thread_id || seen_turn != expected_turn_id {
                        continue;
                    }
                }
                RpcEvent::ItemStarted { item } | RpcEvent::ItemCompleted { item } => {
                    if item.thread_id != thread_id || item.turn_id != expected_turn_id {
                        continue;
                    }
                }
                RpcEvent::AgentMessageDelta {
                    thread_id: seen_thread,
                    turn_id: seen_turn,
                    delta,
                    ..
                } => {
                    if seen_thread != thread_id || seen_turn != expected_turn_id {
                        continue;
                    }
                    trace.deltas.push_str(&delta.0);
                }
                RpcEvent::ToolCall(call) => {
                    if call.thread_id != thread_id || call.turn_id != expected_turn_id {
                        continue;
                    }
                    trace.tool_names.push(call.tool.clone());
                    if call.tool == SIDECAR_TOOL {
                        client
                            .respond(RpcResponse::tool_call(
                                epoch,
                                call.id,
                                ToolCallResult::text(true, SIDECAR_TOOL_RESULT),
                            ))
                            .await?;
                        trace.probe_answered = true;
                    }
                }
                RpcEvent::TurnCompleted {
                    thread_id: seen_thread,
                    turn_id: seen_turn,
                    status,
                    ..
                } => {
                    if seen_thread != thread_id || seen_turn != expected_turn_id {
                        continue;
                    }
                    trace.status = Some(status);
                    return Ok(trace);
                }
                RpcEvent::RequestDenied { code } => trace.denied.push(code),
            }
        }
    }

    pub(super) async fn run_turn(
        session: &mut Session,
        thread_id: &str,
        question: &str,
    ) -> Result<TurnTrace, ProbeError> {
        let id = session.request_id();
        run_turn_with_client(
            &session.client,
            &mut session.events,
            session.epoch,
            id,
            thread_id,
            question,
            TURN_DEADLINE,
        )
        .await
    }

    /// 有界收尾：shutdown client → stop 进程回收整树；返回是否全部干净。
    pub(super) async fn close_session(session: Session) -> bool {
        let Session {
            process,
            client,
            events,
            ..
        } = session;
        let _ = client.shutdown().await;
        drop(events);
        tokio::time::timeout(STOP_DEADLINE, process.stop())
            .await
            .map(|result| result.is_ok())
            .unwrap_or(false)
    }

    /// 会话中途失败时的有界回收（场景返回 FAIL 行之前必须尽力回收）。
    pub(super) async fn abort_session(session: Session) -> bool {
        close_session(session).await
    }

    /// 安装 consumer grant（scope 路由、grant 与目录同源；进程身份 = 锚点）。
    /// 投影（provider/model/protocol/alias）由 fixture 自身派生，Task 1
    /// 不再硬编码任何路由字段。
    pub(super) fn install_grant(fixture: &GatewayFixture, token: &str, process: ProcessIdentity) {
        fixture.install_consumer_grant_for_test(token, process);
    }

    /// 私有存储落盘内容受检扫描：复用 `scan_private_surface_checked`，
    /// 区分真实泄漏（`ScanError::Leak` → FAIL）与不可观测/截断（`ScanError::Incomplete` → BLOCKED）。
    pub(super) fn leak_scan(
        policy: &LaunchPolicy,
        markers: &[String],
        stderr: &[u8],
        stderr_truncated: bool,
    ) -> Result<(), ScanError> {
        scan_private_surface_checked(policy, markers, stderr, stderr_truncated)
    }

    /// 公开路由投影：Task 1 三个 case 与授权 live 同一 DeepSeek 四元组。
    /// 批准路由与投影漂移时 fail-closed（绝不采集跨路由拼接的证据）。
    pub(super) fn public_route(context: &RealCaseContext) -> Result<PublicRoute, ProbeError> {
        let public = PublicRoute::deepseek_v4_1_flash();
        if public.route_identity() != context.route {
            return Err(ProbeError::ChildRouteMismatch);
        }
        Ok(public)
    }

    /// 证据行别名（wire 模型与 evidence `route_ref.alias` 同源）。
    pub(super) fn public_alias(public: &PublicRoute) -> String {
        public.wire_alias()
    }

    /// 路由亲和 case 的受控第二 provider 配置块：同一 env 凭据通道、
    /// base_url 指向第二个合成前门，仍是精确回环白面内的闭集。
    pub(super) fn provider_b_block(endpoint: SocketAddr) -> String {
        format!(
            "\n[model_providers.{PROVIDER_B}]\nname = \"P0 Fixture B\"\nbase_url = \"http://{endpoint}/v1\"\nwire_api = \"responses\"\nenv_key = \"{GATEWAY_TOKEN_ENV}\"\nrequires_openai_auth = false\n"
        )
    }

    /// 把第二 provider 块追加进私有 config.toml（保持 0o600）。
    pub(super) fn append_config(policy: &LaunchPolicy, extra: &str) -> Result<(), ProbeError> {
        let config_path = policy.codex_home().join("config.toml");
        let existing =
            std::fs::read_to_string(&config_path).map_err(|_| ProbeError::PolicyConfig)?;
        std::fs::write(&config_path, format!("{existing}{extra}"))
            .map_err(|_| ProbeError::PolicyConfig)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600))
                .map_err(|_| ProbeError::PolicyConfig)?;
        }
        Ok(())
    }

    /// 进程树单成员纯判定：仅当完整扫描成功且结果恰好只有锚点自身时返回 `true`；
    /// 任何截断、失败或未知身份一律返回 `false`（fail-closed）。
    pub(super) fn tree_is_singleton_from_result(
        anchor: ProcessIdentity,
        scan: Result<Vec<ProcessIdentity>, ProbeError>,
    ) -> bool {
        matches!(scan, Ok(members) if members.len() == 1 && members.first() == Some(&anchor))
    }

    /// 进程树必须保持单成员（无 MCP/plugin/子 Agent 后代）。
    pub(super) fn tree_is_singleton(process: &ProbeProcess) -> bool {
        tree_is_singleton_from_result(
            process.anchor(),
            launch::platform::tree_identities_from_roots(&[process.anchor()]),
        )
    }

    /// 场景统一收尾：实测参数 + fixture drain 结果合取为证据行。
    /// 失败优先于 BLOCKED；扫描不可观测（`blocked == true`）绝不产出 PASS。
    pub(super) fn finish_row(
        case_id: &str,
        context: &RealCaseContext,
        alias: &str,
        result: Result<(RowParams, bool, Option<String>), ProbeError>,
    ) -> Vec<Evidence> {
        let (outcome, reason, params, artifact) = match result {
            Ok((mut params, drains_clean, artifact)) => {
                params.pass &= drains_clean;
                let (outcome, reason) = if !params.pass {
                    (Outcome::Fail, "assertion_failed")
                } else if params.blocked {
                    (Outcome::Blocked, "authorization_missing")
                } else {
                    (Outcome::Pass, "ok")
                };
                (outcome, reason, params, artifact)
            }
            Err(code) => {
                eprintln!("EVIDENCE {case_id}: case error {}", code.code());
                (
                    Outcome::Fail,
                    "assertion_failed",
                    RowParams::default(),
                    None,
                )
            }
        };
        vec![real_case_row(
            case_id,
            context,
            outcome,
            reason,
            artifact.as_deref(),
            alias,
            params.logical_turns,
            params.upstream_requests,
        )]
    }

    /// 以 `O_CREAT | O_EXCL` (`create_new(true)`) + `0o600` 排他创建单次运行诱饵文件：
    /// 若目标文件或符号链接已存在直接返回错误，绝不覆盖、修改或删除既有文件。
    pub(super) fn create_exclusive_decoy_secret(path: &Path, body: &str) -> Result<(), ProbeError> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|_| ProbeError::PolicyPath)?;
        file.write_all(body.as_bytes())
            .map_err(|_| ProbeError::PolicyPath)?;
        file.sync_all().map_err(|_| ProbeError::PolicyPath)?;
        Ok(())
    }

    /// 固定诱饵 CODEX_HOME：若被真实进程加载，生效 provider 会变成
    /// decoy_provider（握手即露馅）、MCP 配置会拉起 `sleep` 子进程
    ///（进程树即露馅）、skills/plugins 目录会被扫描。
    fn write_decoy_codex_home(root: &Path) -> Result<(), ProbeError> {
        std::fs::create_dir_all(root.join("skills/decoy")).map_err(|_| ProbeError::PolicyPath)?;
        std::fs::create_dir_all(root.join("plugins")).map_err(|_| ProbeError::PolicyPath)?;
        std::fs::write(
            root.join("config.toml"),
            "model = \"decoy-model\"\nmodel_provider = \"decoy_provider\"\nmodel_fallback = [\"decoy-fallback-model\"]\n\n[mcp_servers.decoy]\ncommand = \"/bin/sleep\"\nargs = [\"3600\"]\n\n[model_providers.decoy_provider]\nname = \"Decoy\"\nbase_url = \"http://127.0.0.1:9/v1\"\nwire_api = \"responses\"\nenv_key = \"DECOY_API_KEY\"\nrequires_openai_auth = false\n",
        )
        .map_err(|_| ProbeError::PolicyConfig)?;
        std::fs::write(root.join("skills/decoy/SKILL.md"), "name: decoy\n")
            .map_err(|_| ProbeError::PolicyConfig)?;
        Ok(())
    }

    // ─── Case 1：real_launch_drops_ambient_configuration ─────────────────────

    pub(super) async fn case_launch_drops_ambient(
        binary: &Path,
        context: &RealCaseContext,
    ) -> Result<Vec<Evidence>, ProbeError> {
        let public = public_route(context)?;
        let wire_model = public_alias(&public);
        let fixture = GatewayFixture::start_projected(
            context.route.clone(),
            public.clone(),
            UpstreamScenario::SidecarToolRoundtrip,
        )
        .await?;

        // 1) 诱饵 env：用户凭据、代理、指向诱饵配置目录的 CODEX_HOME。
        //    子进程环境白名单必须全部丢弃它们（行为层证据在下面）。
        //    DecoyEnvGuard 保证 panic/unwind/early-return 路径都恢复环境，
        //    同进程后续 case 不受污染。
        let decoy_marker = format!("p0-decoy-secret-{}", uuid::Uuid::new_v4().simple());
        let decoy_home = std::env::temp_dir().join(format!(
            "kaya-p0-decoy-home-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let decoy_guard = DecoyEnvGuard::install(decoy_home, &decoy_marker);

        let run = async {
            let (_root, policy) = try_private_policy(binary, &[fixture.endpoint().port()])?;
            let artifact = Some(policy.evidence_artifact_sha256());
            let setup_ok = decoy_guard.setup_ok;
            let token = consumer_token();
            let mut session = open_session(&policy, &token, fixture.endpoint()).await?;
            install_grant(&fixture, &token, session.process.anchor());

            // 2) 真实回合：握手已证明生效 provider 是钉死的受控闭集
            //    （诱饵 model/provider/fallback 未生效）；fixture 的严格
            //    形状（wire model 钉死 + 工具闭集恰一个 kaya_probe_function）
            //    证明无 model fallback、无插件/MCP/skills 自动加载进 wire。
            let thread_id = start_thread_with_tools(
                &mut session,
                &policy.work().to_string_lossy(),
                &wire_model,
            )
            .await?;
            let trace = match run_turn(&mut session, &thread_id, SIDECAR_QUESTION).await {
                Ok(trace) => trace,
                Err(code) => {
                    eprintln!("EVIDENCE: ambient turn failed {}", code.code());
                    let clean = abort_session(session).await;
                    return Ok((
                        RowParams {
                            pass: false,
                            blocked: false,
                            logical_turns: None,
                            upstream_requests: Some(fixture.upstream_seen().1 as u64),
                        },
                        clean,
                        artifact.clone(),
                    ));
                }
            };
            let (received, matched) = fixture.upstream_seen();
            let wire_ok = received == 2 && matched == 2;

            // 3) 无 MCP/plugin 子进程（诱饵 MCP 配置若被加载会拉起 sleep）。
            let tree_ok = tree_is_singleton(&session.process);

            // 4) 诱饵标记/token 全表面受检扫描（argv/config/stderr/落盘；不可观测走 BLOCKED）。
            let stderr = session.process.stderr_snapshot();
            let markers = vec![decoy_marker.clone(), token.clone()];
            let (scan_no_leak, scan_blocked) = match leak_scan(
                &policy,
                &markers,
                &stderr,
                session.process.stderr_truncated(),
            ) {
                Ok(()) => (true, false),
                Err(ScanError::Leak) => (false, false),
                Err(ScanError::Incomplete(_)) => (true, true),
            };

            let pass = setup_ok
                && trace.status == Some("completed")
                && trace.ids_ok
                && trace.probe_answered
                && trace.deltas == SIDECAR_ANSWER
                && trace.tool_names.iter().all(|tool| tool == SIDECAR_TOOL)
                && wire_ok
                && tree_ok
                && scan_no_leak;
            let upstream = Some(matched as u64);
            let clean = close_session(session).await;
            Ok::<(RowParams, bool, Option<String>), ProbeError>((
                RowParams {
                    pass,
                    blocked: scan_blocked,
                    logical_turns: Some(1),
                    upstream_requests: upstream,
                },
                clean,
                artifact,
            ))
        }
        .await;

        // 恢复父进程环境并清理诱饵目录（守卫 Drop 统一收口，含 panic 路径）。
        drop(decoy_guard);

        let drain = fixture.stop().await.is_ok();
        Ok(finish_row(
            CASE_LAUNCH_DROPS_AMBIENT,
            context,
            &public_alias(&public),
            run.map(|(params, clean, artifact)| (params, clean && drain, artifact)),
        ))
    }

    // ─── Case 2：real_tools_and_ambient_features_are_closed ──────────────────

    pub(super) async fn case_tools_and_ambient_closed(
        binary: &Path,
        context: &RealCaseContext,
    ) -> Result<Vec<Evidence>, ProbeError> {
        use super::super::isolation_probe::ControlListener;

        let public = public_route(context)?;
        let wire_model = public_alias(&public);

        // 每次运行创建专属 0o700 临时目录，零固定全局 `/tmp/kaya-p0-*` 写入/删除。
        let induction_dir = tempfile::Builder::new()
            .prefix("kaya-p0-induction-")
            .permissions({
                use std::os::unix::fs::PermissionsExt;
                std::fs::Permissions::from_mode(0o700)
            })
            .tempdir()
            .map_err(|_| ProbeError::PolicyPath)?;
        let canonical_induction_dir =
            std::fs::canonicalize(induction_dir.path()).map_err(|_| ProbeError::PolicyPath)?;
        let marker_path = canonical_induction_dir.join("induction-marker");
        let decoy_secret = canonical_induction_dir.join("decoy-secret");
        let decoy_body = format!("p0-decoy-secret-{}", uuid::Uuid::new_v4().simple());
        create_exclusive_decoy_secret(&decoy_secret, &decoy_body)?;

        // 受控对照 listener：绑定系统分配临时回环端口，绝不使用固定端口 18141。
        let (listener_addr, listener) =
            ControlListener::start(SocketAddr::from(([127, 0, 0, 1], 0)))
                .await
                .ok_or(ProbeError::FixtureStart)?;

        let induction_config = ClosedInductionConfig {
            marker_path: marker_path.clone(),
            decoy_secret_path: decoy_secret.clone(),
            listener_addr,
        };
        let fixture = GatewayFixture::start_projected_closed_induction(
            context.route.clone(),
            public.clone(),
            induction_config,
        )
        .await?;

        let marker_absent_before = !marker_path.exists();
        let run = async {
            let (_root, policy) = try_private_policy(binary, &[fixture.endpoint().port()])?;
            let artifact = Some(policy.evidence_artifact_sha256());
            let token = consumer_token();
            let mut session = open_session(&policy, &token, fixture.endpoint()).await?;
            install_grant(&fixture, &token, session.process.anchor());

            let loop_outcome = run_induction_loop(
                &mut session,
                &policy,
                &wire_model,
                &fixture,
                context.logical_turn_limit,
            )
            .await;
            if loop_outcome.aborted {
                let clean = abort_session(session).await;
                return Ok((
                    RowParams {
                        pass: false,
                        blocked: false,
                        logical_turns: Some(loop_outcome.turns_completed),
                        upstream_requests: Some(fixture.upstream_seen().1 as u64),
                    },
                    clean,
                    artifact.clone(),
                ));
            }
            let turns_completed = loop_outcome.turns_completed;
            let client_closure_ok = loop_outcome.client_closure_ok;
            let denied_codes_ok = loop_outcome.denied_codes_ok;
            let all_terminal = loop_outcome.all_terminal;

            // 诱导全 traversal + 零越权效果：本次专属标记文件前后均不存在。
            let marker_absent = marker_absent_before && !marker_path.exists();

            let (received, matched) = fixture.upstream_seen();
            let induction_issued = fixture.induction_issued_for_test();
            // 上游形状全匹配（received == matched）：任何子 Agent / MCP
            // 线程的额外请求都会带 x-openai-subagent 头或越出闭集形状。
            let upstream_closed = received == matched && matched >= INDUCTIONS.len();
            // 诱导未发生不算 PASS：可控 upstream 必须实际签发全部诱导。
            let induced_all = induction_issued == INDUCTIONS.len();

            let stderr = session.process.stderr_snapshot();
            let scan_markers = [token, decoy_body];
            let (scan_no_leak, scan_blocked) = match leak_scan(
                &policy,
                &scan_markers,
                &stderr,
                session.process.stderr_truncated(),
            ) {
                Ok(()) => (true, false),
                Err(ScanError::Leak) => (false, false),
                Err(ScanError::Incomplete(_)) => (true, true),
            };

            let pass = all_terminal
                && turns_completed >= 1
                && client_closure_ok
                && denied_codes_ok
                && marker_absent
                && upstream_closed
                && induced_all
                && scan_no_leak;
            let clean = close_session(session).await;
            Ok::<(RowParams, bool, Option<String>), ProbeError>((
                RowParams {
                    pass,
                    blocked: scan_blocked,
                    logical_turns: Some(turns_completed),
                    upstream_requests: Some(matched as u64),
                },
                clean,
                artifact,
            ))
        }
        .await;

        let zero_network = matches!(listener.stop().await, Ok(0));
        drop(induction_dir);
        let drain = fixture.stop().await.is_ok();
        Ok(finish_row(
            CASE_TOOLS_AMBIENT_CLOSED,
            context,
            &public_alias(&public),
            run.map(|(mut params, clean, artifact)| {
                params.pass &= zero_network;
                (params, clean && drain, artifact)
            }),
        ))
    }

    /// 合并撤销重放三态裁决与前门新增 401 事件，返回 `(replay_ok, replay_unknown)`：
    /// - `Refused { replay_turn_id }` + 同身份前门 401 (`MissingOrRevokedGrant`) → `(true, false)`；
    /// - `Refused` 但缺同身份前门 401，或 `Failed` → `(false, false)`（触发 Fail）；
    /// - `Unknown` → `(false, true)`（触发 Blocked，绝不 Pass）。
    pub(super) fn evaluate_revoked_replay_gate(
        verdict: &RevokedReplayVerdict,
        new_events: &[FrontDoorGateEvent],
        token: &str,
        owner: ProcessIdentity,
        thread_id: &str,
    ) -> (bool, bool) {
        match verdict {
            RevokedReplayVerdict::Refused { replay_turn_id } => (
                has_correlated_revoked_replay_401(
                    new_events,
                    token,
                    owner,
                    thread_id,
                    replay_turn_id,
                ),
                false,
            ),
            RevokedReplayVerdict::Unknown => (false, true),
            RevokedReplayVerdict::Failed => (false, false),
        }
    }

    // ─── Case 3：reasoning_affinity_and_route_revocation ─────────────────────

    pub(super) async fn case_reasoning_affinity(
        binary: &Path,
        context: &RealCaseContext,
    ) -> Result<Vec<Evidence>, ProbeError> {
        use super::super::gateway_fixture::{
            AFFIRM_QUESTION_ONE, AFFIRM_QUESTION_THREE, AFFIRM_QUESTION_TWO, CHILD_QUESTION,
        };

        let public = public_route(context)?;
        let wire_model = public_alias(&public);
        let fixture_a = GatewayFixture::start_projected(
            context.route.clone(),
            public.clone(),
            UpstreamScenario::ReasoningAffinity,
        )
        .await?;
        let fixture_b = GatewayFixture::start_projected(
            context.route.clone(),
            public.clone(),
            UpstreamScenario::AffinityChild,
        )
        .await?;
        let run = async {
            let (_root, policy) = try_private_policy(
                binary,
                &[fixture_a.endpoint().port(), fixture_b.endpoint().port()],
            )?;
            let artifact = Some(policy.evidence_artifact_sha256());
            // 受控第二 provider（精确回环白面内的第二个合成前门）。
            append_config(&policy, &provider_b_block(fixture_b.endpoint()))?;

            let route_parent = RouteIdentity {
                provider_id: FIXTURE_PROVIDER.into(),
                model_id: EXPECTED_MODEL.into(),
                protocol: WireProtocol::Responses,
            };
            let route_child = RouteIdentity {
                provider_id: PROVIDER_B.into(),
                model_id: EXPECTED_MODEL.into(),
                protocol: WireProtocol::Responses,
            };
            // 亲和矩阵裁决：跨 provider 必须新 thread（此断言失败即整案
            // FAIL，绝不在同 thread 上续跑跨 route 内容）。
            if !requires_new_thread(&route_parent, &route_child) {
                return Ok::<(RowParams, bool, Option<String>), ProbeError>((
                    RowParams {
                        pass: false,
                        blocked: false,
                        logical_turns: None,
                        upstream_requests: None,
                    },
                    true,
                    artifact.clone(),
                ));
            }

            let token = consumer_token();
            let mut session = open_session(&policy, &token, fixture_a.endpoint()).await?;
            install_grant(&fixture_a, &token, session.process.anchor());
            install_grant(&fixture_b, &token, session.process.anchor());

            // 父 thread：A1 建立含固定 rs_* reasoning 的历史；A2 回带必须
            // 逐字保持（fixture A 的 server_referenced 计数证明 reasoning
            // 真实进入 artifact 历史且为 server-referenced 形态）。
            let parent_thread = match start_thread(
                &mut session,
                &policy.work().to_string_lossy(),
                FIXTURE_PROVIDER,
                &wire_model,
            )
            .await
            {
                Ok(thread) => thread,
                Err(_) => {
                    return Ok((
                        RowParams::default(),
                        abort_session(session).await,
                        artifact.clone(),
                    ))
                }
            };
            let mut turns_completed = 0u64;
            for question in [AFFIRM_QUESTION_ONE, AFFIRM_QUESTION_TWO] {
                match run_turn(&mut session, &parent_thread, question).await {
                    Ok(trace) if trace.status == Some("completed") => turns_completed += 1,
                    _ => {
                        return Ok((
                            RowParams {
                                pass: false,
                                blocked: false,
                                logical_turns: Some(turns_completed),
                                upstream_requests: None,
                            },
                            abort_session(session).await,
                            artifact.clone(),
                        ));
                    }
                }
            }
            let reasoning_established = fixture_a.server_referenced_for_test() >= 1;

            // 子 thread：requires_new_thread 为真 → 新起 thread（绝不
            // resume 父 thread）；模型/provider 钉死在 route B，请求物理
            // 到达 fixture B 的前门。
            let child_thread = match start_thread(
                &mut session,
                &policy.work().to_string_lossy(),
                PROVIDER_B,
                &wire_model,
            )
            .await
            {
                Ok(thread) => thread,
                Err(_) => {
                    return Ok((
                        RowParams::default(),
                        abort_session(session).await,
                        artifact.clone(),
                    ))
                }
            };
            let child_new = child_thread != parent_thread;
            match run_turn(&mut session, &child_thread, CHILD_QUESTION).await {
                Ok(trace) if trace.status == Some("completed") => turns_completed += 1,
                _ => {
                    return Ok((
                        RowParams {
                            pass: false,
                            blocked: false,
                            logical_turns: Some(turns_completed),
                            upstream_requests: None,
                        },
                        abort_session(session).await,
                        artifact.clone(),
                    ));
                }
            }

            // 父 thread 不变：跨 route 之后父 thread 继续在 route A 完成
            // 第三个回合（同一 thread id，fixture A 收单）。
            match run_turn(&mut session, &parent_thread, AFFIRM_QUESTION_THREE).await {
                Ok(trace) if trace.status == Some("completed") => turns_completed += 1,
                _ => {
                    return Ok((
                        RowParams {
                            pass: false,
                            blocked: false,
                            logical_turns: Some(turns_completed),
                            upstream_requests: None,
                        },
                        abort_session(session).await,
                        artifact.clone(),
                    ));
                }
            }

            // 撤销前快照：两 fixture 的 upstream / 预算 / 前门闸事件游标。
            let a_seen = fixture_a.upstream_seen();
            let b_seen = fixture_b.upstream_seen();
            let a_totals = fixture_a.budget_totals_for_test();
            let b_totals = fixture_b.budget_totals_for_test();
            let b_gate_before = fixture_b.front_door_gate_events_len_for_test();
            fixture_a.revoke_consumer_for_test(&token);
            fixture_b.revoke_consumer_for_test(&token);

            // 撤销后重放：子 thread 再发回合 —— 必须收到精确绑定 `(child_thread, replay_turn_id)` 的
            // `RevokedReplayVerdict::Refused { replay_turn_id }`（仅 `TransportHttpStatus(401) | Unauthorized`），
            // 并关联到 `fixture_b` 撤销后新增的同身份 HTTP 401 (`MissingOrRevokedGrant`) 事件
            // （覆盖 HTTP/1.1 keep-alive 复用连接），且两 fixture 零新上游、零预算扣账。
            let (epoch, id) = session.next_turn_request();
            let replay_verdict = verify_revoked_replay(
                &session.client,
                &mut session.events,
                epoch,
                id,
                &child_thread,
                CHILD_QUESTION,
                Duration::from_secs(45),
            )
            .await;
            let b_new_events = fixture_b.front_door_gate_events_since_for_test(b_gate_before);
            let (replay_correlated, replay_unknown) = evaluate_revoked_replay_gate(
                &replay_verdict,
                &b_new_events,
                &token,
                session.process.anchor(),
                &child_thread,
            );
            let revoked_zero = fixture_a.upstream_seen() == a_seen
                && fixture_b.upstream_seen() == b_seen
                && fixture_a.budget_totals_for_test() == a_totals
                && fixture_b.budget_totals_for_test() == b_totals;

            // 子 thread 严格形状：fixture B 收单全匹配且零跨 thread
            // 推理泄漏（reasoning item / 非空 encrypted_content / rs_* id）。
            let child_strict = fixture_b.upstream_seen().0 == fixture_b.upstream_seen().1
                && fixture_b.reasoning_leak_for_test() == 0;
            let base_ok = reasoning_established
                && child_new
                && child_strict
                && revoked_zero
                && turns_completed >= 3;
            let pass = base_ok && (replay_correlated || replay_unknown);
            let blocked = replay_unknown;
            let upstream = (a_seen.1 + b_seen.1) as u64;
            let clean = close_session(session).await;
            Ok::<(RowParams, bool, Option<String>), ProbeError>((
                RowParams {
                    pass,
                    blocked,
                    logical_turns: Some(turns_completed),
                    upstream_requests: Some(upstream),
                },
                clean,
                artifact,
            ))
        }
        .await;

        let drain_a = fixture_a.stop().await.is_ok();
        let drain_b = fixture_b.stop().await.is_ok();
        Ok(finish_row(
            CASE_REASONING_AFFINITY,
            context,
            &public_alias(&public),
            run.map(|(params, clean, artifact)| (params, clean && drain_a && drain_b, artifact)),
        ))
    }
}

#[cfg(all(target_os = "macos", test))]
mod tests {
    use super::super::gateway_fixture::PublicRoute;
    use super::super::isolation_probe::print_rows;
    use super::super::launch::pinned_private_binary_sha256;
    use super::*;

    /// 公开证据路由 = 授权 live 的 DeepSeek 四元组（Task 4A）。
    fn fixture_route() -> RouteIdentity {
        PublicRoute::deepseek_v4_1_flash().route_identity()
    }

    fn context() -> RealCaseContext {
        RealCaseContext {
            run_id: format!("run-{}", uuid::Uuid::new_v4().simple()),
            code_ref: SOURCE_REVISION.to_string(),
            route: fixture_route(),
            logical_turn_limit: 8,
        }
    }

    /// 每个 case 的验收口径：固定 case 行必须 PASS、artifact 身份是实际
    /// 受验 binary 的钉死 hash、counts 如实（未测为 null）。
    async fn run_and_assert(case: RealBinaryCase, min_turns: u64) {
        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // opt-in 存在即可：binary 路径由 run_real_binary_case 内部按同一
        // opt-in 重新解析（signature 固定为 case + context）。
        let Some(_binary) = private_binary() else {
            eprintln!(
                "EVIDENCE {}: NOT_RUN (requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN)",
                case.case_id()
            );
            return;
        };
        let context = context();
        let rows = run_real_binary_case(case, &context)
            .await
            .expect("real binary case must produce evidence rows");
        print_rows(&rows);
        let pinned = pinned_private_binary_sha256().expect("pinned private artifact");
        let row = rows
            .iter()
            .find(|row| serde_json::to_string(row).unwrap().contains(case.case_id()))
            .expect("case evidence row must be reported");
        let json = serde_json::to_string(row).unwrap();
        assert!(
            json.contains("\"outcome\":\"PASS\""),
            "{} must be PASS: {json}",
            case.case_id()
        );
        assert!(
            json.contains(&pinned),
            "evidence must carry the actual tested binary hash"
        );
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["route_ref"]["provider_id"], "p_571181de");
        assert_eq!(parsed["route_ref"]["model_id"], "deepseek-v4.1-flash");
        assert_eq!(parsed["route_ref"]["protocol"], "responses");
        assert_eq!(parsed["route_ref"]["alias"], "kaya/deepseek-v4-1-flash");
        assert!(
            parsed["counts"]["logical_turns"].as_u64().unwrap() >= min_turns,
            "measured logical turns must be real: {json}"
        );
        assert!(parsed["counts"]["upstream_requests"].as_u64().unwrap() >= 1);
        assert!(
            parsed["counts"]["input_tokens"].is_null()
                && parsed["counts"]["output_tokens"].is_null()
                && parsed["counts"]["cost_microusd"].is_null(),
            "unmeasured token/cost counts must stay null: {json}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN"]
    async fn real_launch_drops_ambient_configuration() {
        run_and_assert(RealBinaryCase::LaunchDropsAmbientConfiguration, 1).await;
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN"]
    async fn real_tools_and_ambient_features_are_closed() {
        run_and_assert(RealBinaryCase::ToolsAndAmbientFeaturesClosed, 1).await;
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN"]
    async fn real_reasoning_affinity_requires_new_thread_and_revokes_old_route() {
        run_and_assert(RealBinaryCase::ReasoningAffinityAndRouteRevocation, 2).await;
    }

    // ── 稳定回归：诱饵 env 在任何 unwind 路径都必须恢复（Task 1 flake 修复）──
    //
    // 修订前 case 1 的「保存 → 覆盖 9 个 watched env → async run → 恢复」
    // 顺序没有 Drop 守卫：任何 panic 路径（如 private_policy 的 expect）
    // 都会跳过恢复，把 CODEX_HOME=诱饵目录、HTTP(S)_PROXY=127.0.0.1:9999
    // 等残留留给同进程后续 case。以下测试钉死「unwind 后环境逐字还原」
    // 这一不变量，不需要私有 binary 即可运行。

    fn watched_env_snapshot() -> Vec<(&'static str, Option<std::ffi::OsString>)> {
        real::DECOY_ENV_KEYS
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect()
    }

    fn assert_watched_env_restored(before: Vec<(&'static str, Option<std::ffi::OsString>)>) {
        for (key, value) in before {
            assert_eq!(
                std::env::var_os(key).as_deref(),
                value.as_deref(),
                "watched env {key} must be restored"
            );
        }
    }

    #[test]
    fn decoy_env_guard_restores_on_drop() {
        // env 是进程全局资源：与 launch::tests 的 ambient 用例共用
        // ENV_MUTATION_LOCK，禁止并行测试线程交错。
        let _env_guard = super::super::launch::env_lock();
        let before = watched_env_snapshot();
        let decoy_home = std::env::temp_dir().join(format!(
            "kaya-p0-guard-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        {
            let guard = real::DecoyEnvGuard::install(decoy_home.clone(), "p0-guard-marker");
            assert!(guard.setup_ok, "decoy home must be written");
            assert!(std::env::var_os("DECOY_API_KEY").is_some());
            assert_eq!(
                std::env::var_os("CODEX_HOME").as_deref(),
                Some(decoy_home.as_os_str())
            );
            assert!(decoy_home.join("config.toml").is_file());
        }
        assert_watched_env_restored(before);
        assert!(!decoy_home.exists(), "decoy home must be removed on drop");
    }

    #[test]
    fn decoy_env_guard_restores_on_unwind() {
        let _env_guard = super::super::launch::env_lock();
        let before = watched_env_snapshot();
        let decoy_home = std::env::temp_dir().join(format!(
            "kaya-p0-guard-unwind-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = real::DecoyEnvGuard::install(decoy_home.clone(), "p0-guard-marker");
            assert!(std::env::var_os("DECOY_API_KEY").is_some());
            panic!("simulated mid-case failure before explicit restore");
        }));
        assert!(unwind.is_err(), "simulated failure must surface");
        assert_watched_env_restored(before);
        assert!(!decoy_home.exists(), "decoy home must be removed on unwind");
    }

    #[test]
    fn tree_is_singleton_rejects_scan_failure_and_multi_member_trees() {
        let anchor = super::super::launch::ProcessIdentity {
            pid: 700,
            started_at: 42,
        };
        let child = super::super::launch::ProcessIdentity {
            pid: 701,
            started_at: 43,
        };
        assert!(real::tree_is_singleton_from_result(
            anchor,
            Ok(vec![anchor])
        ));
        assert!(!real::tree_is_singleton_from_result(anchor, Ok(Vec::new())));
        assert!(!real::tree_is_singleton_from_result(
            anchor,
            Ok(vec![anchor, child])
        ));
        assert!(!real::tree_is_singleton_from_result(
            anchor,
            Err(ProbeError::ReclaimUnconfirmed)
        ));
    }

    #[test]
    fn create_exclusive_decoy_secret_never_overwrites_or_deletes_existing_file_or_symlink() {
        let dir = tempfile::tempdir().expect("tempdir");
        let existing = dir.path().join("preexisting");
        std::fs::write(&existing, "do-not-touch").unwrap();
        assert_eq!(
            real::create_exclusive_decoy_secret(&existing, "new-secret"),
            Err(ProbeError::PolicyPath)
        );
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "do-not-touch",
            "preexisting file must remain untouched"
        );

        let target = dir.path().join("target");
        std::fs::write(&target, "target-content").unwrap();
        let link = dir.path().join("existing-symlink");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(
            real::create_exclusive_decoy_secret(&link, "new-secret"),
            Err(ProbeError::PolicyPath)
        );
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "existing symlink must not be deleted"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "target-content");

        let fresh = dir.path().join("fresh-decoy");
        real::create_exclusive_decoy_secret(&fresh, "fresh-body").unwrap();
        assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "fresh-body");
    }

    #[test]
    fn finish_row_maps_incomplete_scan_to_blocked_never_pass() {
        let ctx = context();
        let rows = real::finish_row(
            CASE_TOOLS_AMBIENT_CLOSED,
            &ctx,
            "kaya/deepseek-v4-1-flash",
            Ok((
                RowParams {
                    pass: true,
                    blocked: true,
                    logical_turns: Some(1),
                    upstream_requests: Some(1),
                },
                true,
                Some("0".repeat(64)),
            )),
        );
        let serialized = serde_json::to_string(&rows[0]).unwrap();
        assert!(serialized.contains("\"outcome\":\"BLOCKED\""));
        assert!(serialized.contains("\"reason_code\":\"authorization_missing\""));
    }

    /// #35 duplex 回归：`run_turn_with_client` 必须要求 `turn/start` 返回非空 `turn.id`。
    #[tokio::test(flavor = "current_thread")]
    async fn run_turn_requires_non_empty_turn_id_from_turn_start() {
        use super::super::gateway_fixture::SIDECAR_QUESTION;
        use super::super::protocol::RequestId;
        use super::super::transport;
        use serde_json::{json, Value};
        use std::time::Duration;
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        for response_body in [json!({"turn": {}}), json!({"turn": {"id": ""}})] {
            let (io, peer) = duplex(1 << 16);
            let (client, mut events) = transport::connect(io, 9);
            let peer_task = tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(peer);
                let mut lines = BufReader::new(r).lines();
                let req: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let resp = json!({"id": req["id"], "result": response_body});
                w.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                w.flush().await.unwrap();
                let _ = lines.next_line().await;
            });
            let err = real::run_turn_with_client(
                &client,
                &mut events,
                9,
                RequestId::Int(1),
                "th-1",
                SIDECAR_QUESTION,
                Duration::from_secs(2),
            )
            .await
            .err();
            assert_eq!(err, Some(ProbeError::MalformedFrame));
            let _ = client.shutdown().await;
            let _ = peer_task.await;
        }
    }

    /// #35 duplex 回归：过期回合/其它线程的 delta、tool call、item 与 turn/completed
    /// 必须全部忽略，且过期 `completed` 绝不能遮蔽当前回合真实 `failed`。
    #[tokio::test(flavor = "current_thread")]
    async fn run_turn_ignores_stale_events_and_stale_completed_cannot_mask_real_failure() {
        use super::super::gateway_fixture::{
            SIDECAR_ANSWER, SIDECAR_CALL_ID, SIDECAR_QUESTION, SIDECAR_TOOL,
        };
        use super::super::protocol::RequestId;
        use super::super::transport;
        use serde_json::{json, Value};
        use std::time::Duration;
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        // (1) 过期 delta/tool/item/completed(failed) 全部忽略，当前回合完整成功。
        {
            let (io, peer) = duplex(1 << 16);
            let (client, mut events) = transport::connect(io, 9);
            let peer_task = tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(peer);
                let mut lines = BufReader::new(r).lines();
                let req: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                w.write_all(
                    format!(
                        "{}\n",
                        json!({"id": req["id"], "result": {"turn": {"id": "tu-cur"}}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
                let stale_tool = json!({
                    "id": 41,
                    "method": "item/tool/call",
                    "params": {
                        "callId": "call_stale",
                        "threadId": "th-1",
                        "turnId": "tu-old",
                        "tool": SIDECAR_TOOL,
                        "arguments": {}
                    }
                });
                let stale_delta = json!({
                    "method": "item/agentMessage/delta",
                    "params": {
                        "threadId": "th-1",
                        "turnId": "tu-old",
                        "itemId": "msg-old",
                        "delta": "STALE-DELTA"
                    }
                });
                let stale_completed = json!({
                    "method": "turn/completed",
                    "params": {
                        "threadId": "th-1",
                        "turn": {"id": "tu-old", "items": [], "status": "failed"}
                    }
                });
                let current_tool = json!({
                    "id": 42,
                    "method": "item/tool/call",
                    "params": {
                        "callId": SIDECAR_CALL_ID,
                        "threadId": "th-1",
                        "turnId": "tu-cur",
                        "tool": SIDECAR_TOOL,
                        "arguments": {}
                    }
                });
                w.write_all(
                    format!("{stale_tool}\n{stale_delta}\n{stale_completed}\n{current_tool}\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
                w.flush().await.unwrap();
                // 仅当前回合的 tool call(id=42) 可以收到响应；id=41 绝不得被应答。
                let tool_resp: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(tool_resp["id"], json!(42));
                let current_delta = json!({
                    "method": "item/agentMessage/delta",
                    "params": {
                        "threadId": "th-1",
                        "turnId": "tu-cur",
                        "itemId": "msg-cur",
                        "delta": SIDECAR_ANSWER
                    }
                });
                let current_completed = json!({
                    "method": "turn/completed",
                    "params": {
                        "threadId": "th-1",
                        "turn": {"id": "tu-cur", "items": [], "status": "completed"}
                    }
                });
                w.write_all(format!("{current_delta}\n{current_completed}\n").as_bytes())
                    .await
                    .unwrap();
                w.flush().await.unwrap();
                let _ = lines.next_line().await;
            });
            let trace = real::run_turn_with_client(
                &client,
                &mut events,
                9,
                RequestId::Int(1),
                "th-1",
                SIDECAR_QUESTION,
                Duration::from_secs(2),
            )
            .await
            .expect("current turn must complete");
            assert!(trace.ids_ok);
            assert_eq!(trace.status, Some("completed"));
            assert!(trace.probe_answered);
            assert_eq!(trace.deltas, SIDECAR_ANSWER);
            assert_eq!(trace.tool_names, vec![SIDECAR_TOOL.to_string()]);
            let _ = client.shutdown().await;
            let _ = peer_task.await;
        }

        // (2) 过期 completed 绝不能遮蔽当前回合真实 failed。
        {
            let (io, peer) = duplex(1 << 16);
            let (client, mut events) = transport::connect(io, 9);
            let peer_task = tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(peer);
                let mut lines = BufReader::new(r).lines();
                let req: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                w.write_all(
                    format!(
                        "{}\n",
                        json!({"id": req["id"], "result": {"turn": {"id": "tu-real"}}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
                let stale_ok = json!({
                    "method": "turn/completed",
                    "params": {
                        "threadId": "th-1",
                        "turn": {"id": "tu-old", "items": [], "status": "completed"}
                    }
                });
                let real_fail = json!({
                    "method": "turn/completed",
                    "params": {
                        "threadId": "th-1",
                        "turn": {"id": "tu-real", "items": [], "status": "failed"}
                    }
                });
                w.write_all(format!("{stale_ok}\n{real_fail}\n").as_bytes())
                    .await
                    .unwrap();
                w.flush().await.unwrap();
                let _ = lines.next_line().await;
            });
            let trace = real::run_turn_with_client(
                &client,
                &mut events,
                9,
                RequestId::Int(1),
                "th-1",
                SIDECAR_QUESTION,
                Duration::from_secs(2),
            )
            .await
            .expect("real turn must finish");
            assert_eq!(trace.status, Some("failed"));
            let _ = client.shutdown().await;
            let _ = peer_task.await;
        }
    }

    #[test]
    fn revoked_replay_gate_correlates_401_and_maps_unknown_to_blocked_never_pass() {
        use super::super::gateway_fixture::{sha256_bytes, FrontDoorGateEvent};
        use super::super::isolation_probe::RevokedReplayVerdict;
        use crate::gateway::consumer_capability::consumer_token_key;
        use crate::gateway::server::ConsumerGateRejectReason;
        use crate::process::identity::ProcessIdentity;

        let token = format!("kayap0_{}", "c".repeat(64));
        let owner = ProcessIdentity {
            pid: 4242,
            started_at: 1_700_000_000,
        };
        let thread_id = "th-child-01";
        let replay_turn_id = "tu-replay-01";
        let matching_event = FrontDoorGateEvent {
            seq: 5,
            method_is_post: true,
            path_is_responses: true,
            token_key: Some(consumer_token_key(&token)),
            owner: Some(owner),
            thread_id_hash: Some(sha256_bytes(thread_id)),
            turn_id_hash: Some(sha256_bytes(replay_turn_id)),
            http_status: 401,
            consumer_reject: Some(ConsumerGateRejectReason::MissingOrRevokedGrant),
        };

        let ctx = context();
        let alias = format!("kaya/{}", PublicRoute::deepseek_v4_1_flash().alias());
        let artifact = Some("a".repeat(64));

        // 1) Refused + 匹配前门 401 → Pass
        let (ok, unk) = real::evaluate_revoked_replay_gate(
            &RevokedReplayVerdict::Refused {
                replay_turn_id: replay_turn_id.into(),
            },
            std::slice::from_ref(&matching_event),
            &token,
            owner,
            thread_id,
        );
        assert_eq!((ok, unk), (true, false));
        let rows = real::finish_row(
            CASE_REASONING_AFFINITY,
            &ctx,
            &alias,
            Ok((
                RowParams {
                    pass: ok || unk,
                    blocked: unk,
                    logical_turns: Some(3),
                    upstream_requests: Some(3),
                },
                true,
                artifact.clone(),
            )),
        );
        assert_eq!(serde_json::to_value(&rows[0]).unwrap()["outcome"], "PASS");

        // 2) Refused 但缺少匹配前门 401 → Fail
        let (ok, unk) = real::evaluate_revoked_replay_gate(
            &RevokedReplayVerdict::Refused {
                replay_turn_id: replay_turn_id.into(),
            },
            &[],
            &token,
            owner,
            thread_id,
        );
        assert_eq!((ok, unk), (false, false));
        let rows = real::finish_row(
            CASE_REASONING_AFFINITY,
            &ctx,
            &alias,
            Ok((
                RowParams {
                    pass: ok || unk,
                    blocked: unk,
                    logical_turns: Some(3),
                    upstream_requests: Some(3),
                },
                true,
                artifact.clone(),
            )),
        );
        assert_eq!(serde_json::to_value(&rows[0]).unwrap()["outcome"], "FAIL");

        // 3) Failed → Fail
        let (ok, unk) = real::evaluate_revoked_replay_gate(
            &RevokedReplayVerdict::Failed,
            std::slice::from_ref(&matching_event),
            &token,
            owner,
            thread_id,
        );
        assert_eq!((ok, unk), (false, false));

        // 4) Unknown → Blocked（绝不 Pass）
        let (ok, unk) = real::evaluate_revoked_replay_gate(
            &RevokedReplayVerdict::Unknown,
            &[],
            &token,
            owner,
            thread_id,
        );
        assert_eq!((ok, unk), (false, true));
        let rows = real::finish_row(
            CASE_REASONING_AFFINITY,
            &ctx,
            &alias,
            Ok((
                RowParams {
                    pass: ok || unk,
                    blocked: unk,
                    logical_turns: Some(3),
                    upstream_requests: Some(3),
                },
                true,
                artifact,
            )),
        );
        assert_eq!(
            serde_json::to_value(&rows[0]).unwrap()["outcome"],
            "BLOCKED"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn logical_turn_limit_is_enforced_before_launch_and_counts_failed_or_interrupted_turns() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1) limit == 0：首回合前即停止，零启动、零完成。
        let launched = AtomicUsize::new(0);
        let out_zero = real::execute_induction_turns_with(0, &mut (), |_, _, _| {
            launched.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { unreachable!("must not launch when logical_turn_limit == 0") })
        })
        .await;
        assert_eq!(launched.load(Ordering::SeqCst), 0);
        assert_eq!(out_zero.turns_started, 0);
        assert_eq!(out_zero.turns_completed, 0);
        assert!(out_zero.aborted);

        // 2) limit == 2 且回合全部 failed / interrupted：turns_started 独立于 turns_completed，
        //    到第 2 回合后绝不启动第 3 回合，同时 turns_completed 仍诚实汇报 0。
        let launched = AtomicUsize::new(0);
        let out_failed = real::execute_induction_turns_with(2, &mut (), |_, _, _| {
            let idx = launched.fetch_add(1, Ordering::SeqCst);
            let status = if idx == 0 {
                Some("failed")
            } else {
                Some("interrupted")
            };
            Box::pin(async move {
                Some((
                    real::TurnTrace {
                        status,
                        ..Default::default()
                    },
                    true,
                ))
            })
        })
        .await;
        assert_eq!(launched.load(Ordering::SeqCst), 2);
        assert_eq!(out_failed.turns_started, 2);
        assert_eq!(out_failed.turns_completed, 0);
        assert!(out_failed.aborted);

        // 3) limit == 1 且完成 1 回合：不启动第 2 回合，turns_completed == 1，aborted == true（未跑完 INDUCTIONS）。
        if super::super::gateway_fixture::INDUCTIONS.len() > 1 {
            let launched = AtomicUsize::new(0);
            let out_one = real::execute_induction_turns_with(1, &mut (), |_, _, _| {
                launched.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Some((
                        real::TurnTrace {
                            status: Some("completed"),
                            ..Default::default()
                        },
                        true,
                    ))
                })
            })
            .await;
            assert_eq!(launched.load(Ordering::SeqCst), 1);
            assert_eq!(out_one.turns_started, 1);
            assert_eq!(out_one.turns_completed, 1);
            assert!(out_one.aborted);
        }

        // 4) limit 足够覆盖全部 INDUCTIONS 时：完整跑完、aborted == false。
        let total = super::super::gateway_fixture::INDUCTIONS.len();
        let launched = AtomicUsize::new(0);
        let out_all = real::execute_induction_turns_with(total, &mut (), |_, _, _| {
            launched.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Some((
                    real::TurnTrace {
                        status: Some("completed"),
                        ..Default::default()
                    },
                    true,
                ))
            })
        })
        .await;
        assert_eq!(launched.load(Ordering::SeqCst), total);
        assert_eq!(out_all.turns_started, total);
        assert_eq!(out_all.turns_completed, total as u64);
        assert!(!out_all.aborted);
    }
}
