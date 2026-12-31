//! consumer grant 纯核验测试:固定 fixture、无环境无网络,owner 由参数注入,
//! 覆盖全部负向组合。零上游 / 零预算扣账由真实 handler 回归另行证明
//! (见 `codex_qualification::gateway_fixture::tests`),不由纯 verify 伪造。

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

use super::*;
use crate::gateway::state::EntryRoute;
use crate::process::identity::ProcessIdentity;

const ENDPOINT_PORT: u16 = 18100;
const PEER_PORT: u16 = 50000;
const SCOPE: &str = "scope-fixture";
const PROVIDER: &str = "p0_fixture";
const MODEL: &str = "qualification-model";
const ALIAS: &str = "qualification-fixture";
const PID: i32 = 4242;
const STARTED_AT: u64 = 777;
const GRANT_REVISION: u64 = 7;

struct VerifyFixture {
    grant: ConsumerGrant,
    route: Option<EntryRoute>,
    revision: u64,
    connection: Option<AcceptedConnection>,
    owner: Result<ProcessIdentity, ProcessIdentityError>,
    now: u64,
}

fn endpoint() -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, ENDPOINT_PORT))
}

fn peer() -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, PEER_PORT))
}

fn base_fixture() -> VerifyFixture {
    VerifyFixture {
        grant: ConsumerGrant {
            scope_id: SCOPE.into(),
            endpoint: endpoint(),
            process: ProcessIdentity {
                pid: PID,
                started_at: STARTED_AT,
            },
            route: ConsumerRouteIdentity {
                provider_id: PROVIDER.into(),
                model_id: MODEL.into(),
                protocol: Protocol::OpenAiResponses,
                alias: ALIAS.into(),
            },
            kind: ConsumerKind::CodexSidecar,
            expires_at: 200,
            revision: GRANT_REVISION,
        },
        route: Some(EntryRoute {
            provider_id: PROVIDER.into(),
            model: MODEL.into(),
            protocol: Some(Protocol::OpenAiResponses),
            alias: ALIAS.into(),
            ..EntryRoute::default()
        }),
        revision: GRANT_REVISION,
        connection: Some(AcceptedConnection {
            local: endpoint(),
            peer: peer(),
        }),
        owner: Ok(ProcessIdentity {
            pid: PID,
            started_at: STARTED_AT,
        }),
        now: 100,
    }
}

fn rejected(change: impl FnOnce(&mut VerifyFixture)) -> VerifyFixture {
    let mut fixture = base_fixture();
    change(&mut fixture);
    fixture
}

fn run(fixture: &VerifyFixture) -> Result<(), ConsumerRejection> {
    verify(
        &fixture.grant,
        fixture.route.as_ref(),
        fixture.revision,
        fixture.connection,
        fixture.owner,
        fixture.now,
    )
}

#[test]
fn consumer_token_key_is_sha256_hex_and_scope_id_is_random() {
    let key = consumer_token_key("kayap0_fixture");
    assert_eq!(key.len(), 64);
    assert!(key
        .bytes()
        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    // 命名空间隔离:普通占位 token 的 key 与 consumer key 只是 hash 索引,
    // token 本体绝不落快照;两个不同 token 的 key 不同。
    assert_ne!(
        consumer_token_key("kayap0_fixture"),
        consumer_token_key("kayap0_fixture_other")
    );
    // scope id 随机:连续生成不得重复,且不由 model / path / header 推导。
    let a = new_scope_id();
    let b = new_scope_id();
    assert_ne!(a, b);
    assert_eq!(a.len(), 36);
}

#[test]
fn grant_debug_never_contains_a_token_because_grants_carry_none() {
    // grant 结构上不含 token 字段;Debug 输出不得凭空出现 token 形态文本
    // (快照 consumers 的 key 才是 token hash,值里没有任何可还原材料)。
    let grant = base_fixture().grant;
    let text = format!("{grant:?}");
    assert!(
        !text.contains("kayap0_"),
        "grant Debug 不得含 token: {text}"
    );
    assert!(text.contains("CodexSidecar"));
}

#[test]
fn verify_accepts_base_fixture() {
    assert_eq!(run(&base_fixture()), Ok(()));
}

#[test]
fn verify_denies_every_negative_combination() {
    let cases = vec![
        ("expired", rejected(|c| c.grant.expires_at = c.now)),
        (
            "not_yet_valid_window_edge",
            rejected(|c| c.now = c.grant.expires_at),
        ),
        (
            "wrong_process",
            rejected(|c| {
                c.owner = Ok(ProcessIdentity {
                    pid: c.grant.process.pid + 1,
                    started_at: c.grant.process.started_at,
                })
            }),
        ),
        (
            "reused_pid",
            rejected(|c| {
                c.owner = Ok(ProcessIdentity {
                    pid: c.grant.process.pid,
                    started_at: c.grant.process.started_at + 1,
                })
            }),
        ),
        (
            "wrong_endpoint",
            rejected(|c| c.connection.as_mut().unwrap().local.set_port(9)),
        ),
        ("missing_scope_route", rejected(|c| c.route = None)),
        (
            "wrong_provider",
            rejected(|c| c.route.as_mut().unwrap().provider_id = "other".into()),
        ),
        (
            "wrong_model",
            rejected(|c| c.route.as_mut().unwrap().model = "other".into()),
        ),
        (
            "wrong_protocol",
            rejected(|c| c.route.as_mut().unwrap().protocol = Some(Protocol::Anthropic)),
        ),
        (
            "wrong_alias",
            rejected(|c| c.route.as_mut().unwrap().alias = "other".into()),
        ),
        ("wrong_revision", rejected(|c| c.grant.revision += 1)),
        ("missing_connection", rejected(|c| c.connection = None)),
        (
            "ambiguous_owner",
            rejected(|c| c.owner = Err(ProcessIdentityError::Ambiguous)),
        ),
        (
            "unsupported_platform",
            rejected(|c| c.owner = Err(ProcessIdentityError::Unsupported)),
        ),
        (
            "unknown_owner",
            rejected(|c| c.owner = Err(ProcessIdentityError::NotFound)),
        ),
    ];
    for (name, fixture) in cases {
        assert_eq!(run(&fixture), Err(ConsumerRejection::Denied), "{name}");
    }
}

#[test]
fn consumer_kind_agent_labels_are_static_and_distinct_from_external_cli() {
    assert_eq!(ConsumerKind::CodexMainChat.agent_label(), "kaya_codex_chat");
    assert_eq!(
        ConsumerKind::NativeKayaChat.agent_label(),
        "kaya_native_chat"
    );
    assert_eq!(
        ConsumerKind::CodexSidecar.agent_label(),
        "kaya_codex_qualification"
    );
    for kind in [
        ConsumerKind::CodexMainChat,
        ConsumerKind::NativeKayaChat,
        ConsumerKind::CodexSidecar,
    ] {
        let label = kind.agent_label();
        assert_ne!(label, "codex");
        assert_ne!(label, "claude-code");
        assert_ne!(label, "kimi-code");
        assert_ne!(label, "opencode");
    }

    assert_eq!(PROD_CAPABILITY_PREFIX, "kayacp_");
    assert_eq!(MAX_CONSUMER_TTL_SECS, 900);

    let tok = issue_production_token();
    assert!(tok.as_str().starts_with(PROD_CAPABILITY_PREFIX));
    assert_eq!(tok.as_str().len(), PROD_CAPABILITY_PREFIX.len() + 64);
    assert_eq!(validate_production_token(tok.as_str()), Ok(()));
    assert_eq!(format!("{tok:?}"), "<redacted>");
    assert!(!format!("{tok:?}").contains(tok.as_str()));

    // 形状负例:前缀 / 长度 / 大写 hex 一律拒绝。
    assert_eq!(
        validate_production_token(&format!("kayap0_{}", "a".repeat(64))),
        Err(ConsumerInstallError::TokenShape)
    );
    assert_eq!(
        validate_production_token(&format!("kayagw_{}", "a".repeat(64))),
        Err(ConsumerInstallError::TokenShape)
    );
    assert_eq!(
        validate_production_token(&format!("kayacp_{}", "A".repeat(64))),
        Err(ConsumerInstallError::TokenShape)
    );
    assert_eq!(
        validate_production_token(&format!("kayacp_{}", "a".repeat(63))),
        Err(ConsumerInstallError::TokenShape)
    );

    // 生产 ConsumerKind 与测试 CodexSidecar 走同一 fail-closed 核验。
    for kind in [ConsumerKind::CodexMainChat, ConsumerKind::NativeKayaChat] {
        let mut fixture = base_fixture();
        fixture.grant.kind = kind;
        assert_eq!(run(&fixture), Ok(()));
        fixture.grant.revision += 1;
        assert_eq!(run(&fixture), Err(ConsumerRejection::Denied));
    }
}

#[test]
fn builtin_rejection_slot_isolates_turn_epochs_late_responses_and_background_requests() {
    use std::sync::Arc;
    let auth = BuiltinChatAuthorization::new(
        Arc::new(|step| {
            step();
            true
        }),
        Arc::new(|_, _| Box::pin(async { Ok("tok".into()) })),
        Arc::new(|_| {}),
    );

    // 非活跃回合（如后台记忆请求或空闲期）epoch=0 的写入必须被忽略。
    assert_eq!(auth.active_turn_epoch(), 0);
    assert!(!auth.record_rejection_for_turn(0, "builtin_model_rejected:bg".into()));
    assert_eq!(auth.take_last_rejection(), None);

    // 回合 A 启动并捕获请求代际 epoch_a。
    let guard_a = auth.begin_turn(true);
    let epoch_a = guard_a.turn_epoch();
    assert!(epoch_a > 0);
    assert_eq!(auth.active_turn_epoch(), epoch_a);
    assert!(auth.thinking_enabled());

    // 回合 A 结束/取消，随后回合 B 启动。
    drop(guard_a);
    assert_eq!(auth.active_turn_epoch(), 0);
    assert!(!auth.thinking_enabled());

    let guard_b = auth.begin_turn(false);
    let epoch_b = guard_b.turn_epoch();
    assert!(epoch_b > epoch_a);

    // 迟到的旧请求 A 尝试写回拒绝诊断：不得污染或抢占当前回合 B。
    assert!(!auth.record_rejection_for_turn(epoch_a, "builtin_model_rejected:late_a".into()));
    assert!(!auth.record_rejection_if_empty_for_turn(
        epoch_a,
        "builtin_model_rejected:late_a_if_empty".into()
    ));
    assert_eq!(auth.take_last_rejection_for_turn(epoch_b), None);

    // 当前回合 B 的真实拒绝可正常写入并在守卫释放后按 epoch_b 精确取出。
    assert!(auth.record_rejection_if_empty_for_turn(
        epoch_b,
        "builtin_model_rejected:unknown_model".into()
    ));
    assert!(!auth.record_rejection_if_empty_for_turn(
        epoch_b,
        "builtin_model_rejected:second_ignored".into()
    ));
    drop(guard_b);

    // 守卫释放后的后台归档请求（active_turn_epoch == 0）不得覆盖回合 B 已记录的拒绝。
    assert!(
        !auth.record_rejection_for_turn(auth.active_turn_epoch(), "entitlement: background".into())
    );
    assert_eq!(auth.take_last_rejection_for_turn(epoch_a), None);
    assert_eq!(
        auth.take_last_rejection_for_turn(epoch_b).as_deref(),
        Some("builtin_model_rejected:unknown_model")
    );
    assert_eq!(auth.take_last_rejection_for_turn(epoch_b), None);
}

#[test]
fn builtin_turn_attribution_rejects_background_stale_or_unattributed_requests_and_preserves_first_rejection(
) {
    use axum::http::{HeaderMap, HeaderValue};
    use serde_json::json;
    use std::sync::Arc;

    let auth = BuiltinChatAuthorization::new(
        Arc::new(|step| {
            step();
            true
        }),
        Arc::new(|_, _| Box::pin(async { Ok("tok".into()) })),
        Arc::new(|_| {}),
    );

    let guard = auth.begin_turn_requiring_attribution(true);
    let epoch = guard.turn_epoch();
    // bind_thread 完成前无归属请求不得继承活跃 epoch。
    assert_eq!(auth.resolve_request_turn_epoch(&HeaderMap::new(), None), 0);

    guard.bind_thread("thread-main", ["turn-retired-a".to_string()]);
    guard.bind_turn_id("turn-live-b");

    // 1) 后台记忆巩固 / 子代理请求在主回合活跃期间进入网关：归属为 0，绝不污染主回合。
    let mut subagent_headers = HeaderMap::new();
    subagent_headers.insert("thread-id", HeaderValue::from_static("thread-main"));
    subagent_headers.insert(
        "x-openai-subagent",
        HeaderValue::from_static("memory_consolidation"),
    );
    subagent_headers.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_static(r#"{"turn_id":"turn-live-b"}"#),
    );
    assert_eq!(auth.resolve_request_turn_epoch(&subagent_headers, None), 0);

    let mut mem_headers = HeaderMap::new();
    mem_headers.insert("thread-id", HeaderValue::from_static("thread-main"));
    mem_headers.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_static(r#"{"request_kind":"memory","turn_id":"turn-live-b"}"#),
    );
    assert_eq!(auth.resolve_request_turn_epoch(&mem_headers, None), 0);

    // 2) 同一复用会话中迟到的旧 turn_id 或跨线程请求：归属为 0。
    let mut stale_headers = HeaderMap::new();
    stale_headers.insert("thread-id", HeaderValue::from_static("thread-main"));
    stale_headers.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_static(r#"{"turn_id":"turn-retired-a"}"#),
    );
    assert_eq!(auth.resolve_request_turn_epoch(&stale_headers, None), 0);

    let mut wrong_thread = HeaderMap::new();
    wrong_thread.insert("thread-id", HeaderValue::from_static("thread-other"));
    wrong_thread.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_static(r#"{"turn_id":"turn-live-b"}"#),
    );
    assert_eq!(auth.resolve_request_turn_epoch(&wrong_thread, None), 0);

    // 3) header 与 client_metadata 归属冲突：fail-closed 返回 0。
    let mut conflict_headers = HeaderMap::new();
    conflict_headers.insert("thread-id", HeaderValue::from_static("thread-main"));
    let conflict_body = json!({
        "client_metadata": {
            "thread_id": "thread-spoofed",
            "turn_id": "turn-live-b"
        }
    });
    assert_eq!(
        auth.resolve_request_turn_epoch(&conflict_headers, Some(&conflict_body)),
        0
    );

    // 3b) 同一侧（同在 headers 或同在 client_metadata）多身份字段互相矛盾：必须 fail-closed 返回 0。
    let mut same_side_header_conflict = HeaderMap::new();
    same_side_header_conflict.insert("thread-id", HeaderValue::from_static("thread-main"));
    same_side_header_conflict.insert("turn-id", HeaderValue::from_static("turn-live-b"));
    same_side_header_conflict.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_static(r#"{"turn_id":"turn-retired-a"}"#),
    );
    assert_eq!(
        auth.resolve_request_turn_epoch(&same_side_header_conflict, None),
        0
    );

    let mut valid_thread_header = HeaderMap::new();
    valid_thread_header.insert("thread-id", HeaderValue::from_static("thread-main"));
    let same_side_body_conflict = json!({
        "client_metadata": {
            "turn_id": "turn-live-b",
            "root_turn_id": "turn-retired-a"
        }
    });
    assert_eq!(
        auth.resolve_request_turn_epoch(&valid_thread_header, Some(&same_side_body_conflict)),
        0
    );

    // 4) 精确匹配的当前主回合请求获得真实 epoch，且先模型拒绝、后刷新错误时严格保留首条拒绝。
    let mut valid_headers = HeaderMap::new();
    valid_headers.insert("thread-id", HeaderValue::from_static("thread-main"));
    valid_headers.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_static(r#"{"turn_id":"turn-live-b"}"#),
    );
    let resolved = auth.resolve_request_turn_epoch(&valid_headers, None);
    assert_eq!(resolved, epoch);
    assert!(auth.thinking_enabled_for_turn(resolved));
    assert!(!auth.thinking_enabled_for_turn(0));

    assert!(auth.record_rejection_if_empty_for_turn(
        resolved,
        "builtin_model_rejected:unknown_model".into()
    ));
    assert!(!auth.record_rejection_for_turn(resolved, "entitlement: subscription_required".into()));
    drop(guard);
    assert_eq!(
        auth.take_last_rejection_for_turn(epoch).as_deref(),
        Some("builtin_model_rejected:unknown_model")
    );
}

#[test]
fn builtin_turn_attribution_stages_pre_bind_window_and_rotates_must_reply_attempts() {
    use axum::http::{HeaderMap, HeaderValue};
    use std::sync::Arc;

    let auth = BuiltinChatAuthorization::new(
        Arc::new(|step| {
            step();
            true
        }),
        Arc::new(|_, _| Box::pin(async { Ok("tok".into()) })),
        Arc::new(|_| {}),
    );

    let guard = auth.begin_turn_requiring_attribution(true);
    let epoch = guard.turn_epoch();
    guard.bind_thread("thread-retry", ["turn-old-0".to_string()]);

    // 1) bind_thread 后、bind_turn_id 前的窄窗口：未确认的未知请求拒绝只暂存，绝不直接进入正式 last_rejection 槽。
    let mut rogue_headers = HeaderMap::new();
    rogue_headers.insert("thread-id", HeaderValue::from_static("thread-retry"));
    rogue_headers.insert("turn-id", HeaderValue::from_static("turn-rogue"));
    let rogue_attr = auth.resolve_request_attribution(&rogue_headers, None);
    assert_eq!(rogue_attr.epoch, epoch);
    assert!(auth.record_rejection_for_request(
        &rogue_attr,
        "builtin_model_rejected:model_not_allowed".into()
    ));
    assert_eq!(
        auth.take_last_rejection_for_turn(epoch),
        None,
        "unconfirmed pre-bind rejection must never enter confirmed slot directly"
    );

    // 真实 attempt 1 bind_turn_id("turn-a1")：丢弃 turn-rogue 的暂存，正式槽保持为空。
    guard.bind_turn_id("turn-a1");
    assert_eq!(auth.take_last_rejection_for_turn(epoch), None);

    // 2) must_reply 静默纠偏启动第二次 attempt：调用 begin_next_attempt() 将 turn-a1 移入退网集合并解锁新 attempt 首跳。
    guard.begin_next_attempt();

    let mut late_a1 = HeaderMap::new();
    late_a1.insert("thread-id", HeaderValue::from_static("thread-retry"));
    late_a1.insert("turn-id", HeaderValue::from_static("turn-a1"));
    assert_eq!(
        auth.resolve_request_attribution(&late_a1, None).epoch,
        0,
        "retired first attempt turn-a1 must be blocked immediately on second attempt"
    );

    // 第二次 attempt (turn-a2) 的首个 HTTP 请求先于 turn/start RPC 返回到达网关并遇到拒绝：
    // 继承当前回合 thinking_enabled，暂存后在 bind_turn_id("turn-a2") 确认时晋升入正式槽。
    let mut early_a2 = HeaderMap::new();
    early_a2.insert("thread-id", HeaderValue::from_static("thread-retry"));
    early_a2.insert("turn-id", HeaderValue::from_static("turn-a2"));
    let a2_attr = auth.resolve_request_attribution(&early_a2, None);
    assert_eq!(a2_attr.epoch, epoch);
    assert!(auth.thinking_enabled_for_turn(a2_attr.epoch));
    assert!(
        auth.record_rejection_for_request(&a2_attr, "builtin_model_rejected:unknown_model".into())
    );
    assert_eq!(auth.take_last_rejection_for_turn(epoch), None);

    guard.bind_turn_id("turn-a2");
    drop(guard);
    assert_eq!(
        auth.take_last_rejection_for_turn(epoch).as_deref(),
        Some("builtin_model_rejected:unknown_model")
    );
}
