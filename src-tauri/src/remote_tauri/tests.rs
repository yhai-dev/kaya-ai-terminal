//! remote_tauri 的测试(1-D)。
//!
//! 覆盖:设备身份持久化(0o600 / ULID / roundtrip)、relay ticket 拉取
//! (wiremock 打 /relay/ticket,401 force-refresh 重放)、enable →
//! hello → 设备注册 → online、chat_send 经 mock relay 的全链路回合
//! (ack + event 帧 + 桌面 UI 扇出 + 会话映射)、disable 定向 abort +
//! watcher fanout 摘除、AuthFailed 终态(不重连 + last_error)、
//! 多路复用 sink 的代次归属(含乱序终结与 gen-0 不发出的契约)、
//! build_turn_sink 零成本路径、enable → re-enable 后 watcher fanout
//! 仍在(review C1 回归)、remote_auth_tick 三态(未跑拉起 / 健康
//! 不动 / AuthFailed 重拉)、enable 在途时 disable 的 pending_stop
//! 锁尾消费。
//!
//! 时序纪律(三反模式):事件等待一律经 mock relay 的 5s 宽裕超时
//! 「最终到达」断言或 wait_until 轮询;负向断言(expect_no_event)
//! 窗口由测试注入,慢 runner 只会更宽松。HOME 相关(app_log 落盘)
//! 测试持 crate::HOME_LOCK 串行化 + HomeGuard 双钉(HOME/USERPROFILE)。
//!
//! 注意:`chat_send_full_turn_over_mock_relay` 等成功路径测试**不设**
//! HomeGuard —— 它们断言的前提是全链路无任何 app_log 写入(连接健康、
//! 无 watchdog panic、无 grant_resume 丢弃);若改动让这些路径开始落
//! app_log,测试会把日志写进真实 HOME(并为它们补 HomeGuard)。

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::AtomicU64;
use std::sync::Mutex as StdMutex;

use futures::Stream;
use kaya_core::llm::client::{ChatRequest, LlmError};
use kaya_core::llm::types::{FinishReason, StreamEvent};
use kaya_core::pty::status_sink::{RecordingAgentStatusSink, TuiInteractionPayload};
use kaya_core::remote::mock_relay::{HelloAction, MockEvent, MockRelay};
use kaya_core::remote::peer_protocol::{
    encode_peer_envelope, PeerAgentEventKind, PeerByeReason, PeerByeV2, PeerEnvelopeV2,
    PeerFrameV2, PeerHelloV2, PEER_PROTOCOL_VERSION,
};
use kaya_core::remote::protocol::{ClosedReason, Role};

use crate::auth_state::{EntitlementSnapshot, Plan, Status};
use crate::gateway_tauri::GatewayTauriState;
use crate::peer_tauri::PEER_FRAME_EVENT;

use super::*;

#[test]
fn agy_local_only_is_absent_from_remote_spa_snapshots() {
    use kaya_core::agents::state_registry::{
        new_agent_state_registry, reconcile_observed_instance, seed, update_observed_cwd,
        AgentRunState,
    };

    let registry = new_agent_state_registry();
    for (pane, agent) in [
        (
            "private-pane",
            kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID,
        ),
        ("shared-pane", "kimi-code"),
    ] {
        seed(
            &registry,
            pane,
            agent,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
    }
    reconcile_observed_instance(&registry, "shared-pane", "kimi-code", Some("42:1"));
    assert!(update_observed_cwd(
        &registry,
        "shared-pane",
        "kimi-code",
        "42:1",
        0,
        Some("/shared")
    ));
    let mut desktop = crate::interaction_watch_tauri::agent_status_entries_from_registry(&registry);
    for entry in &mut desktop {
        entry.instance_generation = Some("42:1".into());
    }
    assert_eq!(desktop.len(), 2);
    let remote: Vec<_> = desktop
        .iter()
        .filter_map(|entry| remote_status_entry(entry.clone(), &registry))
        .collect();
    assert_eq!(remote.len(), 1);
    assert_eq!(remote[0].tab_id, "shared-pane");
    assert_eq!(remote[0].cwd.as_deref(), Some("/shared"));

    reconcile_observed_instance(&registry, "shared-pane", "kimi-code", Some("43:1"));
    assert!(update_observed_cwd(
        &registry,
        "shared-pane",
        "kimi-code",
        "43:1",
        0,
        Some("/replacement")
    ));
    let stale = desktop
        .into_iter()
        .find(|entry| entry.tab_id == "shared-pane")
        .unwrap();
    assert!(remote_status_entry(stale, &registry).unwrap().cwd.is_none());
}

// ─── 测试基建 ────────────────────────────────────────────────────────────

/// 脚本化 fake LLM(对齐 kaya-core ScriptedLlmClient 的最小本地版;
/// 那个是 cfg(test) 不对 src-tauri 暴露,channel_tauri 测试同款自造)。
#[derive(Default)]
struct FakeLlm {
    responses: StdMutex<VecDeque<Vec<StreamEvent>>>,
}

impl FakeLlm {
    fn scripted(responses: Vec<Vec<StreamEvent>>) -> Arc<Self> {
        Arc::new(Self {
            responses: StdMutex::new(responses.into()),
        })
    }
}

#[async_trait]
impl LLMClient for FakeLlm {
    async fn stream_chat(
        &self,
        _request: ChatRequest,
        _abort: watch::Receiver<bool>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError> {
        let events = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_default();
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

fn scripted_clients(responses: Vec<Vec<StreamEvent>>) -> ClientFactory {
    let client: Arc<dyn LLMClient> = FakeLlm::scripted(responses);
    // 显式标注参数类型(HRTB 推导,channel_start / inbound 测试同款)。
    Arc::new(move |_cfg: &TurnConfig| client.clone())
}

fn text(m: &str, d: &str) -> StreamEvent {
    StreamEvent::TextDelta {
        message_id: m.into(),
        delta: d.into(),
    }
}

fn finish(m: &str) -> StreamEvent {
    StreamEvent::Finish {
        message_id: m.into(),
        finish_reason: FinishReason::Stop,
        usage: None,
    }
}

/// 付费快照(monthly active,30 天后到期)。
fn paid_snapshot() -> EntitlementSnapshot {
    EntitlementSnapshot {
        user_id: "usr_test".into(),
        provider: "wechat".into(),
        nickname: Some("test".into()),
        email: None,
        plan: Plan::Monthly,
        status: Status::Active,
        has_access: true,
        trial_started_at: None,
        trial_expires_at: None,
        subscription_expires_at: Some(chrono::Utc::now() + chrono::Duration::days(30)),
        verified_at: chrono::Utc::now(),
    }
}

/// 已登录但未付费快照：允许 SPA BYOK / LibraryProvider 捕获 ChatPrincipal，同时不走内置付费路由。
fn logged_in_unpaid_snapshot() -> EntitlementSnapshot {
    EntitlementSnapshot {
        plan: Plan::Trial,
        status: Status::Expired,
        has_access: false,
        subscription_expires_at: None,
        ..paid_snapshot()
    }
}

fn test_llm_state(home: &Path) -> LLMState {
    let home_str = home.to_string_lossy().into_owned();
    let kaya = home.join(".kaya").to_string_lossy().into_owned();
    LLMState::new(
        kaya_core::llm::conversation::ConversationStore::new(),
        kaya_core::llm::tool_registry::ToolRegistry::new(),
        Arc::new(Mutex::new(ScrubLevel::Balanced)),
        kaya.clone(),
        home_str.clone(),
        Arc::new(parking_lot::RwLock::new(
            kaya_core::llm::search_config::SearchProvidersConfig::default(),
        )),
        None,
        kaya_core::llm::policy::PolicyContext {
            home: home_str,
            cwd: kaya.clone(),
            trusted_root: kaya.clone(),
            restrict_sensitive_reads: false,
        },
        kaya,
        "/bin/zsh".into(),
        8,
        102_400,
        Arc::new(HashMap::new()),
        kaya_core::pty::new_terminal_history_store(),
        kaya_core::pty::TerminalWriterStore::new(),
        kaya_core::llm::control_grants::new_control_grant_store(),
        kaya_core::llm::config_edit_grants::new_config_edit_grant_store(),
    )
}

struct RemoteFixture {
    _dir: tempfile::TempDir,
    app: tauri::App<tauri::test::MockRuntime>,
    registry: Arc<AgentStatusSinkRegistry>,
    home: String,
}

/// 组装 mock app:LLMState(home = tempdir,不碰真实 HOME)/ PtyState /
/// ChannelState / AuthState(paid)/ RemoteState / watcher 注册表 / idle。
/// enable_inner 全程不碰 keychain(clients 注入时跳过 0-E 解析)。
fn remote_fixture() -> RemoteFixture {
    remote_fixture_in_dir(tempfile::tempdir().unwrap(), None)
}

fn remote_fixture_in_dir(
    dir: tempfile::TempDir,
    coordination: Option<kaya_core::coordination::engine::CoordinationEngine>,
) -> RemoteFixture {
    let home = dir.path().to_string_lossy().into_owned();
    let app = tauri::test::mock_app();
    let mut llm = test_llm_state(dir.path());
    llm.coordination = coordination;
    let pty = PtyState::new(
        llm.terminal_history.clone(),
        llm.terminal_writers.clone(),
        llm.control_grants.clone(),
        llm.config_edit_grants.clone(),
    );
    let auth = AuthState::new(false);
    *auth.snapshot.try_write().expect("uncontested") = Some(paid_snapshot());
    // 统一投影装配(Task 6)经 `app.state::<Arc<AgentObservationState>>()` 取观察
    // 态：与 lib.rs 生产 wiring 同型 manage。显式 tempdir 根，不读真实 ~/.kaya。
    app.manage(std::sync::Arc::new(
        crate::agent_observation_commands::AgentObservationState::with_root(
            dir.path().join(".kaya"),
            &llm.terminal_writers,
        ),
    ));
    app.manage(llm);
    app.manage(pty);
    app.manage(ChannelState::new());
    app.manage(auth);
    app.manage(RemoteState::new());
    let registry = Arc::new(AgentStatusSinkRegistry::new());
    app.manage(registry.clone());
    app.manage(InteractionIdleStore::default());
    // 运行中 agent 状态注册表(2026-10-29):远程快照要带「已验证的
    // 运行时状态」覆盖 —— 生产 wiring 在 lib.rs 里 manage 同一种状态。
    app.manage(kaya_core::agents::state_registry::new_agent_state_registry());
    RemoteFixture {
        _dir: dir,
        app,
        registry,
        home,
    }
}

/// 与模型库共用临时 HOME，只启动该测试的回环网关，不读取真实 keychain。
async fn start_remote_gateway<'a>(
    fx: &'a RemoteFixture,
    home: &HomeGuard,
) -> tauri::State<'a, GatewayTauriState> {
    use kaya_core::gateway::config::{self, GatewayConfig};

    config::save_config(
        &home.tmp,
        &GatewayConfig {
            port: 0,
            ..Default::default()
        },
    )
    .unwrap();
    let gateway = GatewayTauriState::new(home.tmp.clone(), "com.kaya.test.remote".into());
    gateway.core.set_app_log(false);
    gateway.core.set_audit(false);
    gateway.core.set_usage(false);
    gateway.core.set_privacy(false);
    gateway.start_live_listener_for_test().await.unwrap();
    assert!(fx.app.manage(gateway));
    fx.app.state::<GatewayTauriState>()
}

#[cfg(unix)]
async fn remote_fixture_with_legacy_coordination() -> (
    RemoteFixture,
    kaya_core::coordination::work_store::WorkStoreActor,
) {
    let dir = tempfile::tempdir().unwrap();
    let coord_dir = dir.path().join(".kaya").join("coordination");
    std::fs::create_dir_all(&coord_dir).unwrap();
    let (engine, actor) = kaya_core::coordination::engine::CoordinationEngine::spawn(
        coord_dir.join("work.sqlite3"),
        "dev-ooo-test".into(),
    )
    .unwrap();
    engine.configure_home(dir.path());
    engine.recover().await.unwrap();
    (remote_fixture_in_dir(dir, Some(engine)), actor)
}

fn fake_ticket_source(ws_url: &str) -> TicketSource {
    let ws = ws_url.to_string();
    Arc::new(move || {
        let ws = ws.clone();
        Box::pin(async move { Ok(("test-ticket".to_string(), ws.clone())) })
    })
}

fn enable_overrides(relay: &MockRelay, clients: ClientFactory) -> EnableOverrides {
    EnableOverrides {
        ticket_source: Some(fake_ticket_source(relay.url())),
        clients: Some(clients),
        ..Default::default()
    }
}

/// 轮询等谓词成立(10s 宽裕;真挂死才超时 panic,慢 runner 只会更慢
/// 到达 —— 时序三反模式 §1:不做绝对墙钟上界断言)。
async fn wait_until(desc: &str, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if pred() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {desc}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 取当前 runtime 句柄的克隆字段(断言辅助)。
async fn with_runtime<T>(inner: &Arc<Inner>, f: impl FnOnce(&RemoteRuntime) -> T) -> Option<T> {
    let rt = inner.runtime.lock().await;
    rt.as_ref().map(f)
}

// ─── 设备身份 ────────────────────────────────────────────────────────────

/// ULID:26 字符 Crockford Base32、互相唯一;时间戳段随时间单增
/// (同毫秒内不保证,device_id 只要求唯一)。
#[test]
fn ulid_is_26_char_crockford_and_unique() {
    let a = new_ulid();
    let b = new_ulid();
    assert_eq!(a.len(), 26);
    assert_eq!(b.len(), 26);
    assert_ne!(a, b);
    assert!(
        a.chars()
            .all(|c| CROCKFORD.contains(&(c as u8)) && c.is_ascii_alphanumeric()),
        "非法字符: {a}"
    );
    // 时间戳段(前 10 字符)解码回 48-bit ms 应在当下量级。
    let mut ms: u64 = 0;
    for c in a.chars().take(10) {
        let v = CROCKFORD.iter().position(|&x| x == c as u8).unwrap() as u64;
        ms = (ms << 5) | v;
    }
    let now = chrono::Utc::now().timestamp_millis() as u64;
    assert!(
        ms <= now && now - ms < 60_000,
        "时间戳段离谱: {ms} vs {now}"
    );
    // 跨模块契约(2026-10-20 review):device_id 会拼进会话文件名,
    // `is_valid_peer_id` 是准入闸;本机真实生成的 id 必须全部通过。
    for _ in 0..100 {
        assert!(
            kaya_core::remote::peer_protocol::is_valid_peer_id(&new_ulid()),
            "本机 device_id 必须满足 is_valid_peer_id"
        );
    }
}

#[test]
fn validate_device_name_rules() {
    assert_eq!(
        validate_device_name("  小明的 Mac  ").unwrap(),
        "小明的 Mac"
    );
    for bad in ["", "   ", "a\nb", "x".repeat(65).as_str()] {
        assert!(validate_device_name(bad).is_err(), "必须拒绝: {bad:?}");
    }
    assert_eq!(validate_device_name(&"x".repeat(64)).unwrap().len(), 64);
}

/// 设备身份持久化 roundtrip:首次生成(ULID + 默认名 + enabled=false)
/// → 落盘 0o600 → 读回同一 id;enabled 翻转随落盘持久;损坏文件 →
/// load None、load_or_create 重新生成(不卡死远程功能)。
#[tokio::test]
async fn device_identity_roundtrip_and_0600() {
    let dir = tempfile::tempdir().unwrap();
    let path = device_path_for(&dir.path().to_string_lossy());
    assert!(load_device(&path).unwrap().is_none(), "缺文件 = 未初始化");

    let dev = ensure_device_at(&path).await.unwrap();
    assert_eq!(dev.device_id.len(), 26);
    assert!(!dev.device_name.is_empty());
    assert!(!dev.spa_enabled);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "device.json 必须 0o600");
    }

    let mut dev2 = load_device(&path).unwrap().expect("读回");
    assert_eq!(dev2.device_id, dev.device_id);
    dev2.spa_enabled = true;
    save_device(&path, &dev2).await.unwrap();
    assert!(load_device(&path).unwrap().unwrap().spa_enabled);

    std::fs::write(&path, "not json").unwrap();
    assert!(
        load_device(&path).is_err(),
        "损坏 JSON 应返回 Err(fail-closed)"
    );
    std::fs::remove_file(&path).unwrap();
    let dev3 = ensure_device_at(&path).await.unwrap();
    assert_eq!(dev3.device_id.len(), 26);
    assert!(!dev3.spa_enabled);
}

/// 共享启动 helper 不依赖 remote enable:缺文件时生成并持久化,重复加载
/// 返回同一 ULID;既有 spa_enabled=true 的记录原样返回且文件不被重写。
#[tokio::test]
async fn shared_startup_identity_is_stable_and_does_not_change_remote_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_string_lossy().into_owned();
    let path = device_path_for(&home);
    assert!(!path.exists());

    let first = ensure_device_identity(&home).await.unwrap();
    assert_eq!(first.device_id.len(), 26);
    assert!(!first.spa_enabled, "首次取得身份不得启用 remote");
    assert!(path.is_file());

    let second = ensure_device_identity(&home).await.unwrap();
    assert_eq!(second, first, "重复启动加载必须稳定");

    let mut enabled = second;
    enabled.spa_enabled = true;
    save_device(&path, &enabled).await.unwrap();
    let before = std::fs::read(&path).unwrap();
    let third = ensure_device_identity(&home).await.unwrap();
    assert_eq!(third, enabled, "共享 helper 不得改写 enabled");
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "已有身份应直接返回,不能重写 device.json"
    );
}

// ─── relay ticket 拉取(wiremock)──────────────────────────────────────────

use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn no_proxy_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

#[tokio::test]
async fn ticket_fetch_parses_envelope_and_sends_bearer() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/relay/ticket"))
        .and(header("authorization", "Bearer tok-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "code": 0,
            "data": { "ticket": "tk-abc", "expires_in": 300, "ws_url": "wss://relay.example/relay/ws" },
            "message": "ok"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let (ticket, ws_url) = fetch_relay_ticket(&no_proxy_client(), &server.uri(), "tok-1")
        .await
        .unwrap();
    assert_eq!(ticket, "tk-abc");
    assert_eq!(ws_url, "wss://relay.example/relay/ws");
}

#[tokio::test]
async fn ticket_fetch_error_classification() {
    let server = MockServer::start().await;
    // 401 → Unauthorized(重放信号)
    Mock::given(method("POST"))
        .and(path("/relay/ticket"))
        .and(header("authorization", "Bearer dead"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    // 403 → Entitlement;429 → RateLimited
    Mock::given(header("authorization", "Bearer free"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    Mock::given(header("authorization", "Bearer hot"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&server)
        .await;
    // code != 0 → Other(带 message)
    Mock::given(header("authorization", "Bearer biz"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "code": 40001, "message": "bad request"
        })))
        .mount(&server)
        .await;
    // data 缺字段 → Other
    Mock::given(header("authorization", "Bearer half"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "code": 0, "data": { "ticket": "tk" }
        })))
        .mount(&server)
        .await;
    let http = no_proxy_client();
    assert!(matches!(
        fetch_relay_ticket(&http, &server.uri(), "dead").await,
        Err(TicketError::Unauthorized)
    ));
    assert!(matches!(
        fetch_relay_ticket(&http, &server.uri(), "free").await,
        Err(TicketError::Entitlement)
    ));
    assert!(matches!(
        fetch_relay_ticket(&http, &server.uri(), "hot").await,
        Err(TicketError::RateLimited)
    ));
    let Err(TicketError::Other(msg)) = fetch_relay_ticket(&http, &server.uri(), "biz").await else {
        panic!("code!=0 必须是 Other")
    };
    assert!(
        msg.contains("40001") && msg.contains("bad request"),
        "got: {msg}"
    );
    assert!(matches!(
        fetch_relay_ticket(&http, &server.uri(), "half").await,
        Err(TicketError::Other(_))
    ));
}

/// 401 重放:首次 force=false 拿旧 token(401)→ force=true 拿新 token
/// 重试成功;get_token 的 force 序列必须是 [false, true]。
#[tokio::test]
async fn ticket_401_replays_with_forced_fresh_token() {
    let server = MockServer::start().await;
    Mock::given(header("authorization", "Bearer dead"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(header("authorization", "Bearer fresh"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "code": 0, "data": { "ticket": "tk-new", "ws_url": "ws://x" }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let forces = Arc::new(StdMutex::new(Vec::new()));
    let f2 = forces.clone();
    let get_token = move |force: bool| -> kaya_core::remote::relay_client::TokenFuture {
        f2.lock().unwrap().push(force);
        Box::pin(async move { Ok(if force { "fresh".into() } else { "dead".into() }) })
    };
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let (ticket, _) = fetch_relay_ticket_with_replay(&server.uri(), get_token)
        .await
        .unwrap();
    assert_eq!(ticket, "tk-new");
    assert_eq!(forces.lock().unwrap().as_slice(), &[false, true]);
}

/// TokenProvider 缓存:seed ticket 在 TTL 内复用,不重复打签发端点；force_refresh=true 强制刷新并以实际签票时刻重计缓存。
#[tokio::test]
async fn token_provider_reuses_seeded_ticket_within_ttl() {
    let calls = Arc::new(AtomicU64::new(0));
    let c2 = calls.clone();
    let source: TicketSource = Arc::new(move || {
        let c = c2.clone();
        Box::pin(async move {
            c.fetch_add(1, Ordering::Relaxed);
            Ok(("fresh".to_string(), "ws://x".to_string()))
        })
    });
    let provider = make_token_provider(source, "seed-ticket".into());
    assert_eq!(provider(false).await.unwrap(), "seed-ticket");
    assert_eq!(provider(false).await.unwrap(), "seed-ticket");
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "TTL 内不得重复打 /relay/ticket"
    );
    assert_eq!(provider(true).await.unwrap(), "fresh");
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "force_refresh 必须强制刷新"
    );
    assert_eq!(provider(false).await.unwrap(), "fresh");
    assert_eq!(calls.load(Ordering::Relaxed), 1, "刷新后重新进入缓存");
}

// ─── enable → hello → 设备注册 → online ──────────────────────────────────

/// enable 全装配:mock relay 收到 hello(role=device、持久化的
/// device_id/device_name、app_version、注入的 ticket)→ hello_ok →
/// transport online;device.json 置 enabled=true;watcher sink 已注册。
#[tokio::test]
async fn enable_registers_device_and_comes_online() {
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    enable_inner(
        fx.app.handle(),
        &remote.inner,
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await
    .expect("enable");

    let ev = relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;
    let MockEvent::Hello(_, hello) = ev else {
        unreachable!()
    };
    assert_eq!(hello.role, Role::Device);
    assert_eq!(hello.ticket, "test-ticket");
    assert_eq!(
        hello.app_version.as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    let dev = load_device(&device_path_for(&fx.home))
        .unwrap()
        .expect("device.json 已生成");
    assert!(dev.spa_enabled, "enable 必须置持久化开关");
    assert_eq!(hello.device_id.as_deref(), Some(dev.device_id.as_str()));
    assert_eq!(hello.device_name.as_deref(), Some(dev.device_name.as_str()));

    // transport online + status 组装
    let status_rx = with_runtime(&remote.inner, |h| h.status_rx.clone())
        .await
        .expect("runtime alive");
    wait_until("transport online", || {
        matches!(*status_rx.borrow(), TransportStatus::Online)
    })
    .await;
    let status = build_status_payload(&remote.inner, &fx.home).await;
    assert!(status.running && status.spa_enabled && status.enabled);
    assert_eq!(status.transport.as_deref(), Some("online"));
    assert_eq!(status.device_id.as_deref(), Some(dev.device_id.as_str()));
    assert!(status.last_error.is_none());
    assert!(status.last_frame_at.is_some(), "hello_ok 后应有活性时间戳");
    assert_eq!(
        fx.registry.len(),
        2,
        "watcher fanout 必须注册 remote + peer_agent 两槽(2026-10-15 Task 6)"
    );

    // 重复 enable(隐式 stop 旧实例):device_id 稳定不变。
    // 旧连接的收尾(Disconnected(1))发生在第二次 enable 的隐式 stop
    // 里,这里直接换一个新的 mock relay,不赌旧连接的关闭时序。
    drop(relay);
    let relay2 = MockRelay::start().await;
    enable_inner(
        fx.app.handle(),
        &remote.inner,
        enable_overrides(&relay2, scripted_clients(vec![])),
    )
    .await
    .expect("re-enable");
    let ev = relay2
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;
    let MockEvent::Hello(_, hello2) = ev else {
        unreachable!()
    };
    assert_eq!(
        hello2.device_id.as_deref(),
        Some(dev.device_id.as_str()),
        "重复 enable 必须复用持久化的 device_id"
    );

    // review C1 回归:re-enable 后 watcher fanout 必须是新实例且数量恒定
    // (旧实现按名摘除会在「先注册新实例、后 stop 旧实例」的顺序
    // 下误删新 sink,agent_event 帧静默断流)。2026-10-15(Task 6)起
    // 每实例两槽:remote + peer_agent。
    assert_eq!(
        fx.registry.len(),
        2,
        "re-enable 后 watcher fanout 必须恰好两槽(C1 回归)"
    );
    fx.registry.emit(&TuiInteractionPayload {
        kind: "idle",
        tab_id: "tab-c1".into(),
        agent_id: "kimi-code".into(),
        excerpt: "done".into(),
        options: vec![],
        status: None,
    });
    let ev = relay2
        .wait_event(|e| matches!(e, MockEvent::App(_, f) if f.payload["kind"] == "agent_event"))
        .await;
    let MockEvent::App(_, f) = ev else {
        unreachable!()
    };
    assert_eq!(f.payload["state"], "idle");
    assert_eq!(f.payload["tab_id"], "tab-c1");
}

// ─── chat_send 全链路(mock relay)─────────────────────────────────────────

/// chat_send 经 mock relay 全链路:上行 cmd 帧 → dispatch →
/// handle_inbound → 脚本化 LLM turn → ack + event 帧原样回远程
/// (conversation_id / generation 钉上);远程 turn 同时扇出到桌面 UI
/// (app "llm" 事件);会话映射落 remote: 前缀。
#[tokio::test]
async fn chat_send_full_turn_over_mock_relay() {
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    enable_inner(
        fx.app.handle(),
        &remote.inner,
        enable_overrides(
            &relay,
            scripted_clients(vec![vec![text("m1", "远程答"), finish("m1")]]),
        ),
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    // 桌面 UI 事件捕获(远程 turn → 桌面同看的证明)。
    let ui_events: Arc<StdMutex<Vec<serde_json::Value>>> = Arc::new(StdMutex::new(Vec::new()));
    let ui = ui_events.clone();
    fx.app.listen("llm", move |event| {
        if let Ok(v) = serde_json::from_str(event.payload()) {
            ui.lock().unwrap().push(v);
        }
    });

    relay.send_app(serde_json::json!({
        "kind": "cmd", "cmd_id": "c1", "cmd": "chat_send",
        "args": { "conversation_id": "conv-r", "user_text": "远程你好" }
    }));

    // ack 帧(cmd_id 对账)。
    let ev = relay
        .wait_event(|e| matches!(e, MockEvent::App(_, f) if f.payload["kind"] == "ack"))
        .await;
    let MockEvent::App(_, ack) = ev else {
        unreachable!()
    };
    assert_eq!(ack.payload["cmd_id"], "c1");

    // event 帧:user_message_committed → … → chat_finished,
    // conversation_id / generation 钉死,事件原样内嵌。
    let mut event_frames = Vec::new();
    for _ in 0..4 {
        let ev = relay
            .wait_event(|e| matches!(e, MockEvent::App(_, f) if f.payload["kind"] == "event"))
            .await;
        let MockEvent::App(_, f) = ev else {
            unreachable!()
        };
        event_frames.push(f.payload);
    }
    assert_eq!(event_frames[0]["event"]["kind"], "user_message_committed");
    assert_eq!(event_frames[0]["event"]["content"], "远程你好");
    for f in &event_frames {
        assert_eq!(f["conversation_id"], "conv-r");
        assert_eq!(f["generation"], 1, "首个 turn 代次为 1");
    }
    let kinds: Vec<&str> = event_frames
        .iter()
        .map(|f| f["event"]["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"text_delta"));
    assert!(kinds.contains(&"chat_finished"), "turn 必须终结: {kinds:?}");

    // 桌面 UI 扇出:同一批原始事件也进了 WebView 的 "llm" 事件流。
    let ui = ui_events.clone();
    wait_until("桌面 UI 收到 chat_finished", || {
        ui.lock()
            .unwrap()
            .iter()
            .any(|v| v["kind"] == "chat_finished")
    })
    .await;
    {
        let ui = ui_events.lock().unwrap();
        assert!(ui.iter().any(|v| v["kind"] == "user_message_committed"
            && v["conversation_id"] == "conv-r"
            && v["content"] == "远程你好"));
    }

    // 会话映射:chat_id = conversation_id 的恒等映射落 remote: 前缀。
    let mapped = with_runtime(&remote.inner, |h| h.sessions.clone())
        .await
        .expect("runtime alive");
    assert_eq!(
        mapped.lock().await.get("remote:conv-r").as_deref(),
        Some("conv-r")
    );
}

// ─── disable:定向 abort + fanout 摘除 ────────────────────────────────────

/// disable:shutdown + watcher fanout 摘除 + abort `remote:` / `peer:`
/// 前缀的 conv(共享 abort 表里的桌面 / IM 条目一概不碰);幂等。
#[tokio::test]
async fn disable_aborts_remote_and_peer_turns_only_and_unregisters_sink() {
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    enable_inner(
        fx.app.handle(),
        &remote.inner,
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;
    assert_eq!(fx.registry.len(), 2, "remote + peer_agent 两槽(Task 6)");

    // 共享 abort 表登记三个在途 turn:remote / 桌面 / IM(feishu)，v2 已移除 peer: 会话映射。
    let (tx_remote, rx_remote) = watch::channel(false);
    let (tx_desktop, rx_desktop) = watch::channel(false);
    let (tx_im, rx_im) = watch::channel(false);
    {
        let llm = fx.app.state::<LLMState>();
        let mut flags = llm.abort_flags.lock().await;
        flags.insert("conv-remote".into(), Arc::new(tx_remote));
        flags.insert("conv-desktop".into(), Arc::new(tx_desktop));
        flags.insert("conv-im".into(), Arc::new(tx_im));
    }
    let sessions = with_runtime(&remote.inner, |h| h.sessions.clone())
        .await
        .unwrap();
    {
        let mut s = sessions.lock().await;
        s.put("remote:conv-remote", "conv-remote".into());
        s.put("feishu:oc_x", "conv-im".into());
    }
    assert!(remote.peer_bridge().await.is_some());

    stop_or_defer(fx.app.handle(), &remote.inner).await;
    assert!(*rx_remote.borrow(), "remote conv 必须被定向 abort");
    assert!(!*rx_desktop.borrow(), "桌面 conv 不得被误杀");
    assert!(!*rx_im.borrow(), "feishu conv 不得被误杀");
    assert_eq!(fx.registry.len(), 0, "watcher fanout 必须摘除");
    assert!(remote.peer_bridge().await.is_none());
    assert!(remote.inner.runtime.lock().await.is_none());

    // 幂等:再停一次不 panic。
    stop_or_defer(fx.app.handle(), &remote.inner).await;
}

/// Fix-1(2026-10-16,二轮 review):disable(stop_handle)对每个此前
/// online 的对端合成 bye(reason "offline")转发前端 —— 泵退出后
/// supervisor 收尾的 Offline{shutdown} 到达时 dispatch task 已 break,
/// handle_status_change 永远等不到这次迁移;没有本修复,前端设备缓存
/// 停在 online、侧栏远程实例不摘除,直到 app 重启。已离线的对端不
/// 重复发。
#[tokio::test]
async fn disable_synthesizes_bye_for_online_peers() {
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let events: Arc<StdMutex<Vec<serde_json::Value>>> = Arc::new(StdMutex::new(Vec::new()));
    let ev = events.clone();
    fx.app.listen(PEER_FRAME_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str(e.payload()) {
            ev.lock().unwrap().push(v);
        }
    });
    let remote = fx.app.state::<RemoteState>();
    enable_inner(
        fx.app.handle(),
        &remote.inner,
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    // 两台对端 hello 上线;dev-c 随后真实 bye 离线(已离线的不重复合成)。
    for dev in ["dev-b", "dev-c"] {
        relay.send_app_from_device(
            encode_peer_envelope(&PeerEnvelopeV2::new(
                format!("stream-{dev}"),
                1,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: dev.into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                }),
            ))
            .unwrap(),
            dev,
        );
    }
    wait_until("两台对端上线", || {
        let registry = &remote.peer_shared().registry;
        ["dev-b", "dev-c"]
            .iter()
            .all(|d| registry.get(d).map(|p| p.online).unwrap_or(false))
    })
    .await;
    relay.send_app_from_device(
        encode_peer_envelope(&PeerEnvelopeV2::new(
            "stream-dev-c",
            2,
            PeerFrameV2::Bye(PeerByeV2 {
                reason: PeerByeReason::Disabled,
            }),
        ))
        .unwrap(),
        "dev-c",
    );
    wait_until("dev-c 离线", || {
        !remote.peer_shared().registry.get("dev-c").unwrap().online
    })
    .await;

    stop_or_defer(fx.app.handle(), &remote.inner).await;

    let bye_count_for = |dev: &str| {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|v| {
                v["frame"]["type"] == "bye"
                    && v["from_device_id"] == dev
                    && v["direction"] == "incoming"
            })
            .count()
    };
    wait_until("dev-b 的合成 bye", || bye_count_for("dev-b") == 1).await;
    let events = events.lock().unwrap();
    let bye: Vec<&serde_json::Value> = events
        .iter()
        .filter(|v| v["frame"]["type"] == "bye" && v["from_device_id"] == "dev-b")
        .collect();
    assert_eq!(
        bye[0]["frame"]["reason"], "offline",
        "disable 合成 bye 的 reason 与 handle_status_change 同款: {bye:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|v| v["frame"]["type"] == "bye" && v["from_device_id"] == "dev-c")
            .count(),
        1,
        "disable 前已离线的对端只有真实 bye,不重复合成: {events:?}"
    );
    assert!(
        !remote.peer_shared().registry.get("dev-b").unwrap().online,
        "disable 后全部置灰(条目保留)"
    );
}

/// fake peer 出站口(记录 (target, frame);peer_tauri 测试同款)。
#[derive(Default)]
struct FakePeerSender {
    sent: StdMutex<Vec<(String, PeerFrameV2)>>,
    writes: StdMutex<Vec<tokio::sync::oneshot::Sender<Result<(), String>>>>,
}

impl PeerSender for FakePeerSender {
    fn send_to(&self, target_device_id: &str, frame: PeerFrameV2) {
        self.sent
            .lock()
            .unwrap()
            .push((target_device_id.to_string(), frame));
    }
    fn send_urgent_acked(
        &self,
        target_device_id: &str,
        frame: PeerFrameV2,
    ) -> Option<kaya_core::remote::peer_sender::PeerSendAck> {
        self.send_to(target_device_id, frame);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.writes.lock().unwrap().push(tx);
        Some(rx)
    }
}

/// stop_handle 的句柄级夹具:fake peer 出站口 + 真实 relay transport +
/// 手工装配的 RemoteRuntime。两台对端:dev-b 在线(进翻转名单)、dev-c
/// 已离线(不进)。
struct StopHandleFixture {
    fx: RemoteFixture,
    handle: RemoteRuntime,
    shutdown_rx: watch::Receiver<bool>,
    transport_shutdown_rx: watch::Receiver<bool>,
    peer_sender: Arc<FakePeerSender>,
    peer_shared: crate::peer_tauri::PeerShared,
}

async fn stop_handle_fixture(relay: &MockRelay, fx: RemoteFixture) -> StopHandleFixture {
    let peer_sender = Arc::new(FakePeerSender::default());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (transport_shutdown_tx, transport_shutdown_rx) = watch::channel(false);
    let token_provider: TokenProvider =
        Arc::new(|_| Box::pin(async { Ok("test-ticket".to_string()) }));
    let relay_config = RelayTransportConfig::new(
        relay.url().to_string(),
        "dev-self".to_string(),
        "本机".to_string(),
        env!("CARGO_PKG_VERSION").to_string(),
        token_provider,
    );
    let (relay_transport, _supervisor_join) =
        RelayTransport::start(relay_config, transport_shutdown_rx.clone());
    let relay_transport = Arc::new(relay_transport);
    let transport: Arc<dyn RemoteTransport> = relay_transport.clone();
    let sessions_path = sessions_path_for(&fx.home);
    if let Some(parent) = sessions_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let peer_shared = crate::peer_tauri::PeerShared::default();
    let hello = |name: &str| PeerHelloV2 {
        device_name: name.into(),
        protocol_v: PEER_PROTOCOL_VERSION,
        challenge_nonce: None,
        ack_nonce: None,
    };
    peer_shared
        .registry
        .upsert_hello("dev-b", &hello("B 机"), 1);
    peer_shared
        .registry
        .upsert_hello("dev-c", &hello("C 机"), 1);
    peer_shared.registry.mark_offline("dev-c");

    let llm = fx.app.state::<LLMState>();
    let pty = fx.app.state::<PtyState>();
    let assembled = crate::peer_tauri::assemble_with_sender(
        fx.app.handle(),
        peer_sender.clone(),
        &transport,
        peer_shared.clone(),
        &llm,
        &pty,
        "dev-self",
        device_path_for(&fx.home),
        "本机",
    );

    let agent_sink: Arc<dyn AgentStatusSink> = Arc::new(RecordingAgentStatusSink::default());
    let peer_sink_dyn: Arc<dyn AgentStatusSink> = assembled.sink;
    fx.registry.register("remote", agent_sink.clone());
    fx.registry.register("peer_agent", peer_sink_dyn.clone());

    let (spa_shutdown_tx, _) = watch::channel(false);
    let session_ticket = Arc::new(SessionRevocationTicket::always_live());
    let spa_downlink_queue = Arc::new(SpaDownlinkQueue::new(
        SPA_PREQUEUE_MAX_FRAMES,
        SPA_PREQUEUE_MAX_BYTES,
    ));
    let handle = RemoteRuntime {
        epoch: 0,
        session_ticket,
        shutdown: shutdown_tx,
        transport_shutdown: transport_shutdown_tx,
        shutdown_rx: shutdown_rx.clone(),
        relay: relay_transport,
        transport: transport.clone(),
        status_rx: transport.status(),
        spa_enabled: Arc::new(AtomicBool::new(true)),
        peer_enabled: Arc::new(AtomicBool::new(false)),
        spa_epoch: Arc::new(AtomicU64::new(1)),
        spa_shutdown: Arc::new(FastMutex::new(spa_shutdown_tx)),
        spa_cached: Arc::new(FastMutex::new(None)),
        spa_downlink_queue,
        generations: Arc::new(GenerationRegistry::new()),
        sessions: Arc::new(Mutex::new(SessionMap::load(sessions_path).await)),
        abort_flags: RemoteAbortFlags::default(),
        sink_registry: fx.registry.clone(),
        agent_sink,
        peer_sink_dyn,
        peer_reconcile: Arc::new(|| {}),
        peer_push_status: Arc::new(|_| {}),
        peer_sender: peer_sender.clone(),
        peer_bridge: assembled.bridge,
        peer_node_deps: assembled.node_deps,
        peer_shared: peer_shared.clone(),
        peer_self_device_id: "dev-self".into(),
    };
    StopHandleFixture {
        fx,
        handle,
        shutdown_rx,
        transport_shutdown_rx,
        peer_sender,
        peer_shared,
    }
}

/// review Fix(2026-10-16):stop_handle 在发出 shutdown 信号**之前**,按
/// mark_all_offline 的翻转名单向在线对端发**真实** Bye{reason:"shutdown"}
/// (spec §3 优雅退出帧 —— 此前由 dispatch task 的 farewell 发送,但
/// mark_all_offline 恒先落定使 online 过滤恒空,竞态必输,实际从不发出;
/// 修复后发送收进 stop_handle,dispatch task 的 farewell 已摘除)。
///
/// 直接构造 RemoteRuntime 注入 fake peer sender 锁定接线:在线对端恰好
/// 收到一条真实 bye、已离线对端不收、前端合成 bye(reason "offline",
/// Fix-1 语义)照旧发出、shutdown 信号与 fanout 摘除不回归。relay 指向
/// mock relay(干净连接,零 app_log,无需 HomeGuard)。
#[tokio::test(start_paused = true)]
async fn stop_handle_sends_graceful_bye_to_online_peers() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let events: Arc<StdMutex<Vec<serde_json::Value>>> = Arc::new(StdMutex::new(Vec::new()));
    let ev = events.clone();
    fx.app.listen(PEER_FRAME_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str(e.payload()) {
            ev.lock().unwrap().push(v);
        }
    });
    let StopHandleFixture {
        fx,
        handle,
        shutdown_rx,
        transport_shutdown_rx,
        peer_sender,
        peer_shared,
    } = stop_handle_fixture(&relay, fx).await;
    // sessions 锁短暂竞争（100ms < 250ms 预算）期间，Bye ACK 仍在总预算内且不持显示锁；
    // ACK 落定后关闭传输（超过 250ms 的严格预算边界由 #7 专测锁定）。
    let sessions = handle.sessions.clone();
    let delayed_sessions = sessions.lock().await;
    let mut stopping = Box::pin(stop_handle(fx.app.handle(), handle));
    assert!(futures::poll!(stopping.as_mut()).is_pending());
    assert!(*shutdown_rx.borrow(), "等待退出回执前必须立即关闭业务准入");
    tokio::time::advance(Duration::from_millis(100)).await;
    drop(delayed_sessions);
    assert!(futures::poll!(stopping.as_mut()).is_pending());
    assert!(
        !*transport_shutdown_rx.borrow(),
        "250ms 总预算内未收到回执前不得提前关闭传输"
    );
    assert!(
        peer_shared.agent_streams.try_lock().is_some(),
        "等待网络回执不得持显示锁"
    );
    peer_sender
        .writes
        .lock()
        .unwrap()
        .pop()
        .unwrap()
        .send(Ok(()))
        .unwrap();
    stopping.await;
    assert!(*transport_shutdown_rx.borrow(), "回执完成后才关闭传输");

    // 真实 bye:在线的 dev-b 恰好一条、reason "shutdown";dev-c 与本机零帧。
    {
        let sent = peer_sender.sent.lock().unwrap();
        assert_eq!(sent.len(), 1, "只对翻转对端发一条真实 bye: {sent:?}");
        assert_eq!(sent[0].0, "dev-b");
        assert!(
            matches!(&sent[0].1, PeerFrameV2::Bye(b) if b.reason == PeerByeReason::Shutdown),
            "真实 bye 的 reason 必须是 shutdown: {:?}",
            sent[0].1
        );
    }
    // 前端合成 bye(reason "offline")照旧(Fix-1 语义不破),已离线的
    // dev-c 不重复合成。
    wait_until("dev-b 的合成 bye", || {
        events.lock().unwrap().iter().any(|v| {
            v["frame"]["type"] == "bye"
                && v["from_device_id"] == "dev-b"
                && v["frame"]["reason"] == "offline"
        })
    })
    .await;
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|v| v["from_device_id"] == "dev-c"),
        "已离线对端不重复合成"
    );
    let stamp = peer_shared.agent_streams.lock().projection_stamp();
    let captured = events.lock().unwrap();
    let bye = captured
        .iter()
        .find(|event| event["frame"]["type"] == "bye" && event["from_device_id"] == "dev-b")
        .unwrap();
    assert_eq!(bye["frame"]["projection_epoch"], stamp.projection_epoch);
    assert_eq!(
        bye["frame"]["projection_revision"],
        stamp.projection_revision
    );
    drop(captured);
    // shutdown 信号已发 + watcher fanout 两槽摘除(既有行为不回归)。
    assert!(*shutdown_rx.borrow(), "shutdown 必须发出");
    assert_eq!(fx.registry.len(), 0, "watcher fanout 两槽摘除");
}

/// 取消窗口也必须关闭传输(2026-11-04,#172)。
///
/// 业务 shutdown 已发,但传输关停原本只在 `finish_shutdown_byes(...).await`
/// 内/后发生 —— future 若在前置锁或回执 await 处被 drop,传输 supervisor
/// 会一直存活(远端连接不落定)。任何退出路径都必须发一次关闭。
#[tokio::test(start_paused = true)]
async fn stop_handle_cancelled_in_await_window_still_closes_transport() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let StopHandleFixture {
        fx,
        handle,
        shutdown_rx,
        transport_shutdown_rx,
        ..
    } = stop_handle_fixture(&relay, fx).await;

    // 前置 sessions 锁被占住 → stop_handle 停在第一个 await 处。
    let sessions = handle.sessions.clone();
    let delayed_sessions = sessions.lock().await;
    let mut stopping = Box::pin(stop_handle(fx.app.handle(), handle));
    assert!(futures::poll!(stopping.as_mut()).is_pending());
    assert!(*shutdown_rx.borrow(), "业务停止票必须已发");

    // 取消:future 在 await 处被 drop(等价于 stop 被撤销 / 任务被取消)。
    drop(stopping);

    assert!(
        *transport_shutdown_rx.borrow(),
        "取消窗口也必须关闭传输,否则 supervisor 一直存活"
    );
    drop(delayed_sessions);
}

// ─── AuthFailed 终态 ─────────────────────────────────────────────────────
/// hello 被 relay 以 closed reason=auth 拒绝 → AuthFailed 终态:
/// transport status=auth_failed、last_error 落因、**不再重连**(负向
/// 断言窗口内零事件)。app_log 落盘走真实 HOME → HOME_LOCK + 双钉。
#[allow(clippy::await_holding_lock)] // HOME_LOCK 跨 await 持有是刻意的:串行化 process-global set_var
#[tokio::test]
async fn hello_auth_reject_is_terminal_no_reconnect() {
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();
    let relay = MockRelay::start().await;
    relay.set_hello_action(HelloAction::Reject(ClosedReason::Auth));
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    enable_inner(
        fx.app.handle(),
        &remote.inner,
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await
    .expect("enable(取票是注入的假源,hello 才被拒)");

    relay
        .wait_event(|e| matches!(e, MockEvent::Disconnected(1)))
        .await;
    let status_rx = with_runtime(&remote.inner, |h| h.status_rx.clone())
        .await
        .expect("runtime alive");
    wait_until("transport auth_failed", || {
        matches!(*status_rx.borrow(), TransportStatus::AuthFailed { .. })
    })
    .await;
    // auth 类断开不自动重连(设计 §4.2):Disconnected 已消费,
    // 窗口内不得再有任何连接事件。
    relay.expect_no_event(Duration::from_millis(300)).await;

    let status = build_status_payload(&remote.inner, &fx.home).await;
    assert_eq!(status.transport.as_deref(), Some("auth_failed"));
    let err = status.last_error.expect("AuthFailed 必须写 last_error");
    assert!(err.contains("auth"), "got: {err}");
}

// ─── llm_chat 接入:零成本路径与桌面 turn 扇出 ────────────────────────────

/// 零成本路径(测试锁死):远程未启用时 build_turn_sink 返回 None,
/// 且不建 channel / 不 spawn task / 代次表无登记 —— llm_chat 行为与
/// 接线前逐字节一致。
#[tokio::test]
async fn build_turn_sink_none_when_disabled() {
    let state = RemoteState::new();
    assert!(state.build_turn_sink("conv-1").await.is_none());
    assert!(
        state.inner.generations.current("conv-1").is_none(),
        "未启用不得登记代次"
    );
}

/// 远程在线时:build_turn_sink 出的 sink 经共享代次表晋级(generation
/// 从 1 开始),emit 的事件经 forwarder + transport 送达 mock relay —
/// 即 llm_chat 桌面 turn → 远程可见的完整链路。
#[tokio::test]
async fn build_turn_sink_delivers_desktop_turn_events() {
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    enable_inner(
        fx.app.handle(),
        &remote.inner,
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    let sink = remote
        .build_turn_sink("conv-desktop")
        .await
        .expect("远程在线时必须给出 sink");
    assert_eq!(sink.generation(), 1);
    sink.emit(LlmEvent::TextDelta {
        conversation_id: "conv-desktop".into(),
        message_id: "m1".into(),
        delta: "桌面正文".into(),
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 1,
    });
    let ev = relay
        .wait_event(|e| matches!(e, MockEvent::App(_, f) if f.payload["kind"] == "event"))
        .await;
    let MockEvent::App(_, frame) = ev else {
        unreachable!()
    };
    assert_eq!(frame.payload["conversation_id"], "conv-desktop");
    assert_eq!(frame.payload["generation"], 1);
    assert_eq!(frame.payload["event"]["kind"], "text_delta");
    assert_eq!(frame.payload["event"]["delta"], "桌面正文");
}

// ─── 多路复用 sink 的代次归属 ────────────────────────────────────────────

fn committed(conv: &str, content: &str) -> LlmEvent {
    LlmEvent::UserMessageCommitted {
        conversation_id: conv.into(),
        message_id: "m0".into(),
        content: content.into(),
        display_content: None,
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 0,
    }
}

fn delta(conv: &str, d: &str) -> LlmEvent {
    LlmEvent::TextDelta {
        conversation_id: conv.into(),
        message_id: "m1".into(),
        delta: d.into(),
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 0,
    }
}

fn finished(conv: &str) -> LlmEvent {
    LlmEvent::ChatFinished {
        conversation_id: conv.into(),
        finish_reason: "stop".into(),
        error: None,
        warnings: None,
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 0,
    }
}

fn test_spa_queue() -> Arc<SpaDownlinkQueue> {
    Arc::new(SpaDownlinkQueue::new(
        SPA_PREQUEUE_MAX_FRAMES,
        SPA_PREQUEUE_MAX_BYTES,
    ))
}

fn test_multiplex_sink(
    queue: Arc<SpaDownlinkQueue>,
    generations: Arc<GenerationRegistry>,
) -> Arc<RemoteTurnMultiplexSink> {
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (_spa_tx, spa_rx) = watch::channel(false);
    RemoteTurnMultiplexSink::new(
        queue,
        generations,
        1,
        spa_rx,
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicU64::new(1)),
        shutdown_rx,
        Arc::new(SessionRevocationTicket::always_live()),
    )
}

/// 代次归属(逐回合不可变 `for_turn` sink):Turn 1 与 Turn 2 各自钉死自己的
/// 代次，交错 emit / 提前 finish 互不借用、互不弹错。
#[test]
fn multiplex_generations_follow_turn_boundaries() {
    let queue = test_spa_queue();
    let multiplex = test_multiplex_sink(queue.clone(), Arc::new(GenerationRegistry::new()));
    let t1 = multiplex.for_turn();
    let t2 = multiplex.for_turn();
    t1.emit(committed("c", "第一问")); // gen1
    t1.emit(delta("c", "a")); // gen1
    t2.emit(committed("c", "又问")); // gen2 (重叠)
    t1.emit(finished("c")); // 旧 turn 终结 -> gen1
    t2.emit(delta("c", "b")); // 新 turn -> gen2
    t2.emit(finished("c")); // gen2
    let gens: Vec<u64> = (0..6)
        .map(|_| {
            queue.try_pop().expect("一事件一帧").frame.payload["generation"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert_eq!(gens, vec![1, 1, 2, 1, 2, 2]);
    assert!(queue.try_pop().is_none());
}

/// 栈空边界:turn 在 committed 前失败(chat_finished 先到)且 registry
/// 无登记 → **帧被丢弃**,绝不回退发 generation=0(0 是保留初始态,
/// SPA 无法做代次归属;2026-09-15 review I3);不晋级代次表,后续正常
/// turn 不受影响。栈空但 registry 有当前代次(桌面 turn 共享同一张
/// 代次表)时同样丢帧,不借用 —— 「按猜测发帧」面收窄(R2-#3)。
#[test]
fn multiplex_finished_before_committed_skips_gen0_frame() {
    let queue = test_spa_queue();
    let reg = Arc::new(GenerationRegistry::new());
    let sink = test_multiplex_sink(queue.clone(), reg.clone());
    sink.emit(finished("c"));
    assert!(queue.try_pop().is_none(), "generation=0 的帧绝不发出");
    assert!(reg.current("c").is_none(), "chat_finished 不得晋级代次表");
    // 后续正常 turn 从 gen1 起步,不受被丢帧影响。
    sink.emit(committed("c", "正常"));
    assert_eq!(queue.try_pop().unwrap().frame.payload["generation"], 1);
    // 补一条 finish 弹空在途栈(registry current 仍为 1),之后到达的
    // 残余事件不得借用 registry 代次发出。
    sink.emit(finished("c")); // 弹出 gen1,栈空
    assert_eq!(queue.try_pop().unwrap().frame.payload["generation"], 1);
    sink.emit(delta("c", "残余"));
    assert!(
        queue.try_pop().is_none(),
        "栈空残余事件不得借用 registry 代次发出"
    );
}

/// 逐回合不可变代次隔离（R4A #13 / R4B #10）：
/// 同 SPA 代次、同会话下 Turn 1 与 Turn 2 重叠，且 Turn 2 先于 Turn 1 结束：
/// - Turn 1 的迟到 delta / tool_call_completed / assistant_finished / 授权卡始终带 gen=1（绝不借用 gen=2）；
/// - Turn 2 先完成时带 gen=2（绝不弹走 Turn 1 的 gen=1）；
/// - Turn 1 随后中止完成时带 gen=1；
/// - 任一回合在 ChatFinished 之后到达的事件一律静默丢弃（0 帧）；
/// - 未 commit 先 ChatFinished 的 scoped sink 永久封闭且不晋级。
#[test]
fn scoped_remote_turn_sink_isolates_overlapping_turns_and_drops_post_finish() {
    let queue = test_spa_queue();
    let reg = Arc::new(GenerationRegistry::new());
    let multiplex = test_multiplex_sink(queue.clone(), reg.clone());
    let t1 = multiplex.for_turn();
    let t2 = multiplex.for_turn();

    // (a) Turn 1 commit (gen=1) -> Turn 2 commit (gen=2) -> Turn 1 迟到各类事件仍带 gen=1
    t1.emit(committed("conv-same", "A 问"));
    t2.emit(committed("conv-same", "B 问"));
    t1.emit(delta("conv-same", "A-late-delta"));
    t1.emit(LlmEvent::ToolCallCompleted {
        conversation_id: "conv-same".into(),
        message_id: "m1".into(),
        tool_call_id: "tc1".into(),
        result: Some(kaya_core::llm::events::ToolResultPayload {
            output: "ok".into(),
            redactions: vec![],
            metadata: None,
        }),
        error: None,
        stage: "exec".into(),
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 1,
    });
    t1.emit(LlmEvent::AssistantFinished {
        conversation_id: "conv-same".into(),
        message_id: "m1".into(),
        finish_reason: "stop".into(),
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 2,
    });
    t1.emit(LlmEvent::TuiControlGrantRequested {
        conversation_id: "conv-same".into(),
        tab_id: "tab-1".into(),
        agent_id: "kimi-code".into(),
        pid: 42,
        ts: 3,
        grant_id: None,
        device_id: None,
        device_name: None,
        generation: None,
        preview: None,
    });
    // 跨会话事件在已钉死 conv-same 的 t1 上必须被丢弃
    t1.emit(committed("conv-other", "cross-conv"));
    t1.emit(delta("conv-other", "cross-delta"));

    // (b) Turn 2 先结束 -> 携带 gen=2
    t2.emit(delta("conv-same", "B-delta"));
    t2.emit(finished("conv-same"));

    // (c) Turn 1 随后以 aborted 结束 -> 携带 gen=1
    t1.emit(LlmEvent::ChatFinished {
        conversation_id: "conv-same".into(),
        finish_reason: "aborted".into(),
        error: None,
        warnings: None,
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 4,
    });

    // (d) 终结后的残余事件必须全丢（0 帧）
    t1.emit(delta("conv-same", "after-finish-1"));
    t1.emit(finished("conv-same"));
    t1.emit(committed("conv-same", "recommit-1"));
    t2.emit(delta("conv-same", "after-finish-2"));
    t2.emit(finished("conv-same"));

    // 未 commit 先 ChatFinished 的 scoped sink 永久封闭且不分配 gen
    let t3 = multiplex.for_turn();
    t3.emit(finished("conv-same"));
    t3.emit(committed("conv-same", "late-commit-3"));
    t3.emit(delta("conv-same", "late-delta-3"));

    let mut events = Vec::new();
    while let Some(item) = queue.try_pop() {
        events.push((
            item.frame.payload["conversation_id"]
                .as_str()
                .unwrap()
                .to_string(),
            item.frame.payload["generation"].as_u64().unwrap(),
            item.frame.payload["event"]["kind"]
                .as_str()
                .unwrap()
                .to_string(),
        ));
    }
    assert_eq!(
        events,
        vec![
            ("conv-same".into(), 1, "user_message_committed".into()),
            ("conv-same".into(), 2, "user_message_committed".into()),
            ("conv-same".into(), 1, "text_delta".into()),
            ("conv-same".into(), 1, "tool_call_completed".into()),
            ("conv-same".into(), 1, "assistant_finished".into()),
            ("conv-same".into(), 1, "tui_control_grant_requested".into()),
            ("conv-same".into(), 2, "text_delta".into()),
            ("conv-same".into(), 2, "chat_finished".into()),
            ("conv-same".into(), 1, "chat_finished".into()),
        ]
    );
    assert_eq!(reg.current("conv-same"), Some(2));
    assert_eq!(reg.current("conv-other"), None);
}

/// (e) 停用 SPA 立即静默所有在途 `ScopedRemoteTurnSink`，重开新 SPA 代次后旧 turn sink 永不复活。
#[test]
fn scoped_remote_turn_sink_silenced_immediately_on_spa_disable() {
    let queue = test_spa_queue();
    let generations = Arc::new(GenerationRegistry::new());
    let spa_enabled = Arc::new(AtomicBool::new(true));
    let spa_epoch = Arc::new(AtomicU64::new(1));
    let (spa_tx_1, spa_rx_1) = watch::channel(false);
    let spa_shutdown = Arc::new(FastMutex::new(spa_tx_1));
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let ticket = Arc::new(SessionRevocationTicket::always_live());

    let multiplex_epoch1 = RemoteTurnMultiplexSink::new(
        queue.clone(),
        generations.clone(),
        1,
        spa_rx_1,
        spa_enabled.clone(),
        spa_epoch.clone(),
        shutdown_rx.clone(),
        ticket.clone(),
    );
    let t1 = multiplex_epoch1.for_turn();
    let t2 = multiplex_epoch1.for_turn();
    t1.emit(committed("conv-spa", "q1"));
    t2.emit(committed("conv-spa", "q2"));
    assert_eq!(queue.try_pop().unwrap().frame.payload["generation"], 1);
    assert_eq!(queue.try_pop().unwrap().frame.payload["generation"], 2);

    let cached_dummy = Arc::new(FastMutex::new(None));
    revoke_spa_components(
        &spa_epoch,
        &spa_enabled,
        &spa_shutdown,
        &cached_dummy,
        Some(&queue),
    );

    t1.emit(delta("conv-spa", "stale-1"));
    t2.emit(delta("conv-spa", "stale-2"));
    t1.emit(finished("conv-spa"));
    t2.emit(finished("conv-spa"));
    assert!(
        queue.try_pop().is_none(),
        "SPA 停用后在途 scoped sink 必须零入队"
    );

    // 重开到 epoch 3 后，旧 epoch-1 的 t1/t2 仍永久失效且不影响 epoch 3 的新 scoped sink
    enable_spa_components(&spa_epoch, &spa_enabled, &spa_shutdown, &cached_dummy);
    let epoch3 = spa_epoch.load(Ordering::Acquire);
    let spa_rx_3 = spa_shutdown.lock().subscribe();
    let multiplex_epoch3 = RemoteTurnMultiplexSink::new(
        queue.clone(),
        generations,
        epoch3,
        spa_rx_3,
        spa_enabled,
        spa_epoch,
        shutdown_rx,
        ticket,
    );
    let t3 = multiplex_epoch3.for_turn();
    t3.emit(committed("conv-spa", "q3"));
    assert_eq!(queue.try_pop().unwrap().frame.payload["generation"], 3);

    t1.emit(delta("conv-spa", "stale-after-reenable-1"));
    t2.emit(finished("conv-spa"));
    assert!(queue.try_pop().is_none());

    t3.emit(delta("conv-spa", "live-3"));
    t3.emit(finished("conv-spa"));
    assert_eq!(queue.try_pop().unwrap().frame.payload["generation"], 3);
    assert_eq!(queue.try_pop().unwrap().frame.payload["generation"], 3);
    assert!(queue.try_pop().is_none());
}

/// 直接调用 `RemoteTurnMultiplexSink::emit` 时，携带 `turn_id` 的事件按 `(conv, turn_id)` 隔离，
/// 不借用也不提前弹出另一回合代次。
#[test]
fn multiplex_direct_emit_keyed_by_turn_id_isolates_concurrent_turns() {
    let with_turn_id = |mut ev: LlmEvent, tid: &str| {
        match &mut ev {
            LlmEvent::UserMessageCommitted { turn_id, .. }
            | LlmEvent::TextDelta { turn_id, .. }
            | LlmEvent::AssistantFinished { turn_id, .. }
            | LlmEvent::ChatFinished { turn_id, .. } => *turn_id = Some(tid.to_string()),
            _ => {}
        }
        ev
    };
    let queue = test_spa_queue();
    let sink = test_multiplex_sink(queue.clone(), Arc::new(GenerationRegistry::new()));
    sink.emit(with_turn_id(committed("c", "A"), "tid-1")); // gen=1
    sink.emit(with_turn_id(committed("c", "B"), "tid-2")); // gen=2
    sink.emit(with_turn_id(delta("c", "A-late"), "tid-1")); // gen=1
    sink.emit(with_turn_id(finished("c"), "tid-2")); // gen=2 先结束
    sink.emit(with_turn_id(delta("c", "B-post-finish"), "tid-2")); // 已结束丢弃
    sink.emit(with_turn_id(committed("c", "B-recommit"), "tid-2")); // 已结束 tid 不重分配
    sink.emit(with_turn_id(finished("c"), "tid-1")); // gen=1 后结束
    sink.emit(with_turn_id(delta("c", "A-post-finish"), "tid-1")); // 已结束丢弃

    let got: Vec<(u64, String)> = std::iter::from_fn(|| queue.try_pop())
        .map(|item| {
            (
                item.frame.payload["generation"].as_u64().unwrap(),
                item.frame.payload["event"]["kind"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (1, "user_message_committed".into()),
            (2, "user_message_committed".into()),
            (1, "text_delta".into()),
            (2, "chat_finished".into()),
            (1, "chat_finished".into()),
        ]
    );
}

// ─── remote_auth_tick(boot 自动拉起 / 登录态自愈)─────────────────────────

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[tokio::test(flavor = "current_thread")]
async fn auth_tick_ignores_workspace_identity_and_remote_switch() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let home = std::path::Path::new(&fx.home);
    let old_path = home.join(".kaya/remote/device.json");
    let old = DeviceIdentity {
        device_id: new_ulid(),
        device_name: "old".into(),
        spa_enabled: true,
    };
    save_device(&old_path, &old).await.unwrap();
    let current = ensure_device_identity(&fx.home).await.unwrap();
    assert_ne!(current.device_id, old.device_id);
    assert!(!current.spa_enabled);
    let path = device_path_for(&fx.home);
    assert_eq!(path, home.join(".kaya-host/remote-access/device.json"));
    remote_auth_tick(
        fx.app.handle(),
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await;
    assert!(fx
        .app
        .state::<RemoteState>()
        .inner
        .runtime
        .lock()
        .await
        .is_none());
    assert_eq!(load_device(&old_path).unwrap().unwrap(), old);
    std::fs::hard_link(&path, home.join(".kaya/remote/link")).unwrap();
    assert!(load_device(&path).is_err());
    assert!(ensure_device_identity(&fx.home).await.is_err());
    assert!(update_device_at(&path, |dev| dev.spa_enabled = true)
        .await
        .is_err());
    assert!(save_device(&path, &old).await.is_err());
}

/// enabled-on-disk + 未在跑 → tick 触发 enable(relay 收到 hello)。
#[tokio::test]
async fn auth_tick_enables_when_enabled_on_disk_and_not_running() {
    // WSS 经 net::proxy_ws 读取进程级代理运行态:必须持 guard 发布 Direct
    // (隔离运行/并发序下运行态可能是 Loading,fail closed 会让连接全挂)。
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    // 持久化开关:enabled=true(boot / 自愈拉起的唯一依据)。
    save_device(
        &device_path_for(&fx.home),
        &DeviceIdentity {
            device_id: new_ulid(),
            device_name: "tick 测试机".into(),
            spa_enabled: true,
        },
    )
    .await
    .unwrap();
    remote_auth_tick(
        fx.app.handle(),
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await;
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;
    let remote = fx.app.state::<RemoteState>();
    assert!(
        remote.inner.runtime.lock().await.is_some(),
        "tick 必须拉起运行时"
    );
}

/// 已登录但订阅过期(expired 快照)+ enabled-on-disk + 未在跑 → tick
/// 不得拉起运行时(remote 挂付费门 require_paid_access("remote"),
/// expired / cancelled 均无 remote 权限,等下一次 auth 事件)。
#[tokio::test]
async fn auth_tick_does_not_enable_when_logged_in_expired_and_enabled_on_disk() {
    // WSS 经 net::proxy_ws 读取进程级代理运行态:必须持 guard 发布 Direct
    // (隔离运行/并发序下运行态可能是 Loading,fail closed 会让连接全挂)。
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    // 覆写 fixture 的 paid 快照为 expired(5 天前到期)。
    let mut snap = paid_snapshot();
    snap.status = Status::Expired;
    snap.subscription_expires_at = Some(chrono::Utc::now() - chrono::Duration::days(5));
    *fx.app
        .state::<AuthState>()
        .snapshot
        .try_write()
        .expect("uncontested") = Some(snap);
    save_device(
        &device_path_for(&fx.home),
        &DeviceIdentity {
            device_id: new_ulid(),
            device_name: "tick 测试机".into(),
            spa_enabled: true,
        },
    )
    .await
    .unwrap();
    remote_auth_tick(
        fx.app.handle(),
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await;
    relay.expect_no_event(Duration::from_millis(300)).await;
    let remote = fx.app.state::<RemoteState>();
    assert!(
        remote.inner.runtime.lock().await.is_none(),
        "expired 快照: tick 不得拉起运行时(remote 是付费功能)"
    );
}

/// 未登录(snapshot=None)+ enabled-on-disk + 未在跑 → tick 不拉起
/// (登录门,raw IPC / 登出态不得自愈拉起)。
#[tokio::test]
async fn auth_tick_does_not_enable_when_logged_out() {
    // WSS 经 net::proxy_ws 读取进程级代理运行态:必须持 guard 发布 Direct
    // (隔离运行/并发序下运行态可能是 Loading,fail closed 会让连接全挂)。
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    *fx.app
        .state::<AuthState>()
        .snapshot
        .try_write()
        .expect("uncontested") = None;
    save_device(
        &device_path_for(&fx.home),
        &DeviceIdentity {
            device_id: new_ulid(),
            device_name: "tick 测试机".into(),
            spa_enabled: true,
        },
    )
    .await
    .unwrap();
    remote_auth_tick(
        fx.app.handle(),
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await;
    relay.expect_no_event(Duration::from_millis(300)).await;
    let remote = fx.app.state::<RemoteState>();
    assert!(
        remote.inner.runtime.lock().await.is_none(),
        "未登录时 tick 不得拉起运行时"
    );
}

/// B 端独立启停 + 零 Chat 模型依赖 + 登出即时清态 + SPA/Peer 双开关解耦测试。
#[tokio::test]
async fn relay_decouples_spa_from_peer_and_wipes_state_on_logout() {
    use kaya_core::remote::peer_access::{save_peer_access, PeerAccessConfig};

    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();

    // 1. B 节点：peers.enabled=true, spa_enabled=false, 无 Chat 模型 → Relay 仍可连接且不挂载 SPA。
    let access_dir = crate::peer_tauri::peer_access_dir_for(&fx.home);
    save_peer_access(
        &access_dir,
        &PeerAccessConfig {
            enabled: true,
            ..Default::default()
        },
    )
    .unwrap();
    reconcile_relay_with_overrides(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source(relay.url())),
            ..Default::default()
        },
        false,
    )
    .await;
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;
    let spa_mounted = with_runtime(&remote.inner, |h| h.spa_enabled.load(Ordering::Acquire))
        .await
        .expect("runtime alive");
    assert!(!spa_mounted, "spa_enabled=false 时不得挂载 RemoteInbound");
    assert!(remote.build_turn_sink("conv-1").await.is_none());

    // 插入在线对端与待决数据，验证登出清态。
    remote.peer_shared().registry.upsert_hello(
        "dev-b",
        &PeerHelloV2 {
            device_name: "对端".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    assert_eq!(remote.peer_shared().registry.list().len(), 1);

    // 2. 换号/登出：AuthState::replace_snapshot 钩子立即停机并清空 PeerShared。
    let app_handle = fx.app.handle().clone();
    let remote_state = fx.app.state::<RemoteState>();
    let remote_revoke_flag = Arc::new(AtomicBool::new(false));
    let flag_c = remote_revoke_flag.clone();
    let auth = fx.app.state::<AuthState>();
    auth.set_remote_revoker(Arc::new(move || {
        flag_c.store(true, Ordering::SeqCst);
        if let Some(r) = app_handle.try_state::<RemoteState>() {
            r.stop_and_clear_sync(&app_handle);
        }
    }));
    auth.replace_snapshot(None).await;
    assert!(remote_revoke_flag.load(Ordering::SeqCst));
    wait_until("登出立即停机并清空 PeerShared", || {
        remote_state
            .inner
            .runtime
            .try_lock()
            .is_ok_and(|g| g.is_none())
            && remote_state.peer_shared().registry.list().is_empty()
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn token_provider_timestamps_cache_after_slow_fetch_and_logged_out_event_wipes() {
    let source: TicketSource = Arc::new(move || {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(200)).await;
            Ok(("fresh-after-sleep".to_string(), "ws://x".to_string()))
        })
    });
    let provider = make_token_provider(source, "seed".into());
    // force_refresh=true 耗时 200s；缓存时刻必须按签票完成时计，随后推进 100s 仍有效。
    assert_eq!(provider(true).await.unwrap(), "fresh-after-sleep");
    tokio::time::advance(Duration::from_secs(100)).await;
    assert_eq!(provider(false).await.unwrap(), "fresh-after-sleep");
}

#[tokio::test]
async fn auth_logged_out_event_stops_relay_and_wipes_peer_shared() {
    use tauri::Emitter;
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    spawn_remote_auth_watch(fx.app.handle().clone());
    enable_inner(
        fx.app.handle(),
        &remote.inner,
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;
    remote.peer_shared().registry.upsert_hello(
        "dev-b",
        &PeerHelloV2 {
            device_name: "B".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    *fx.app.state::<AuthState>().snapshot.write().await = None;
    fx.app.emit("auth:logged-out", ()).unwrap();
    wait_until("auth:logged-out 停机并清空 PeerShared", || {
        remote.inner.runtime.try_lock().is_ok_and(|g| g.is_none())
            && remote.peer_shared().registry.list().is_empty()
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn app_exit_graceful_shutdown_sends_bye_and_stops_once() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let StopHandleFixture {
        fx,
        handle,
        shutdown_rx,
        transport_shutdown_rx,
        peer_sender,
        ..
    } = stop_handle_fixture(&relay, fx).await;
    {
        let remote = fx.app.state::<RemoteState>();
        let mut rt = remote.inner.runtime.lock().await;
        *rt = Some(handle);
    }
    let app_h = fx.app.handle().clone();
    let remote_state = fx.app.state::<RemoteState>();
    let writes = &peer_sender.writes;
    let mut fut = Box::pin(remote_state.shutdown_graceful(&app_h));
    assert!(futures::poll!(fut.as_mut()).is_pending());
    for tx in writes.lock().unwrap().drain(..) {
        let _ = tx.send(Ok(()));
    }
    fut.await;
    assert!(*shutdown_rx.borrow());
    assert!(*transport_shutdown_rx.borrow());
    {
        let sent = peer_sender.sent.lock().unwrap();
        assert!(
            sent.iter().any(|(d, f)| d == "dev-b"
                && matches!(f, PeerFrameV2::Bye(b) if b.reason == PeerByeReason::Shutdown)),
            "正常退出必须向在线对端发送 Bye(Shutdown): {sent:?}"
        );
    }
    // 第二次调用必须是 no-op。
    remote_state.shutdown_graceful(&app_h).await;
}

/// 在跑且 transport 健康(非 AuthFailed)→ tick 纯内存读,零动作。
#[tokio::test]
async fn auth_tick_noop_when_running_and_transport_healthy() {
    // WSS 经 net::proxy_ws 读取进程级代理运行态:必须持 guard 发布 Direct
    // (隔离运行/并发序下运行态可能是 Loading,fail closed 会让连接全挂)。
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    enable_inner(
        fx.app.handle(),
        &remote.inner,
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    // tick 若误动作会经注入的 overrides 向 relay2 发起连接。
    let relay2 = MockRelay::start().await;
    remote_auth_tick(
        fx.app.handle(),
        enable_overrides(&relay2, scripted_clients(vec![])),
    )
    .await;
    relay2.expect_no_event(Duration::from_millis(300)).await;
    assert!(remote.inner.runtime.lock().await.is_some());
}

/// 在跑但 transport 已 AuthFailed 终态 → tick 重新 enable(隐式 stop
/// 旧实例,新连接重新握手)。app_log 落盘(auth 拒绝路径)→ HOME_LOCK
/// + HomeGuard 双钉。
#[allow(clippy::await_holding_lock)] // HOME_LOCK 跨 await 持有是刻意的:串行化 process-global set_var
#[tokio::test]
async fn auth_tick_reenables_when_transport_auth_failed() {
    // WSS 经 net::proxy_ws 读取进程级代理运行态:必须持 guard 发布 Direct
    // (隔离运行/并发序下运行态可能是 Loading,fail closed 会让连接全挂)。
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();
    let relay = MockRelay::start().await;
    relay.set_hello_action(HelloAction::Reject(ClosedReason::Auth));
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    enable_inner(
        fx.app.handle(),
        &remote.inner,
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await
    .expect("enable(取票是注入的假源,hello 才被拒)");
    let status_rx = with_runtime(&remote.inner, |h| h.status_rx.clone())
        .await
        .expect("runtime alive");
    wait_until("transport auth_failed", || {
        matches!(*status_rx.borrow(), TransportStatus::AuthFailed { .. })
    })
    .await;
    relay
        .wait_event(|e| matches!(e, MockEvent::Disconnected(1)))
        .await;

    relay.set_hello_action(HelloAction::Accept);
    remote_auth_tick(
        fx.app.handle(),
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await;
    let ev = relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;
    let MockEvent::Hello(id2, _) = ev else {
        unreachable!()
    };
    assert_eq!(id2, 2, "AuthFailed 终态后 tick 必须重拉(新连接上握手)");
    assert!(remote.inner.runtime.lock().await.is_some());
}

/// enable 在途(取票段阻塞)时收到 disable:pending_stop 在 enable
/// 锁尾消费 —— 最终 runtime 为空、fanout 摘除,enable 本身正常返回
/// (channel_start 同款「既不丢也不双执行」语义)。
#[tokio::test]
async fn disable_during_enable_is_consumed_at_lock_tail() {
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let inner = fx.app.state::<RemoteState>().inner.clone();
    // 取票源:进入即打点,随后挂起等测试释放。
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(tokio::sync::Notify::new());
    let source: TicketSource = {
        let ws = relay.url().to_string();
        let entered = entered.clone();
        let release = release.clone();
        Arc::new(move || {
            let ws = ws.clone();
            let entered = entered.clone();
            let release = release.clone();
            Box::pin(async move {
                entered.store(true, Ordering::SeqCst);
                release.notified().await;
                Ok(("test-ticket".to_string(), ws))
            })
        })
    };
    let app_handle = fx.app.handle().clone();
    let inner_for_enable = inner.clone();
    let enable_join = tokio::spawn(async move {
        enable_inner(
            &app_handle,
            &inner_for_enable,
            EnableOverrides {
                ticket_source: Some(source),
                clients: Some(scripted_clients(vec![])),
                ..Default::default()
            },
        )
        .await
    });
    // enable 已进入取票段(必然已持 starting 锁)。
    wait_until("enable 进入取票段", || entered.load(Ordering::SeqCst)).await;
    // disable:锁被占 → 登记 pending_stop + 挂等锁兜底。
    stop_or_defer(fx.app.handle(), &inner).await;
    release.notify_one();
    enable_join
        .await
        .expect("enable join")
        .expect("enable 本身应正常完成");
    assert!(
        inner.runtime.lock().await.is_none(),
        "pending_stop 必须在 enable 锁尾落定"
    );
    assert_eq!(fx.registry.len(), 0, "watcher fanout 必须摘除");
}

// ─── build_turn_deps 装配(v2.4.0 终审 M2)────────────────────────────────

/// 远程入口与桌面 / IM 同构(2026-09-23):build_turn_deps 必须把
/// LLMState 的态势注册表 / 注入指纹 / 重复写入兜底**同一 Arc** 接进
/// TurnConfig —— 此前三个字段硬编码 None,文档宣称的「三入口同构」
/// 在远程入口并未落地(态势不注入、recent_activity 不回填、
/// terminal_write 的 busy/重复兜底不激活)。
#[tokio::test]
async fn build_turn_deps_wires_shared_situation_stores() {
    let fx = remote_fixture();
    let llm = fx.app.state::<LLMState>();
    let channel = fx.app.state::<ChannelState>();
    let auth = fx.app.state::<AuthState>();
    let (cfg, _clients) = build_turn_deps(
        fx.app.handle(),
        &llm,
        &channel,
        &auth,
        None,
        Some(scripted_clients(vec![])),
        ByokRevalidateContext::default(),
    )
    .await
    .expect("build_turn_deps");
    let reg = cfg.agent_registry.expect("agent_registry 必须接线");
    assert!(
        Arc::ptr_eq(&reg, &llm.agent_state_registry),
        "必须是 LLMState 的同一注册表实例(与桌面/IM 共享)"
    );
    let fp = cfg
        .situation_fingerprints
        .expect("situation_fingerprints 必须接线");
    assert!(Arc::ptr_eq(&fp, &llm.situation_fingerprints));
    let wd = cfg.write_dedup.expect("write_dedup 必须接线");
    assert!(Arc::ptr_eq(&wd, &llm.write_dedup));
}

// ─── peer_push_tab_status：cwd / 标签补推的退出过滤与出帧口径（2026-10-17）──

/// 第三条出站路径（`RemoteState::peer_push_tab_status`）的真实接线：
/// 运行中条目 → 出 `agent_event` status_update（带 scrub 后的 cwd/project）；
/// 已 Exited 条目 → 零帧（对端 agent_exited 已摘卡，补推会把卡片复活成幽灵）。
///
/// 出站口在 enable 后替换为同步 fake：真实 `RelayPeerSender` 即便已改为
/// 单 worker 有序队列，投递仍是异步的（「某帧不存在」只能靠等待窗口），
/// 且本用例要断言的是**取帧口径**而非传输。fake 同步记录，断言确定。
#[tokio::test]
async fn peer_push_tab_status_skips_exited_entries() {
    use kaya_core::agents::state_registry::{
        apply_payload, replace_pane_projects, update_registry_cwd, AgentRunState,
    };

    #[derive(Default)]
    struct FakePeerSender {
        sent: StdMutex<Vec<(String, PeerFrameV2)>>,
    }
    impl PeerSender for FakePeerSender {
        fn send_to(&self, target_device_id: &str, frame: PeerFrameV2) {
            self.sent
                .lock()
                .unwrap()
                .push((target_device_id.to_string(), frame));
        }
    }

    let sender = Arc::new(FakePeerSender::default());
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    enable_inner(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source(relay.url())),
            clients: Some(scripted_clients(vec![])),
            peer_sender: Some(sender.clone()),
            ..Default::default()
        },
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    kaya_core::remote::peer_access::save_peer_access(
        &crate::peer_tauri::peer_access_dir_for(&fx.home),
        &kaya_core::remote::peer_access::PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: [(
                peer_b.to_string(),
                kaya_core::remote::peer_access::PeerDevicePolicy {
                    device_name: "B 机".into(),
                    mode: kaya_core::remote::peer_protocol::PeerAccessMode::Observe,
                    agents: vec![],
                },
            )]
            .into_iter()
            .collect(),
        },
    )
    .expect("save peers.json");
    // 在线对端（扇出目标；不经 presence 泵，直接登记进 registry）。
    remote.inner.peer.registry.upsert_hello(
        peer_b,
        &PeerHelloV2 {
            device_name: "B 机".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );

    let registry = fx.app.state::<LLMState>().agent_state_registry.clone();
    for tab in ["t1", "t2"] {
        apply_payload(
            &mut registry.lock(),
            &TuiInteractionPayload {
                kind: "busy",
                tab_id: tab.into(),
                agent_id: "kimi-code".into(),
                excerpt: "正在跑".into(),
                options: vec![],
                status: None,
            },
            std::time::SystemTime::now(),
        );
        kaya_core::agents::state_registry::reconcile_observed_instance(
            &registry,
            tab,
            "kimi-code",
            Some("10:1"),
        );
    }
    update_registry_cwd(&registry, "t2", "/Users/x/proj");
    replace_pane_projects(&registry, &[("t2".to_string(), "文档站".to_string())]);

    // 首次补推：统一经 PeerWatcherSink / PeerAgentSink.exposed 登记，带 cwd/project。
    remote
        .peer_push_tab_status(&registry, &["t2".to_string()])
        .await;
    {
        let sent = sender.sent.lock().unwrap();
        assert!(
            sent.iter().any(|(d, f)| d == peer_b
                && matches!(
                    f,
                    PeerFrameV2::AgentEvent(e)
                        if e.pane_id == "t2"
                            && e.event_kind == PeerAgentEventKind::StatusUpdate
                            && e.cwd.as_deref() == Some("/Users/x/proj")
                            && e.project.as_deref() == Some("文档站")
                )),
            "运行中条目必须经 PeerAgentSink 发出 StatusUpdate(cwd/project): {sent:?}"
        );
    }

    // 退出后补推：t1 置 Exited；t1+t2 只允许 t2 一帧。
    registry.lock().get_mut("t1").expect("条目").state = AgentRunState::Exited;
    sender.sent.lock().unwrap().clear();
    remote
        .peer_push_tab_status(&registry, &["t1".to_string(), "t2".to_string()])
        .await;
    let sent = sender.sent.lock().unwrap();
    assert_eq!(sent.len(), 1, "Exited 条目不得再出帧: {sent:?}");
    match &sent[0].1 {
        PeerFrameV2::AgentEvent(e) => assert_eq!(e.pane_id, "t2"),
        other => panic!("帧类型错: {other:?}"),
    }
}

// ─── HomeGuard（app_log 落盘重定向；pty_tauri 测试同款）────────────────────

struct HomeGuard {
    previous: Option<String>,
    previous_userprofile: Option<String>,
    tmp: std::path::PathBuf,
}

impl HomeGuard {
    fn new() -> Self {
        let tmp =
            std::env::temp_dir().join(format!("kaya-remote-tauri-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let previous = std::env::var("HOME").ok();
        let previous_userprofile = std::env::var("USERPROFILE").ok();
        // Windows 上 get_home_dir 是 USERPROFILE 优先,双钉。
        std::env::set_var("HOME", &tmp);
        std::env::set_var("USERPROFILE", &tmp);
        Self {
            previous,
            previous_userprofile,
            tmp,
        }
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

async fn watchdog_test_panic() -> tokio::task::JoinError {
    tokio::spawn(async { panic!("watchdog regression") })
        .await
        .unwrap_err()
}

#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn watchdog_cannot_take_runtime_while_starting_is_held() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    enable_inner(
        fx.app.handle(),
        &remote.inner,
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await
    .unwrap();
    let identity = with_runtime(&remote.inner, |handle| handle.shutdown_rx.clone())
        .await
        .unwrap();
    let starting = remote.inner.starting.lock().await;
    let panic = watchdog_test_panic().await;
    let watchdog = on_remote_sub_task_exit(
        &remote.inner,
        fx.app.handle(),
        &identity,
        "test",
        Err(panic),
    );
    tokio::pin!(watchdog);
    // 精确推进真实future到首个阻塞点，不靠sleep猜任务是否获得调度。
    assert!(futures::poll!(&mut watchdog).is_pending());
    assert!(
        remote.inner.runtime.lock().await.is_some(),
        "持有starting的切换事务结束前watchdog不得take运行实例"
    );
    assert!(!*identity.borrow());
    drop(starting);
    watchdog.await;
    assert!(remote.inner.runtime.lock().await.is_none());
    assert!(*identity.borrow());
}

#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn watchdog_cleanup_serializes_new_enable_and_stale_identity_cannot_stop_replacement() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    enable_inner(
        fx.app.handle(),
        &remote.inner,
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await
    .unwrap();
    let (identity, sessions) = with_runtime(&remote.inner, |handle| {
        (handle.shutdown_rx.clone(), handle.sessions.clone())
    })
    .await
    .unwrap();
    // 真实stop_handle会等待sessions再做定向abort；该等待不能开放新enable。
    let session_guard = sessions.lock().await;
    let panic = watchdog_test_panic().await;
    let watchdog = on_remote_sub_task_exit(
        &remote.inner,
        fx.app.handle(),
        &identity,
        "test",
        Err(panic),
    );
    tokio::pin!(watchdog);
    assert!(futures::poll!(&mut watchdog).is_pending());
    assert!(
        remote.inner.runtime.lock().await.is_none(),
        "watchdog已take旧实例"
    );
    assert!(
        remote.inner.starting.try_lock().is_err(),
        "旧stop_handle完成前必须保留starting串行锁"
    );
    let inner = remote.inner.clone();
    let app = fx.app.handle().clone();
    let overrides = enable_overrides(&relay, scripted_clients(vec![]));
    let entered = Arc::new(tokio::sync::Notify::new());
    let attempted = entered.clone();
    let new_enable = tokio::spawn(async move {
        attempted.notify_one();
        enable_inner(&app, &inner, overrides).await
    });
    entered.notified().await;
    assert!(
        !new_enable.is_finished(),
        "并发enable必须等待旧实例完成stop"
    );
    assert!(remote.inner.runtime.lock().await.is_none());
    drop(session_guard);
    let (_, enabled) = tokio::join!(watchdog, new_enable);
    enabled.unwrap().unwrap();
    let replacement = with_runtime(&remote.inner, |handle| handle.shutdown_rx.clone())
        .await
        .unwrap();
    assert!(!replacement.same_channel(&identity));
    assert!(!*replacement.borrow());
    let before = remote.inner.peer.agent_streams.lock().projection_stamp();
    let panic = watchdog_test_panic().await;
    on_remote_sub_task_exit(
        &remote.inner,
        fx.app.handle(),
        &identity,
        "stale",
        Err(panic),
    )
    .await;
    let after = remote.inner.peer.agent_streams.lock().projection_stamp();
    assert_eq!(before.projection_epoch, after.projection_epoch);
    assert_eq!(before.projection_revision, after.projection_revision);
    assert!(!*replacement.borrow(), "旧身份回调不得停止新实例");
    assert!(
        remote.inner.last_error.lock().is_none(),
        "旧身份回调不得污染新实例错误态"
    );
    let _starting = remote.inner.starting.lock().await;
    stop_inner(&remote.inner, fx.app.handle()).await;
}

/// P1 #2 纯离线回归（零回环网络）：
/// - `stop_and_clear_sync`（持活跃 runtime）先发 WebView 合成 `bye`、`peer:grant-resolved(Expired)`、
///   向在线对端发送 `Bye(Shutdown)`，再立即清空 `PeerShared`；
/// - `stop_and_clear`（无活跃 runtime 分支）同样先发合成 `bye` 与 `peer:grant-resolved(Expired)`，再清空 `PeerShared`。
#[tokio::test]
async fn stop_and_clear_and_sync_emit_synthetic_bye_expired_grants_and_bye_before_wiping() {
    use kaya_core::remote::peer_agent_access::RemoteGrantOrigin;
    use kaya_core::remote::peer_protocol::{PeerGrantResolution, PEER_PROTOCOL_VERSION};
    use tauri::Listener;

    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";

    let frame_events: Arc<StdMutex<Vec<serde_json::Value>>> = Arc::new(StdMutex::new(Vec::new()));
    let fe = frame_events.clone();
    fx.app.listen(PEER_FRAME_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str(e.payload()) {
            fe.lock().unwrap().push(v);
        }
    });
    let resolved_events: Arc<StdMutex<Vec<serde_json::Value>>> =
        Arc::new(StdMutex::new(Vec::new()));
    let re = resolved_events.clone();
    fx.app
        .listen(crate::peer_tauri::PEER_GRANT_RESOLVED_EVENT, move |e| {
            if let Ok(v) = serde_json::from_str(e.payload()) {
                re.lock().unwrap().push(v);
            }
        });

    let seed_peer_and_origin = |shared: &crate::peer_tauri::PeerShared, grant_id: &str| {
        shared.registry.upsert_hello(
            peer_b,
            &PeerHelloV2 {
                device_name: "B 机".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            1,
        );
        shared.grant_origins.lock().insert(
            (peer_b.to_owned(), grant_id.to_owned()),
            crate::peer_tauri::bridge::TrackedRemoteGrantOrigin {
                grant_id: grant_id.to_owned(),
                device_id: peer_b.to_owned(),
                pane_id: "tab-1".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                origin: RemoteGrantOrigin::Desktop {
                    conversation_id: "conv-1".into(),
                },
                queue_on_grant: false,
                created_at: std::time::Instant::now(),
                expires_at: std::time::Instant::now() + crate::peer_tauri::bridge::ORIGIN_TTL,
            },
        );
    };

    // 1. 构造纯离线 RemoteRuntime 并挂入 Inner，测试 stop_and_clear_sync
    let peer_sender = Arc::new(FakePeerSender::default());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (transport_shutdown_tx, transport_shutdown_rx) = watch::channel(true);
    let token_provider: TokenProvider =
        Arc::new(|_| Box::pin(async { Ok("offline-ticket".to_string()) }));
    let relay_cfg = RelayTransportConfig::new(
        "ws://127.0.0.1:9/ws".to_string(),
        peer_self.to_string(),
        "本机".to_string(),
        env!("CARGO_PKG_VERSION").to_string(),
        token_provider,
    );
    let (relay_transport, _sup_join) = RelayTransport::start(relay_cfg, transport_shutdown_rx);
    let relay_transport = Arc::new(relay_transport);
    let transport: Arc<dyn RemoteTransport> = relay_transport.clone();
    let sessions_path = sessions_path_for(&fx.home);
    if let Some(parent) = sessions_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let llm = fx.app.state::<LLMState>();
    let pty = fx.app.state::<PtyState>();
    let assembled = crate::peer_tauri::assemble_with_sender(
        fx.app.handle(),
        peer_sender.clone(),
        &transport,
        remote.inner.peer.clone(),
        &llm,
        &pty,
        peer_self,
        device_path_for(&fx.home),
        "本机",
    );
    let agent_sink: Arc<dyn AgentStatusSink> = Arc::new(RecordingAgentStatusSink::default());
    let peer_sink_dyn: Arc<dyn AgentStatusSink> = assembled.sink;
    let (spa_shutdown_tx, _) = watch::channel(false);
    let logout_epoch = remote.inner.logged_out_epoch.load(Ordering::SeqCst);
    let session_ticket = Arc::new(SessionRevocationTicket::new(
        remote.inner.logged_out_epoch.clone(),
        logout_epoch,
    ));
    let spa_downlink_queue = test_spa_queue();
    let handle = RemoteRuntime {
        epoch: 0,
        session_ticket,
        shutdown: shutdown_tx,
        transport_shutdown: transport_shutdown_tx,
        shutdown_rx: shutdown_rx.clone(),
        relay: relay_transport,
        transport: transport.clone(),
        status_rx: transport.status(),
        spa_enabled: Arc::new(AtomicBool::new(true)),
        peer_enabled: Arc::new(AtomicBool::new(false)),
        spa_epoch: Arc::new(AtomicU64::new(1)),
        spa_shutdown: Arc::new(FastMutex::new(spa_shutdown_tx)),
        spa_cached: Arc::new(FastMutex::new(None)),
        spa_downlink_queue,
        generations: Arc::new(GenerationRegistry::new()),
        sessions: Arc::new(Mutex::new(SessionMap::load(sessions_path).await)),
        abort_flags: RemoteAbortFlags::default(),
        sink_registry: fx.registry.clone(),
        agent_sink,
        peer_sink_dyn,
        peer_reconcile: Arc::new(|| {}),
        peer_push_status: Arc::new(|_| {}),
        peer_sender: peer_sender.clone(),
        peer_bridge: assembled.bridge,
        peer_node_deps: assembled.node_deps,
        peer_shared: remote.inner.peer.clone(),
        peer_self_device_id: peer_self.into(),
    };
    *remote.inner.active_revoker.lock() = Some(revoker_from_runtime(&handle));
    *remote.inner.runtime.lock().await = Some(handle);
    seed_peer_and_origin(&remote.inner.peer, "g-sync-1");

    remote.stop_and_clear_sync(fx.app.handle());
    assert!(remote.inner.peer.registry.list().is_empty());
    assert!(remote.inner.peer.grant_origins.lock().is_empty());
    assert!(
        peer_sender.sent.lock().unwrap().iter().any(|(d, f)| {
            d == peer_b && matches!(f, PeerFrameV2::Bye(b) if b.reason == PeerByeReason::Shutdown)
        }),
        "stop_and_clear_sync 必须向在线对端发送 Bye(Shutdown)"
    );
    wait_until("stop_and_clear_sync WebView 事件", || {
        let has_bye = frame_events
            .lock()
            .unwrap()
            .iter()
            .any(|v| v["from_device_id"] == peer_b && v["frame"]["type"] == "bye");
        let has_expired = resolved_events.lock().unwrap().iter().any(|v| {
            v["grant_id"] == "g-sync-1"
                && v["resolution"] == serde_json::to_value(PeerGrantResolution::Expired).unwrap()
        });
        has_bye && has_expired
    })
    .await;

    // 2. runtime == None 离线分支：stop_and_clear 同样先发合成 bye 与 Expired 再清空 PeerShared
    frame_events.lock().unwrap().clear();
    resolved_events.lock().unwrap().clear();
    seed_peer_and_origin(&remote.inner.peer, "g-async-1");
    remote.stop_and_clear(fx.app.handle()).await;
    assert!(remote.inner.peer.registry.list().is_empty());
    assert!(remote.inner.peer.grant_origins.lock().is_empty());
    wait_until("stop_and_clear(runtime=None) WebView 事件", || {
        let has_bye = frame_events
            .lock()
            .unwrap()
            .iter()
            .any(|v| v["from_device_id"] == peer_b && v["frame"]["type"] == "bye");
        let has_expired = resolved_events.lock().unwrap().iter().any(|v| {
            v["grant_id"] == "g-async-1"
                && v["resolution"] == serde_json::to_value(PeerGrantResolution::Expired).unwrap()
        });
        has_bye && has_expired
    })
    .await;
}

/// 测试辅助：构建纯离线 RemoteRuntime 并返回 handle 与会话控制柄。
async fn build_offline_runtime_for_test(
    fx: &RemoteFixture,
    remote: &RemoteState,
    peer_self: &str,
    spa_enabled: bool,
    epoch: u64,
) -> (
    RemoteRuntime,
    Arc<FakePeerSender>,
    Arc<Mutex<SessionMap>>,
    watch::Receiver<bool>,
) {
    let peer_sender = Arc::new(FakePeerSender::default());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (_transport_shutdown_tx, transport_shutdown_rx) = watch::channel(true);
    let token_provider: TokenProvider =
        Arc::new(|_| Box::pin(async { Ok("offline-ticket".to_string()) }));
    let relay_cfg = RelayTransportConfig::new(
        "ws://127.0.0.1:9/ws".to_string(),
        peer_self.to_string(),
        "本机".to_string(),
        env!("CARGO_PKG_VERSION").to_string(),
        token_provider,
    );
    let (relay_transport, _sup_join) = RelayTransport::start(relay_cfg, transport_shutdown_rx);
    let relay_transport = Arc::new(relay_transport);
    let transport: Arc<dyn RemoteTransport> = relay_transport.clone();
    let sessions_path = sessions_path_for(&fx.home);
    if let Some(parent) = sessions_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let sessions = Arc::new(Mutex::new(SessionMap::load(sessions_path).await));
    let llm = fx.app.state::<LLMState>();
    let pty = fx.app.state::<PtyState>();
    let logout_epoch = remote.inner.logged_out_epoch.load(Ordering::SeqCst);
    let session_ticket = Arc::new(SessionRevocationTicket::new(
        remote.inner.logged_out_epoch.clone(),
        logout_epoch,
    ));
    let assembled = crate::peer_tauri::assemble_with_sender_and_ticket(
        fx.app.handle(),
        peer_sender.clone(),
        &transport,
        remote.inner.peer.clone(),
        &llm,
        &pty,
        peer_self,
        device_path_for(&fx.home),
        "本机",
        session_ticket.clone(),
    );
    let agent_sink: Arc<dyn AgentStatusSink> = Arc::new(RecordingAgentStatusSink::default());
    let peer_sink_dyn: Arc<dyn AgentStatusSink> = assembled.sink;
    if spa_enabled {
        fx.registry.register("remote", agent_sink.clone());
    }
    fx.registry.register("peer_agent", peer_sink_dyn.clone());
    let (spa_shutdown_tx, _) = watch::channel(!spa_enabled);
    let spa_downlink_queue = test_spa_queue();
    let handle = RemoteRuntime {
        epoch,
        session_ticket,
        shutdown: shutdown_tx,
        transport_shutdown: _transport_shutdown_tx,
        shutdown_rx: shutdown_rx.clone(),
        relay: relay_transport,
        transport: transport.clone(),
        status_rx: transport.status(),
        spa_enabled: Arc::new(AtomicBool::new(spa_enabled)),
        peer_enabled: Arc::new(AtomicBool::new(true)),
        spa_epoch: Arc::new(AtomicU64::new(1)),
        spa_shutdown: Arc::new(FastMutex::new(spa_shutdown_tx)),
        spa_cached: Arc::new(FastMutex::new(None)),
        spa_downlink_queue,
        generations: Arc::new(GenerationRegistry::new()),
        sessions: sessions.clone(),
        abort_flags: llm.abort_flags.clone(),
        sink_registry: fx.registry.clone(),
        agent_sink,
        peer_sink_dyn,
        peer_reconcile: Arc::new(|| {}),
        peer_push_status: Arc::new(|_| {}),
        peer_sender: peer_sender.clone(),
        peer_bridge: assembled.bridge,
        peer_node_deps: assembled.node_deps,
        peer_shared: remote.inner.peer.clone(),
        peer_self_device_id: peer_self.to_string(),
    };
    (handle, peer_sender, sessions, shutdown_rx)
}

#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn remote_disable_revokes_runtime_spa_ingress_and_returns_err_when_device_persist_fails() {
    use kaya_core::remote::peer_access::{save_peer_access, PeerAccessConfig};

    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    let self_id = new_ulid();

    let dev_path = device_path_for(&fx.home);
    save_device(
        &dev_path,
        &DeviceIdentity {
            device_id: self_id.clone(),
            device_name: "本机".into(),
            spa_enabled: true,
        },
    )
    .await
    .unwrap();
    save_peer_access(
        &crate::peer_tauri::peer_access_dir_for(&fx.home),
        &PeerAccessConfig {
            enabled: true,
            ..Default::default()
        },
    )
    .unwrap();

    let (handle, _sender, sessions, _rx) =
        build_offline_runtime_for_test(&fx, &remote, &self_id, true, 1).await;
    *remote.inner.active_bridge.write() = Some(handle.peer_bridge.clone());
    *remote.inner.runtime.lock().await = Some(handle);
    assert_eq!(fx.registry.len(), 2, "remote + peer_agent 均已注册");

    let (tx_remote, rx_remote) = watch::channel(false);
    fx.app
        .state::<LLMState>()
        .abort_flags
        .lock()
        .await
        .insert("conv-remote-r".into(), Arc::new(tx_remote));
    sessions
        .lock()
        .await
        .put("remote:conv-remote-r", "conv-remote-r".into());

    // 制造 device.json 原子写盘必败条件（device.json.tmp 为目录 → EISDIR），磁盘仍保留 spa_enabled=true。
    let blocking_tmp = dev_path.with_file_name("device.json.tmp");
    std::fs::create_dir_all(&blocking_tmp).unwrap();

    let res = remote_disable_inner(&remote, fx.app.handle()).await;
    assert!(res.is_err(), "device.json 持久化失败时必须明确返回 Err");

    let spa_flag = with_runtime(&remote.inner, |h| h.spa_enabled.load(Ordering::Acquire))
        .await
        .expect("peer_enabled=true 时底层 runtime 保持运行");
    assert!(!spa_flag, "落盘失败后运行时 SPA 入口也必须保持吊销");
    assert!(
        remote.build_turn_sink("conv-1").await.is_none(),
        "SPA 吊销后不得再构建 turn sink"
    );
    assert_eq!(fx.registry.len(), 1, "RemoteAgentSink 必须已摘除");
    assert!(*rx_remote.borrow(), "在途 remote 会话必须被定向 abort");
    let status = build_status_payload(&remote.inner, &fx.home).await;
    assert!(!status.spa_enabled, "状态快照必须反映 SPA 已停用");

    // 即使随后触发 reconcile（磁盘仍为陈旧 spa_enabled=true），也不得回切激活 SPA。
    remote.reconcile_relay_and_access(fx.app.handle()).await;
    let spa_after_reconcile =
        with_runtime(&remote.inner, |h| h.spa_enabled.load(Ordering::Acquire))
            .await
            .expect("peer_enabled=true");
    assert!(
        !spa_after_reconcile,
        "持久化失败后的 reconcile 不得从陈旧磁盘重新启用 SPA"
    );
    assert_eq!(fx.registry.len(), 1);
}

#[tokio::test]
async fn dynamic_remote_inbound_rejects_illegal_source_without_lazy_load_or_reply() {
    #[derive(Default)]
    struct RecordingDownlink {
        frames: parking_lot::Mutex<Vec<serde_json::Value>>,
    }
    impl RemoteDownlink for RecordingDownlink {
        fn send_frame(&self, payload: serde_json::Value) {
            self.frames.lock().push(payload);
        }
    }

    let fx = remote_fixture();
    let llm = fx.app.state::<LLMState>();
    let downlink = Arc::new(RecordingDownlink::default());
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let sessions_path = sessions_path_for(&fx.home);
    std::fs::create_dir_all(sessions_path.parent().unwrap()).unwrap();
    let event_queue = test_spa_queue();
    let inbound = DynamicRemoteInbound {
        app: fx.app.handle().clone(),
        device_id: new_ulid(),
        device_path: device_path_for(&fx.home),
        fallback_device_name: "本机".into(),
        session_ticket: Arc::new(SessionRevocationTicket::always_live()),
        spa_enabled: Arc::new(AtomicBool::new(true)),
        spa_epoch: Arc::new(AtomicU64::new(1)),
        spa_shutdown: Arc::new(FastMutex::new(watch::channel(false).0)),
        sessions: Arc::new(Mutex::new(SessionMap::load(sessions_path).await)),
        conversations: llm.conversations.clone(),
        dedup: Arc::new(Mutex::new(MsgIdDedup::new(64))),
        abort_flags: llm.abort_flags.clone(),
        generations: Arc::new(GenerationRegistry::new()),
        downlink_queue: event_queue,
        downlink_override: Some(downlink.clone()),
        pty_control: None,
        agent_control_override: None,
        snapshot_source: None,
        sessions_source: None,
        shutdown: shutdown_rx,
        clients_override: None,
        cached: Arc::new(FastMutex::new(None)),
        before_ensure_inbound_return_hook: None,
        before_byok_cache_hit_hook: None,
        before_first_request_hook: None,
        byok_pre_send_hook: None,
        key_store_factory: None,
        oauth_lookup: None,
    };

    // 无模型配置下若误入 ensure_inbound(true) 会触碰 keychain 并回传 DownPayload::Error。
    let illegal_frames = vec![
        AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: Some("peer-dev-1".into()),
            from_client_id: None,
            payload: serde_json::json!({
                "kind": "cmd", "cmd_id": "bad-1", "cmd": "chat_send",
                "args": { "user_text": "hi" }
            }),
        },
        AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: Some("peer-dev-1".into()),
            from_client_id: Some("spa-cli".into()),
            payload: serde_json::json!({
                "kind": "cmd", "cmd_id": "bad-2", "cmd": "chat_send",
                "args": { "user_text": "hi" }
            }),
        },
        AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: None,
            from_client_id: None,
            payload: serde_json::json!({
                "kind": "cmd", "cmd_id": "bad-3", "cmd": "chat_send",
                "args": { "user_text": "hi" }
            }),
        },
        AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: None,
            from_client_id: Some("  \t\n ".into()),
            payload: serde_json::json!({
                "kind": "cmd", "cmd_id": "bad-4", "cmd": "ping"
            }),
        },
    ];

    for frame in &illegal_frames {
        inbound.dispatch(frame).await;
    }
    assert!(
        downlink.frames.lock().is_empty(),
        "非法来源帧不得触发任何下行回复或错误帧: {:?}",
        *downlink.frames.lock()
    );
    assert!(
        inbound.cached.lock().is_none(),
        "非法来源帧不得触发 ensure_inbound 懒加载"
    );

    // 正向基线：合法 SPA 来源帧正常完成懒加载并回 ack。
    inbound
        .dispatch(&AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: None,
            from_client_id: Some("spa-valid-client".into()),
            payload: serde_json::json!({
                "kind": "cmd", "cmd_id": "ok-1", "cmd": "ping"
            }),
        })
        .await;
    assert!(inbound.cached.lock().is_some());
    let frames = downlink.frames.lock();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["kind"], "ack");
    assert_eq!(frames[0]["cmd_id"], "ok-1");
}

#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn reconcile_tears_down_existing_runtime_and_bridge_when_entitlement_expires() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    let self_id = new_ulid();
    save_device(
        &device_path_for(&fx.home),
        &DeviceIdentity {
            device_id: self_id.clone(),
            device_name: "本机".into(),
            spa_enabled: true,
        },
    )
    .await
    .unwrap();

    let (handle, _sender, _sessions, shutdown_rx) =
        build_offline_runtime_for_test(&fx, &remote, &self_id, true, 1).await;
    *remote.inner.active_bridge.write() = Some(handle.peer_bridge.clone());
    *remote.inner.runtime.lock().await = Some(handle);
    assert!(remote.peer_bridge().await.is_some());
    assert!(remote.inner.active_bridge.read().is_some());

    // 订阅过期（即便 runtime 健康且 dev_id 一致，也绝不能在 reuse 分支早退保留连接）。
    let mut expired = paid_snapshot();
    expired.status = Status::Expired;
    expired.subscription_expires_at = Some(chrono::Utc::now() - chrono::Duration::days(1));
    *fx.app
        .state::<AuthState>()
        .snapshot
        .try_write()
        .expect("uncontested") = Some(expired);

    remote.reconcile_relay_and_access(fx.app.handle()).await;
    assert!(
        remote.inner.runtime.lock().await.is_none(),
        "订阅失效后 reconcile 必须停止现有 runtime"
    );
    assert!(
        remote.peer_bridge().await.is_none() && remote.inner.active_bridge.read().is_none(),
        "订阅失效后 reconcile 必须清理 active_bridge"
    );
    assert!(*shutdown_rx.borrow(), "旧 runtime 的 shutdown 必须已触发");
    let status = build_status_payload(&remote.inner, &fx.home).await;
    assert!(
        status.last_error.is_some(),
        "订阅失效停机后应记录 last_error"
    );
}

#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn logout_background_teardown_cannot_wipe_rapid_relogin_runtime_or_peer_shared() {
    use kaya_core::remote::peer_agent_access::RemoteGrantOrigin;

    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    let self_id = new_ulid();
    save_device(
        &device_path_for(&fx.home),
        &DeviceIdentity {
            device_id: self_id.clone(),
            device_name: "本机".into(),
            spa_enabled: true,
        },
    )
    .await
    .unwrap();

    // 1. 挂载 Runtime 1 并写入登出前对端与授权起源。
    let (handle1, _sender1, sessions1, _rx1) =
        build_offline_runtime_for_test(&fx, &remote, &self_id, true, 1).await;
    *remote.inner.active_bridge.write() = Some(handle1.peer_bridge.clone());
    *remote.inner.runtime.lock().await = Some(handle1);

    let peer_old = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let peer_new = "01ARZ3NDEKTSV4RRFFQ69G5FAC";
    let seed_peer = |peer_id: &str, grant_id: &str| {
        remote.inner.peer.registry.upsert_hello(
            peer_id,
            &PeerHelloV2 {
                device_name: peer_id.into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            1,
        );
        remote.inner.peer.grant_origins.lock().insert(
            (peer_id.into(), grant_id.into()),
            crate::peer_tauri::bridge::TrackedRemoteGrantOrigin {
                grant_id: grant_id.into(),
                device_id: peer_id.into(),
                pane_id: "tab-1".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                origin: RemoteGrantOrigin::Desktop {
                    conversation_id: "conv-1".into(),
                },
                queue_on_grant: false,
                created_at: std::time::Instant::now(),
                expires_at: std::time::Instant::now() + crate::peer_tauri::bridge::ORIGIN_TTL,
            },
        );
    };
    seed_peer(peer_old, "g-old");

    // 2. 持住 sessions1 锁让 stop_and_clear_sync 后台任务在 finish_stop_handle 阻塞，
    //    然后立即发起 rapid re-login（enable_inner）：新登录必须串行等待旧 teardown 完成且不被误清。
    let sessions_guard1 = sessions1.lock().await;
    remote.stop_and_clear_sync(fx.app.handle());
    assert!(remote.inner.peer.registry.list().is_empty());
    assert!(remote.inner.peer.grant_origins.lock().is_empty());
    assert_eq!(
        remote.inner.in_flight_teardowns.load(Ordering::SeqCst),
        1,
        "旧 teardown 仍在途"
    );

    let app_for_relogin = fx.app.handle().clone();
    let inner_for_relogin = remote.inner.clone();
    let entered = Arc::new(tokio::sync::Notify::new());
    let entered_tx = entered.clone();
    let relogin = tokio::spawn(async move {
        entered_tx.notify_one();
        enable_inner(
            &app_for_relogin,
            &inner_for_relogin,
            EnableOverrides {
                ticket_source: Some(fake_ticket_source("ws://127.0.0.1:9/ws")),
                clients: Some(scripted_clients(vec![])),
                peer_sender: Some(Arc::new(FakePeerSender::default())),
                ..Default::default()
            },
        )
        .await
    });
    entered.notified().await;
    tokio::task::yield_now().await;
    assert!(
        !relogin.is_finished(),
        "新登录的 runtime 安装必须串行等待在途旧 teardown 排空"
    );

    drop(sessions_guard1);
    relogin.await.unwrap().expect("rapid re-login 必须成功");
    assert!(remote.inner.runtime.lock().await.is_some());
    assert!(remote.inner.active_bridge.read().is_some());

    // 3. 验证即使在旧 teardown 仍阻塞时新 runtime 与 PeerShared 已存在，旧 teardown 收尾也绝不误删新态。
    let sessions2 = with_runtime(&remote.inner, |h| h.sessions.clone())
        .await
        .unwrap();
    let sessions_guard2 = sessions2.lock().await;
    remote.stop_and_clear_sync(fx.app.handle());
    assert_eq!(remote.inner.in_flight_teardowns.load(Ordering::SeqCst), 1);

    let new_epoch = remote.inner.runtime_epoch.fetch_add(1, Ordering::SeqCst) + 1;
    let (handle3, _sender3, _sessions3, rx3) =
        build_offline_runtime_for_test(&fx, &remote, &self_id, true, new_epoch).await;
    *remote.inner.active_bridge.write() = Some(handle3.peer_bridge.clone());
    *remote.inner.runtime.lock().await = Some(handle3);
    seed_peer(peer_new, "g-new");

    drop(sessions_guard2);
    wait_until("等待旧 teardown 结束", || {
        remote.inner.in_flight_teardowns.load(Ordering::SeqCst) == 0
    })
    .await;

    assert!(!*rx3.borrow(), "旧 teardown 绝不得停止新 runtime");
    assert!(
        with_runtime(&remote.inner, |h| h.shutdown_rx.same_channel(&rx3))
            .await
            .unwrap_or(false),
        "新 runtime 必须完好保留"
    );
    assert!(remote.inner.active_bridge.read().is_some());
    assert!(
        remote
            .inner
            .peer
            .registry
            .get(peer_new)
            .is_some_and(|p| p.online),
        "新登录填充的 PeerShared.registry 必须完好保留"
    );
    assert!(
        remote
            .inner
            .peer
            .grant_origins
            .lock()
            .contains_key(peer_new, "g-new"),
        "新登录填充的 PeerShared.grant_origins 必须完好保留"
    );

    stop_inner(&remote.inner, fx.app.handle()).await;
}

/// 回归锁（#1a P0）：`wait_for_in_flight_teardowns` 必须在读取 `in_flight_teardowns` 前注册
/// `Notified` waiter，即使 `TeardownGuard::drop` 在检查与 await 窗口紧邻触发也绝不发生 lost-wakeup。
#[tokio::test(flavor = "current_thread")]
async fn wait_for_in_flight_teardowns_wakes_without_lost_wakeup_when_guard_drops_concurrently() {
    let inner = Arc::new(Inner::default());
    for iter in 0..200 {
        inner.in_flight_teardowns.store(1, Ordering::SeqCst);
        let guard = TeardownGuard {
            inner: inner.clone(),
        };
        let wait_inner = inner.clone();
        let waiter = tokio::spawn(async move {
            wait_for_in_flight_teardowns(&wait_inner).await;
        });
        let dropper = tokio::spawn(async move {
            if iter % 2 == 0 {
                tokio::task::yield_now().await;
            }
            drop(guard);
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            waiter.await.expect("waiter task join");
            dropper.await.expect("dropper task join");
        })
        .await
        .unwrap_or_else(|_| panic!("iter {iter}: wait_for_in_flight_teardowns lost wakeup"));
        assert_eq!(inner.in_flight_teardowns.load(Ordering::SeqCst), 0);
    }
}

/// 回归锁（#1b P0）：延迟到达的 `"auth:logged-out"` 事件若在唤醒时 `AuthState.snapshot`
/// 已被快速重登填回有效快照，不得把新 runtime 与 `PeerShared` 撕掉。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn stale_auth_logged_out_after_rapid_relogin_does_not_wipe_new_runtime_or_peer_shared() {
    use tauri::Emitter;

    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    let self_id = ensure_device_at(&device_path_for(&fx.home))
        .await
        .unwrap()
        .device_id;
    let peer_new = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    // 安装新登录后的离线运行时并填充 PeerShared，保持 AuthState.snapshot 为已登录付费态。
    let epoch = remote.inner.runtime_epoch.fetch_add(1, Ordering::SeqCst) + 1;
    let (handle, _sender, _sessions, rx) =
        build_offline_runtime_for_test(&fx, &remote, &self_id, true, epoch).await;
    *remote.inner.active_bridge.write() = Some(handle.peer_bridge.clone());
    *remote.inner.runtime.lock().await = Some(handle);
    remote.inner.peer.registry.upsert_hello(
        peer_new,
        &PeerHelloV2 {
            device_name: "New Peer".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );

    spawn_remote_auth_watch(fx.app.handle().clone());
    // 等 watcher 完成首轮 tick 并进入 select 等待，再模拟迟到的旧 auth:logged-out。
    tokio::time::timeout(Duration::from_secs(3), remote.wait_for_auth_watch_ticks(1))
        .await
        .expect("auth watch initial tick");
    let ticks_before = remote.auth_watch_tick_count();
    fx.app.emit("auth:logged-out", ()).unwrap();
    // 等 watcher 醒来消费 logout_kick 并走完一轮 tick。
    tokio::time::timeout(
        Duration::from_secs(3),
        remote.wait_for_auth_watch_ticks(ticks_before + 1),
    )
    .await
    .expect("auth watch tick after stale logged-out");

    assert!(
        !*rx.borrow(),
        "snapshot 已为 Some 时，迟到的 auth:logged-out 不得关闭新 runtime"
    );
    assert!(
        with_runtime(&remote.inner, |h| h.shutdown_rx.same_channel(&rx))
            .await
            .unwrap_or(false),
        "新 runtime 必须仍处于挂载状态"
    );
    assert!(remote.inner.active_bridge.read().is_some());
    assert!(
        remote
            .inner
            .peer
            .registry
            .get(peer_new)
            .is_some_and(|p| p.online),
        "新登录填充的 PeerShared 不得被陈旧 logged-out 清空"
    );

    // 正向对照：同一夹具下清空 AuthState.snapshot 后再发 auth:logged-out，
    // 验证 watcher 确实消费事件并执行完整停机清态（排除监听未就绪导致的假阴性）。
    *fx.app.state::<AuthState>().snapshot.write().await = None;
    let ticks_before_real_logout = remote.auth_watch_tick_count();
    fx.app.emit("auth:logged-out", ()).unwrap();
    tokio::time::timeout(
        Duration::from_secs(3),
        remote.wait_for_auth_watch_ticks(ticks_before_real_logout + 1),
    )
    .await
    .expect("auth watch tick after real logged-out");
    assert!(*rx.borrow(), "真实登出后旧 runtime shutdown_rx 必须置位");
    assert!(
        remote.inner.runtime.lock().await.is_none(),
        "真实登出后 runtime 必须被清空"
    );
    assert!(remote.inner.active_bridge.read().is_none());
    assert!(remote.inner.peer.registry.list().is_empty());

    stop_inner(&remote.inner, fx.app.handle()).await;
}

/// 回归锁（#2 P1）：同账号订阅过期时 `remote_auth_tick` 必须在 `rt.is_some()` 早退前检查
/// `require_paid_access("remote")`，立即停掉活跃中继、清理 `active_bridge` 与 `PeerShared`。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn remote_auth_tick_tears_down_running_relay_and_bridge_when_same_user_entitlement_expires() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    let device_path = device_path_for(&fx.home);
    let dev = update_device_at(&device_path, |d| d.spa_enabled = true)
        .await
        .unwrap();

    // 安装状态为 Online 的运行时（非 AuthFailed），此前会命中 rt.is_some() 早退绕过付费检查。
    let epoch = remote.inner.runtime_epoch.fetch_add(1, Ordering::SeqCst) + 1;
    let (mut handle, _sender, _sessions, rx) =
        build_offline_runtime_for_test(&fx, &remote, &dev.device_id, true, epoch).await;
    let (_status_tx, status_rx) = watch::channel(TransportStatus::Online);
    handle.status_rx = status_rx;
    *remote.inner.active_bridge.write() = Some(handle.peer_bridge.clone());
    *remote.inner.runtime.lock().await = Some(handle);
    remote.inner.peer.registry.upsert_hello(
        "01ARZ3NDEKTSV4RRFFQ69G5FAA",
        &PeerHelloV2 {
            device_name: "Peer".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );

    // 同一用户订阅变为 Expired（不换用户、不登出、不触发 remote_revoke）。
    let mut expired = paid_snapshot();
    expired.status = crate::auth_state::Status::Expired;
    expired.has_access = false;
    expired.subscription_expires_at = Some(chrono::Utc::now() - chrono::Duration::hours(1));
    *fx.app.state::<AuthState>().snapshot.write().await = Some(expired);

    remote_auth_tick(fx.app.handle(), EnableOverrides::default()).await;

    assert!(
        remote.inner.runtime.lock().await.is_none(),
        "订阅过期后 remote_auth_tick 必须立即停掉 Online 中的 runtime"
    );
    assert!(
        remote.inner.active_bridge.read().is_none(),
        "订阅过期后必须立即清空 active_bridge"
    );
    assert!(*rx.borrow(), "必须触发 shutdown 信号");
    assert!(
        remote.inner.peer.registry.list().is_empty(),
        "订阅过期停机后必须清空 PeerShared"
    );
}

// ─── PR #223 Round-2 #6 & #10：SPA 懒加载与独立代次取消 + dispatch_join 不阻塞 ───

struct PauseHook {
    armed: Arc<AtomicBool>,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl PauseHook {
    fn new() -> Self {
        Self {
            armed: Arc::new(AtomicBool::new(false)),
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        }
    }

    fn hook(&self) -> BeforeEnsureInboundReturnHook {
        let armed = self.armed.clone();
        let entered = self.entered.clone();
        let release = self.release.clone();
        Arc::new(move || {
            let armed = armed.clone();
            let entered = entered.clone();
            let release = release.clone();
            Box::pin(async move {
                if armed.load(Ordering::SeqCst) {
                    entered.notify_one();
                    release.notified().await;
                }
            })
        })
    }
}

struct CountingLlm {
    calls: Arc<AtomicUsize>,
    responses: StdMutex<VecDeque<Vec<StreamEvent>>>,
}

impl CountingLlm {
    fn scripted(calls: Arc<AtomicUsize>, responses: Vec<Vec<StreamEvent>>) -> ClientFactory {
        let client: Arc<dyn LLMClient> = Arc::new(Self {
            calls,
            responses: StdMutex::new(responses.into()),
        });
        Arc::new(move |_cfg: &TurnConfig| client.clone())
    }
}

#[async_trait]
impl LLMClient for CountingLlm {
    async fn stream_chat(
        &self,
        _request: ChatRequest,
        _abort: watch::Receiver<bool>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let events = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_default();
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

#[derive(Default)]
struct RecordingAgentControl {
    command_calls: StdMutex<Vec<(String, String, String)>>,
    answer_calls: StdMutex<Vec<(String, String)>>,
}

#[async_trait]
impl RemoteAgentControl for RecordingAgentControl {
    async fn agent_command(&self, tab_id: &str, text: &str, agent_id: &str) -> Result<(), String> {
        self.command_calls.lock().unwrap().push((
            tab_id.to_string(),
            text.to_string(),
            agent_id.to_string(),
        ));
        Ok(())
    }

    async fn agent_command_validated(
        &self,
        tab_id: &str,
        text: &str,
        agent_id: &str,
        _generation: Option<&str>,
        validate: AgentCommandValidator,
    ) -> Result<(), String> {
        validate()?;
        self.agent_command(tab_id, text, agent_id).await
    }

    async fn interaction_answer(&self, tab_id: &str, key: &str) -> Result<(), String> {
        self.answer_calls
            .lock()
            .unwrap()
            .push((tab_id.to_string(), key.to_string()));
        Ok(())
    }

    async fn interaction_answer_validated(
        &self,
        tab_id: &str,
        key: &str,
        validate: AgentCommandValidator,
    ) -> Result<(), String> {
        validate()?;
        self.interaction_answer(tab_id, key).await
    }
}

fn enable_peer_access_on_disk(home: &str) {
    use kaya_core::remote::peer_access::{save_peer_access, PeerAccessConfig};
    save_peer_access(
        &crate::peer_tauri::peer_access_dir_for(home),
        &PeerAccessConfig {
            enabled: true,
            ..Default::default()
        },
    )
    .expect("save peer access");
}

#[tokio::test(flavor = "current_thread")]
async fn spa_chat_send_paused_in_ensure_inbound_has_zero_side_effects_and_zero_frames_after_remote_disable(
) {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    enable_peer_access_on_disk(&fx.home);
    let remote = fx.app.state::<RemoteState>();
    let pause = PauseHook::new();
    let llm_calls = Arc::new(AtomicUsize::new(0));
    let clients = CountingLlm::scripted(
        llm_calls.clone(),
        vec![vec![text("m1", "不应发出"), finish("m1")]],
    );

    enable_inner(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source(relay.url())),
            clients: Some(clients),
            before_ensure_inbound_return_hook: Some(pause.hook()),
            ..Default::default()
        },
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    let (old_spa_rx, old_epoch, sessions, cached) = with_runtime(&remote.inner, |h| {
        (
            h.spa_shutdown.lock().subscribe(),
            h.spa_epoch.load(Ordering::Acquire),
            h.sessions.clone(),
            h.spa_cached.clone(),
        )
    })
    .await
    .expect("runtime alive");
    assert!(!*old_spa_rx.borrow());

    pause.armed.store(true, Ordering::SeqCst);
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "race-chat-1",
        "cmd": "chat_send",
        "args": { "conversation_id": "conv-race-1", "user_text": "hello after disable" }
    }));

    pause.entered.notified().await;

    remote_disable_inner(&remote, fx.app.handle())
        .await
        .expect("peers.enabled=true 时停用 SPA 成功且保留共享中继");

    let (spa_after_disable, epoch_after_disable) = with_runtime(&remote.inner, |h| {
        (
            h.spa_enabled.load(Ordering::Acquire),
            h.spa_epoch.load(Ordering::Acquire),
        )
    })
    .await
    .expect("peers.enabled=true 时共享中继必须继续存活");
    assert!(!spa_after_disable);
    assert!(epoch_after_disable > old_epoch);
    assert!(*old_spa_rx.borrow(), "旧代次 spa_rx 必须立即置 true");
    assert!(cached.lock().is_none(), "停用必须清空懒加载缓存");

    pause.release.notify_one();
    relay.expect_no_event(Duration::from_millis(250)).await;

    assert_eq!(
        llm_calls.load(Ordering::SeqCst),
        0,
        "ensure_inbound 恢复后不得触发 LLM 调用"
    );
    assert!(
        sessions.lock().await.get("remote:conv-race-1").is_none(),
        "ensure_inbound 恢复后不得写入会话映射"
    );
    assert!(
        fx.app
            .state::<LLMState>()
            .conversations
            .list_meta()
            .await
            .is_empty(),
        "ensure_inbound 恢复后不得创建对话记录"
    );

    stop_inner(&remote.inner, fx.app.handle()).await;
}

#[tokio::test(flavor = "current_thread")]
async fn spa_agent_command_and_ping_paused_in_ensure_inbound_have_zero_side_effects_and_zero_frames_after_remote_disable(
) {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    enable_peer_access_on_disk(&fx.home);
    let remote = fx.app.state::<RemoteState>();
    let pause = PauseHook::new();
    let control = Arc::new(RecordingAgentControl::default());

    enable_inner(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source(relay.url())),
            clients: Some(scripted_clients(vec![])),
            before_ensure_inbound_return_hook: Some(pause.hook()),
            agent_control: Some(control.clone()),
            ..Default::default()
        },
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    // 1. agent_command 在 ensure_inbound 暂停期间停用 SPA → 零写入、零下行帧
    pause.armed.store(true, Ordering::SeqCst);
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "race-agent-cmd",
        "cmd": "agent_command",
        "args": { "tab_id": "tab-1", "text": "/status", "agent_id": "claude-code" }
    }));
    pause.entered.notified().await;

    remote_disable_inner(&remote, fx.app.handle())
        .await
        .expect("disable SPA with peer alive");
    assert!(remote.inner.runtime.lock().await.is_some());

    pause.release.notify_one();
    relay.expect_no_event(Duration::from_millis(250)).await;
    assert!(
        control.command_calls.lock().unwrap().is_empty(),
        "停用后恢复不得调用 agent_command"
    );

    // 2. 在同一运行时重开 SPA 后测试 ping 在 ensure_inbound 暂停期间停用 → 零 ack/error
    pause.armed.store(false, Ordering::SeqCst);
    update_device_at(&device_path_for(&fx.home), |d| d.spa_enabled = true)
        .await
        .unwrap();
    remote.reconcile_relay_and_access(fx.app.handle()).await;
    assert!(
        with_runtime(&remote.inner, |h| h.spa_enabled.load(Ordering::Acquire))
            .await
            .unwrap_or(false)
    );

    pause.armed.store(true, Ordering::SeqCst);
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "race-ping-cmd",
        "cmd": "ping"
    }));
    pause.entered.notified().await;

    remote_disable_inner(&remote, fx.app.handle())
        .await
        .expect("second disable SPA with peer alive");
    assert!(remote.inner.runtime.lock().await.is_some());

    pause.release.notify_one();
    relay.expect_no_event(Duration::from_millis(250)).await;

    stop_inner(&remote.inner, fx.app.handle()).await;
}

#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn spa_ensure_inbound_error_after_remote_disable_emits_zero_downlink_error_frame() {
    #[derive(Default)]
    struct RecordingDownlink {
        frames: parking_lot::Mutex<Vec<serde_json::Value>>,
    }
    impl RemoteDownlink for RecordingDownlink {
        fn send_frame(&self, payload: serde_json::Value) {
            self.frames.lock().push(payload);
        }
    }

    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();

    // 1. 正向基线 + 直接 DynamicRemoteInbound 竞态锁（clients_override = None 且无登录/模型配置 → Err）
    {
        let fx = remote_fixture();
        *fx.app.state::<AuthState>().snapshot.write().await = None;
        let llm = fx.app.state::<LLMState>();
        let downlink = Arc::new(RecordingDownlink::default());
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let sessions_path = sessions_path_for(&fx.home);
        std::fs::create_dir_all(sessions_path.parent().unwrap()).unwrap();
        let event_queue = test_spa_queue();
        let pause = PauseHook::new();
        let spa_enabled = Arc::new(AtomicBool::new(true));
        let spa_epoch = Arc::new(AtomicU64::new(1));
        let spa_shutdown = Arc::new(FastMutex::new(watch::channel(false).0));
        let cached = Arc::new(FastMutex::new(None));
        let inbound = Arc::new(DynamicRemoteInbound {
            app: fx.app.handle().clone(),
            device_id: new_ulid(),
            device_path: device_path_for(&fx.home),
            fallback_device_name: "本机".into(),
            session_ticket: Arc::new(SessionRevocationTicket::always_live()),
            spa_enabled: spa_enabled.clone(),
            spa_epoch: spa_epoch.clone(),
            spa_shutdown: spa_shutdown.clone(),
            sessions: Arc::new(Mutex::new(SessionMap::load(sessions_path).await)),
            conversations: llm.conversations.clone(),
            dedup: Arc::new(Mutex::new(MsgIdDedup::new(64))),
            abort_flags: llm.abort_flags.clone(),
            generations: Arc::new(GenerationRegistry::new()),
            downlink_queue: event_queue,
            downlink_override: Some(downlink.clone()),
            pty_control: None,
            agent_control_override: None,
            snapshot_source: None,
            sessions_source: None,
            shutdown: shutdown_rx,
            clients_override: None,
            cached: cached.clone(),
            before_ensure_inbound_return_hook: Some(pause.hook()),
            before_byok_cache_hit_hook: None,
            before_first_request_hook: None,
            byok_pre_send_hook: None,
            key_store_factory: None,
            oauth_lookup: None,
        });

        let chat_frame = |id: &str| AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: None,
            from_client_id: Some("spa-cli".into()),
            payload: serde_json::json!({
                "kind": "cmd",
                "cmd_id": id,
                "cmd": "chat_send",
                "args": { "user_text": "hello" }
            }),
        };

        // 基线：未停用时 ensure_inbound 返回 Err 会正常发一条 DownPayload::Error
        inbound.dispatch(&chat_frame("base-err")).await;
        assert_eq!(downlink.frames.lock().len(), 1);
        assert_eq!(downlink.frames.lock()[0]["kind"], "error");
        assert_eq!(downlink.frames.lock()[0]["cmd_id"], "base-err");
        downlink.frames.lock().clear();

        // 竞态：ensure_inbound 返回 Err 前暂停 → 停用 SPA → 恢复 → 零 DownPayload::Error
        pause.armed.store(true, Ordering::SeqCst);
        let inbound_task = inbound.clone();
        let join = tokio::spawn(async move {
            inbound_task.dispatch(&chat_frame("direct-race-err")).await;
        });
        pause.entered.notified().await;
        revoke_spa_components(&spa_epoch, &spa_enabled, &spa_shutdown, &cached, None);
        pause.release.notify_one();
        join.await.unwrap();
        assert!(
            downlink.frames.lock().is_empty(),
            "SPA 停用后 ensure_inbound 返回 Err 不得下发 Error 帧: {:?}",
            *downlink.frames.lock()
        );
    }

    // 2. 全链路 MockRelay + peers.enabled=true + remote_disable_inner 竞态
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    enable_peer_access_on_disk(&fx.home);
    let remote = fx.app.state::<RemoteState>();
    let pause = PauseHook::new();

    enable_inner(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source(relay.url())),
            clients: None,
            before_ensure_inbound_return_hook: Some(pause.hook()),
            ..Default::default()
        },
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    // 令 ensure_inbound_inner 在无模型库环境下走真实 resolve_remote_chat_config -> None -> Err 分支
    *fx.app.state::<AuthState>().snapshot.write().await = None;
    pause.armed.store(true, Ordering::SeqCst);
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "relay-race-err",
        "cmd": "chat_send",
        "args": { "user_text": "hello" }
    }));
    pause.entered.notified().await;

    // 恢复付费快照以保持 peers.enabled=true 的共享中继在 remote_disable_inner 期间继续存活
    *fx.app.state::<AuthState>().snapshot.write().await = Some(paid_snapshot());
    remote_disable_inner(&remote, fx.app.handle())
        .await
        .expect("disable SPA with peer alive");
    assert!(
        remote.inner.runtime.lock().await.is_some(),
        "peers.enabled=true 时共享中继应继续存活"
    );

    pause.release.notify_one();
    relay.expect_no_event(Duration::from_millis(250)).await;

    stop_inner(&remote.inner, fx.app.handle()).await;
}

#[tokio::test(flavor = "current_thread")]
async fn spa_reenable_starts_fresh_generation_while_old_spa_rx_stays_cancelled() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    enable_peer_access_on_disk(&fx.home);
    let remote = fx.app.state::<RemoteState>();
    let pause = PauseHook::new();
    let llm_calls = Arc::new(AtomicUsize::new(0));
    let clients = CountingLlm::scripted(
        llm_calls.clone(),
        vec![vec![text("m-gen2", "二代恢复"), finish("m-gen2")]],
    );
    let control = Arc::new(RecordingAgentControl::default());

    enable_inner(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source(relay.url())),
            clients: Some(clients),
            before_ensure_inbound_return_hook: Some(pause.hook()),
            agent_control: Some(control.clone()),
            ..Default::default()
        },
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    let (gen1_rx, gen1_epoch) = with_runtime(&remote.inner, |h| {
        (
            h.spa_shutdown.lock().subscribe(),
            h.spa_epoch.load(Ordering::Acquire),
        )
    })
    .await
    .unwrap();
    assert!(!*gen1_rx.borrow());

    // 第 1 代命令在 ensure_inbound 暂停 → disable SPA
    pause.armed.store(true, Ordering::SeqCst);
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "gen1-cmd",
        "cmd": "agent_command",
        "args": { "tab_id": "tab-1", "text": "/old", "agent_id": "claude-code" }
    }));
    pause.entered.notified().await;

    remote_disable_inner(&remote, fx.app.handle())
        .await
        .expect("disable SPA with peer alive");
    assert!(*gen1_rx.borrow(), "停用后第 1 代 spa_rx 必须置 true");

    // 不重建共享中继，直接在现存运行时上 re-enable SPA
    pause.armed.store(false, Ordering::SeqCst);
    update_device_at(&device_path_for(&fx.home), |d| d.spa_enabled = true)
        .await
        .unwrap();
    remote.reconcile_relay_and_access(fx.app.handle()).await;

    let (gen2_rx, gen2_epoch, spa_enabled_now) = with_runtime(&remote.inner, |h| {
        (
            h.spa_shutdown.lock().subscribe(),
            h.spa_epoch.load(Ordering::Acquire),
            h.spa_enabled.load(Ordering::Acquire),
        )
    })
    .await
    .expect("复用同一运行时重开 SPA");
    assert!(spa_enabled_now);
    assert!(gen2_epoch > gen1_epoch);
    assert!(!*gen2_rx.borrow(), "新代次 spa_rx 初值必须为 false");
    assert!(
        *gen1_rx.borrow(),
        "旧代次 spa_rx 在 re-enable 后必须永久保持 true，绝不反悔"
    );

    // 释放第 1 代被暂停的 ensure_inbound：仍不得执行、不得发帧
    pause.release.notify_one();

    // 第 2 代新命令（ping / agent_command / chat_send）正常执行
    relay.send_app(serde_json::json!({
        "kind": "cmd", "cmd_id": "gen2-ping", "cmd": "ping"
    }));
    let ack_ping = relay
        .wait_event(
            |e| matches!(e, MockEvent::App(_, f) if f.payload["kind"] == "ack" && f.payload["cmd_id"] == "gen2-ping"),
        )
        .await;
    let MockEvent::App(_, f_ping) = ack_ping else {
        unreachable!()
    };
    assert_eq!(f_ping.payload["cmd_id"], "gen2-ping");

    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "gen2-cmd",
        "cmd": "agent_command",
        "args": { "tab_id": "tab-1", "text": "/new", "agent_id": "claude-code" }
    }));
    relay
        .wait_event(
            |e| matches!(e, MockEvent::App(_, f) if f.payload["kind"] == "ack" && f.payload["cmd_id"] == "gen2-cmd"),
        )
        .await;

    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "gen2-chat",
        "cmd": "chat_send",
        "args": { "conversation_id": "conv-gen2", "user_text": "hi gen2" }
    }));
    relay
        .wait_event(
            |e| matches!(e, MockEvent::App(_, f) if f.payload["kind"] == "ack" && f.payload["cmd_id"] == "gen2-chat"),
        )
        .await;
    relay
        .wait_event(
            |e| matches!(e, MockEvent::App(_, f) if f.payload["kind"] == "event" && f.payload["event"]["kind"] == "chat_finished"),
        )
        .await;

    assert_eq!(
        control.command_calls.lock().unwrap().as_slice(),
        &[(
            "tab-1".to_string(),
            "/new".to_string(),
            "claude-code".to_string()
        )],
        "仅第 2 代 agent_command 允许执行，第 1 代绝不得执行"
    );
    assert_eq!(llm_calls.load(Ordering::SeqCst), 1);
    assert!(
        *gen1_rx.borrow(),
        "第 2 代执行后旧代次 spa_rx 仍必须保持 true"
    );

    stop_inner(&remote.inner, fx.app.handle()).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn watcher_agent_control_agent_command_validated_runs_validator_inside_write_domain_before_writing(
) {
    let history = kaya_core::pty::new_terminal_history_store();
    let writers = kaya_core::pty::TerminalWriterStore::new();
    let pane =
        spawn_fake_agent_pane_for_answer("kimi-code", &writers, &history, b"kimi> ready\r\n");

    let spa_enabled = Arc::new(AtomicBool::new(true));
    let spa_epoch = Arc::new(AtomicU64::new(1));
    let spa_shutdown = Arc::new(FastMutex::new(watch::channel(false).0));
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let control = Arc::new(WatcherAgentControl {
        history,
        writers,
        spa_enabled,
        spa_epoch,
        spa_shutdown,
        shutdown: shutdown_rx,
        session_ticket: Arc::new(SessionRevocationTicket::always_live()),
        bound_generation: None,
        before_write_fence_lock_hook: None,
    });

    let allow = Arc::new(AtomicBool::new(true));
    let calls = Arc::new(AtomicUsize::new(0));
    let allow_v = allow.clone();
    let calls_v = calls.clone();
    let validate: AgentCommandValidator = Arc::new(move || {
        calls_v.fetch_add(1, Ordering::SeqCst);
        if !allow_v.load(Ordering::SeqCst) {
            return Err("spa_disabled_in_domain".into());
        }
        Ok(())
    });

    // 先占住写域，让 agent_command_validated 通过写域前初检并在 acquire_until 处等待
    let domain_guard = pane.domain.acquire().expect("acquire write domain");
    let control_task = control.clone();
    let validate_task = validate.clone();
    let tab_id_task = pane.tab_id.clone();
    let join = tokio::spawn(async move {
        control_task
            .agent_command_validated(&tab_id_task, "/help", "kimi-code", None, validate_task)
            .await
    });

    wait_until("agent_command_validated 完成写域前校验", || {
        calls.load(Ordering::SeqCst) >= 2
    })
    .await;

    // 在持有写域期间撤回放行，随后释放写域，写域内复验（第 3 次）必须拦截且零写入
    allow.store(false, Ordering::SeqCst);
    drop(domain_guard);

    let err = join
        .await
        .expect("task join")
        .expect_err("写域内复验失败必须拒绝写入");
    assert_eq!(err, "spa_disabled_in_domain");
    assert!(
        calls.load(Ordering::SeqCst) >= 3,
        "写域及 writer 锁内必须再次执行 validator 复验，calls={}",
        calls.load(Ordering::SeqCst)
    );
    assert!(
        pane.written.lock().unwrap().is_empty(),
        "写域内被拒后不得写入任何 PTY 字节"
    );

    // 正向基线：同一夹具重新放行后正常写入命令正文与回车
    allow.store(true, Ordering::SeqCst);
    control
        .agent_command_validated(&pane.tab_id, "/help", "kimi-code", None, validate)
        .await
        .expect("放行后应成功写入命令");
    assert_eq!(pane.written.lock().unwrap().as_slice(), b"/help\r");
}

#[tokio::test(flavor = "current_thread")]
async fn dispatch_join_does_not_stall_peer_frames_while_spa_ensure_inbound_is_paused() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    enable_peer_access_on_disk(&fx.home);
    let remote = fx.app.state::<RemoteState>();
    let pause = PauseHook::new();

    enable_inner(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source(relay.url())),
            clients: Some(scripted_clients(vec![])),
            before_ensure_inbound_return_hook: Some(pause.hook()),
            ..Default::default()
        },
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    pause.armed.store(true, Ordering::SeqCst);
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "slow-spa-cmd",
        "cmd": "ping"
    }));
    pause.entered.notified().await;

    // SPA 懒加载挂起期间，dispatch_join 仍须立即处理同通道上的 peer Hello 帧
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    relay.send_app_from_device(
        encode_peer_envelope(&PeerEnvelopeV2::new(
            "stream-peer-b",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "对端 B".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .unwrap(),
        peer_b,
    );
    wait_until("SPA ensure_inbound 挂起期间 peer 帧不阻塞", || {
        remote
            .peer_shared()
            .registry
            .get(peer_b)
            .is_some_and(|p| p.online)
    })
    .await;

    remote_disable_inner(&remote, fx.app.handle())
        .await
        .expect("disable SPA");
    pause.release.notify_one();
    stop_inner(&remote.inner, fx.app.handle()).await;
}

#[tokio::test(flavor = "current_thread")]
async fn spa_dispatch_worker_does_not_execute_queued_epoch1_frame_under_reenabled_epoch3() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    enable_peer_access_on_disk(&fx.home);
    let remote = fx.app.state::<RemoteState>();
    let pause = PauseHook::new();
    let control = Arc::new(RecordingAgentControl::default());

    enable_inner(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source(relay.url())),
            clients: Some(scripted_clients(vec![])),
            before_ensure_inbound_return_hook: Some(pause.hook()),
            agent_control: Some(control.clone()),
            ..Default::default()
        },
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    let gen1_epoch = with_runtime(&remote.inner, |h| h.spa_epoch.load(Ordering::Acquire))
        .await
        .unwrap();

    // 1. 第 1 代命令进入 SpaDispatchWorker(epoch=1) 并在 ensure_inbound 暂停
    pause.armed.store(true, Ordering::SeqCst);
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "gen1-slow-ping",
        "cmd": "ping"
    }));
    pause.entered.notified().await;

    // 2. 在 epoch=1 worker 仍被暂停时排队第 2 条 epoch=1 SPA 命令，
    //    随后在同一流发送 Peer Hello 并等待 peer 上线作为 FIFO 栅栏，证明第 2 条帧已入 worker 队列
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "gen1-queued-cmd",
        "cmd": "agent_command",
        "args": { "tab_id": "tab-1", "text": "/gen1-queued", "agent_id": "claude-code" }
    }));
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAC";
    relay.send_app_from_device(
        encode_peer_envelope(&PeerEnvelopeV2::new(
            "stream-peer-b",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "对端 B".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .unwrap(),
        peer_b,
    );
    wait_until(
        "Peer Hello 完成处理证明 queued SPA 帧已入 worker 队列",
        || {
            remote
                .peer_shared()
                .registry
                .get(peer_b)
                .is_some_and(|p| p.online)
        },
    )
    .await;

    // 3. 在释放暂停的第 1 条帧之前完成 rapid disable -> re-enable，使服务端切到 epoch 3
    pause.armed.store(false, Ordering::SeqCst);
    remote_disable_inner(&remote, fx.app.handle())
        .await
        .expect("disable SPA with peer alive");
    update_device_at(&device_path_for(&fx.home), |d| d.spa_enabled = true)
        .await
        .unwrap();
    remote.reconcile_relay_and_access(fx.app.handle()).await;

    let gen3_epoch = with_runtime(&remote.inner, |h| h.spa_epoch.load(Ordering::Acquire))
        .await
        .unwrap();
    assert!(gen3_epoch > gen1_epoch + 1);

    // 4. 释放第 1 代暂停的 Frame 1：worker(epoch=1) 退出后排队在其中的 Frame 2 绝不能借 epoch=3 执行
    pause.release.notify_one();

    // 5. 发送第 3 代新命令与 ping，验证仅第 3 代正常执行且无第 1 代命令执行/出站回复
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "gen3-cmd",
        "cmd": "agent_command",
        "args": { "tab_id": "tab-1", "text": "/gen3-cmd", "agent_id": "claude-code" }
    }));
    let first_spa_evt = relay
        .wait_event(|e| {
            matches!(
                e,
                MockEvent::App(_, f)
                    if matches!(f.payload["kind"].as_str(), Some("ack" | "error"))
            )
        })
        .await;
    match first_spa_evt {
        MockEvent::App(_, frame) => {
            assert_eq!(frame.payload["kind"], "ack");
            assert_eq!(
                frame.payload["cmd_id"], "gen3-cmd",
                "第 1 代帧不得发出任何 ack/error"
            );
        }
        other => panic!("unexpected event: {other:?}"),
    }

    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "gen3-ping",
        "cmd": "ping"
    }));
    let next_spa_evt = relay
        .wait_event(|e| {
            matches!(
                e,
                MockEvent::App(_, f)
                    if matches!(f.payload["kind"].as_str(), Some("ack" | "error"))
            )
        })
        .await;
    match next_spa_evt {
        MockEvent::App(_, frame) => {
            assert_eq!(frame.payload["kind"], "ack");
            assert_eq!(frame.payload["cmd_id"], "gen3-ping");
        }
        other => panic!("unexpected event: {other:?}"),
    }

    stop_inner(&remote.inner, fx.app.handle()).await;
    assert_eq!(
        control.command_calls.lock().unwrap().as_slice(),
        &[(
            "tab-1".to_string(),
            "/gen3-cmd".to_string(),
            "claude-code".to_string()
        )],
        "epoch=1 队列残留帧绝不能在 re-enable 后的 epoch=3 下执行"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn watcher_agent_control_interaction_answer_validated_rejects_cancelled_or_inactive_spa() {
    let history = kaya_core::pty::new_terminal_history_store();
    let writers = kaya_core::pty::TerminalWriterStore::new();

    let spa_enabled = Arc::new(AtomicBool::new(true));
    let spa_epoch = Arc::new(AtomicU64::new(1));
    let (spa_tx, _spa_rx) = watch::channel(false);
    let spa_shutdown = Arc::new(FastMutex::new(spa_tx));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let control = WatcherAgentControl {
        history,
        writers,
        spa_enabled: spa_enabled.clone(),
        spa_epoch,
        spa_shutdown: spa_shutdown.clone(),
        shutdown: shutdown_rx,
        session_ticket: Arc::new(SessionRevocationTicket::always_live()),
        bound_generation: None,
        before_write_fence_lock_hook: None,
    };

    // 1. validator 拒绝时直接透传错误
    let reject_validate: AgentCommandValidator = Arc::new(|| Err("validator_rejected".into()));
    let err = control
        .interaction_answer_validated("tab-missing", "1", reject_validate)
        .await
        .expect_err("validator 失败必须拒绝");
    assert_eq!(err, "validator_rejected");

    // 2. validator 放行但 SPA 停用/取消时必须在查找 pane 之前短路失败
    let ok_validate: AgentCommandValidator = Arc::new(|| Ok(()));
    let baseline_missing_err = control
        .interaction_answer_validated("tab-missing", "1", ok_validate.clone())
        .await
        .expect_err("无 pane 应报错");

    spa_enabled.store(false, Ordering::SeqCst);
    let err_disabled = control
        .interaction_answer_validated("tab-missing", "1", ok_validate.clone())
        .await
        .expect_err("spa_enabled=false 必须拒绝");
    assert_ne!(err_disabled, baseline_missing_err);
    spa_enabled.store(true, Ordering::SeqCst);

    let _ = spa_shutdown.lock().send(true);
    let err_spa_shutdown = control
        .interaction_answer_validated("tab-missing", "1", ok_validate.clone())
        .await
        .expect_err("spa_shutdown=true 必须拒绝");
    assert_eq!(err_spa_shutdown, err_disabled);
    *spa_shutdown.lock() = watch::channel(false).0;

    let _ = shutdown_tx.send(true);
    let err_shutdown = control
        .interaction_answer_validated("tab-missing", "1", ok_validate)
        .await
        .expect_err("shutdown=true 必须拒绝");
    assert_eq!(err_shutdown, err_disabled);
}

#[cfg(unix)]
struct FakeAnswerChildGuard(Box<dyn portable_pty::Child + Send + Sync>);

#[cfg(unix)]
impl Drop for FakeAnswerChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
struct FakeAnswerPtyRecorder {
    writer: Box<dyn std::io::Write + Send>,
    written: Arc<StdMutex<Vec<u8>>>,
    on_first_write: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[cfg(unix)]
impl std::io::Write for FakeAnswerPtyRecorder {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(hook) = self.on_first_write.take() {
            hook();
        }
        let n = self.writer.write(buf)?;
        self.written.lock().unwrap().extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

#[cfg(unix)]
struct LiveAnswerAgentPane {
    _child: FakeAnswerChildGuard,
    _master: Box<dyn portable_pty::MasterPty + Send>,
    _dir: tempfile::TempDir,
    tab_id: String,
    pid: u32,
    domain: Arc<kaya_core::pty::pane_writer::PaneWriteDomain>,
    written: Arc<StdMutex<Vec<u8>>>,
}

#[cfg(unix)]
fn spawn_fake_agent_pane_for_answer(
    agent_id: &str,
    writers: &kaya_core::pty::TerminalWriterStore,
    history: &kaya_core::pty::history::TerminalHistoryStore,
    screen_seed: &[u8],
) -> LiveAnswerAgentPane {
    spawn_fake_agent_pane_for_answer_with_write_hook(agent_id, writers, history, screen_seed, None)
}

#[cfg(unix)]
fn spawn_fake_agent_pane_for_answer_with_write_hook(
    agent_id: &str,
    writers: &kaya_core::pty::TerminalWriterStore,
    history: &kaya_core::pty::history::TerminalHistoryStore,
    screen_seed: &[u8],
    on_first_write: Option<Arc<dyn Fn() + Send + Sync>>,
) -> LiveAnswerAgentPane {
    use kaya_core::pty::history::TerminalHistoryEntry;
    use kaya_core::pty::writer_store::{dup_master_fd_for_shell, WriterEntry};

    let dir = tempfile::tempdir().unwrap();
    let exe_name = match agent_id {
        "claude-code" => "claude",
        "kimi-code" => "kimi",
        "codex" => "codex",
        other => other,
    };
    let bin = dir.path().join(exe_name);
    let src = dir.path().join("agent.c");
    std::fs::write(
        &src,
        r#"#include <stdio.h>
#include <string.h>
int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "--help") == 0) {
        puts("agent");
        return 0;
    }
    while (getchar() != EOF) { }
    return 0;
}"#,
    )
    .unwrap();
    let status = std::process::Command::new("cc")
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .status()
        .unwrap();
    assert!(status.success());

    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = portable_pty::CommandBuilder::new(bin.as_os_str());
    cmd.env_clear();
    cmd.cwd(dir.path());
    let child = FakeAnswerChildGuard(pair.slave.spawn_command(cmd).unwrap());
    let pid = child.0.process_id().unwrap();
    drop(pair.slave);

    let tab_id = format!("pane-{}", uuid::Uuid::new_v4().simple());
    let alive = Arc::new(AtomicBool::new(true));
    let written = Arc::new(StdMutex::new(Vec::new()));
    let fd = dup_master_fd_for_shell(pair.master.as_ref(), Some(pid)).unwrap();
    let catalog = kaya_core::agents::catalog::load_catalog();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let matched = matches!(
            kaya_core::agents::running::foreground_agent_outcome(&fd, &catalog),
            kaya_core::agents::running::DetectOutcome::Agent(ref a) if a.agent_id == agent_id
        );
        if matched && kaya_core::agents::instance::input_instance_for_fd(&fd, &catalog).is_some() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for fake agent pane {agent_id} (pid={pid}) to become foreground"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let domain = kaya_core::pty::PaneWriteDomain::new();
    let rec = FakeAnswerPtyRecorder {
        writer: pair.master.take_writer().unwrap(),
        written: written.clone(),
        on_first_write,
    };
    writers.insert(
        tab_id.clone(),
        WriterEntry {
            writer: Arc::new(parking_lot::Mutex::new(Box::new(rec))),
            alive: alive.clone(),
            fg_fd: fd,
            domain: domain.clone(),
        },
    );
    let mut entry = TerminalHistoryEntry::new(alive);
    entry.set_size(24, 80);
    entry.feed(screen_seed);
    history
        .lock()
        .unwrap()
        .insert(tab_id.clone(), Arc::new(StdMutex::new(entry)));

    LiveAnswerAgentPane {
        _child: child,
        _master: pair.master,
        _dir: dir,
        tab_id,
        pid,
        domain,
        written,
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn watcher_agent_control_interaction_answer_validated_runs_validator_inside_write_domain_before_writing(
) {
    let history = kaya_core::pty::new_terminal_history_store();
    let writers = kaya_core::pty::TerminalWriterStore::new();
    let pane = spawn_fake_agent_pane_for_answer(
        "kimi-code",
        &writers,
        &history,
        "  ▶ Run this command?\r\n   ▶ 1. Approve once\r\n     2. Reject\r\n".as_bytes(),
    );

    let spa_enabled = Arc::new(AtomicBool::new(true));
    let spa_epoch = Arc::new(AtomicU64::new(1));
    let spa_shutdown = Arc::new(FastMutex::new(watch::channel(false).0));
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let control = Arc::new(WatcherAgentControl {
        history,
        writers,
        spa_enabled,
        spa_epoch,
        spa_shutdown,
        shutdown: shutdown_rx,
        session_ticket: Arc::new(SessionRevocationTicket::always_live()),
        bound_generation: None,
        before_write_fence_lock_hook: None,
    });

    let allow = Arc::new(AtomicBool::new(true));
    let calls = Arc::new(AtomicUsize::new(0));
    let allow_v = allow.clone();
    let calls_v = calls.clone();
    let validate: AgentCommandValidator = Arc::new(move || {
        calls_v.fetch_add(1, Ordering::SeqCst);
        if !allow_v.load(Ordering::SeqCst) {
            return Err("spa_disabled_in_domain".into());
        }
        Ok(())
    });

    // 先占住写域，让 interaction_answer_validated 在获取写域前等待
    let domain_guard = pane.domain.acquire().expect("acquire write domain");
    let control_task = control.clone();
    let validate_task = validate.clone();
    let tab_id_task = pane.tab_id.clone();
    let join = tokio::spawn(async move {
        control_task
            .interaction_answer_validated(&tab_id_task, "1", validate_task)
            .await
    });

    wait_until("interaction_answer_validated 完成写域前校验", || {
        calls.load(Ordering::SeqCst) >= 2
    })
    .await;

    // 在持有写域期间撤回放行，随后释放写域，写域内复验（第 3 次）必须拦截且零写入
    allow.store(false, Ordering::SeqCst);
    drop(domain_guard);

    let err = join
        .await
        .expect("task join")
        .expect_err("写域内复验失败必须拒绝写入");
    assert_eq!(err, "spa_disabled_in_domain");
    assert!(
        calls.load(Ordering::SeqCst) >= 3,
        "写域及 writer 锁内必须再次执行 validator 复验，calls={}",
        calls.load(Ordering::SeqCst)
    );
    assert!(
        pane.written.lock().unwrap().is_empty(),
        "写域内被拒后不得写入任何 PTY 字节"
    );

    // 正向基线：重新放行后正常写入菜单选项字节 "1"
    allow.store(true, Ordering::SeqCst);
    control
        .interaction_answer_validated(&pane.tab_id, "1", validate)
        .await
        .expect("放行后应成功写入菜单答案");
    assert_eq!(pane.written.lock().unwrap().as_slice(), b"1");
}

// ─── PR #223 Round-3 回归测试（#5, #6, #7, #11）───────────────────────────

#[derive(Default)]
struct RecordingDownlink {
    frames: parking_lot::Mutex<Vec<serde_json::Value>>,
}

impl RemoteDownlink for RecordingDownlink {
    fn send_frame(&self, payload: serde_json::Value) {
        self.frames.lock().push(payload);
    }
}

struct SharedFakeKeyStore {
    store_path: PathBuf,
    map: Arc<StdMutex<HashMap<String, String>>>,
}

impl crate::model_library::KeyStore for SharedFakeKeyStore {
    fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        self.map
            .lock()
            .unwrap()
            .insert(key.to_string(), value.to_string());
        Ok(())
    }

    fn delete(&mut self, key: &str) -> Result<(), String> {
        self.map.lock().unwrap().remove(key);
        Ok(())
    }

    fn get(&self, key: &str) -> Result<Option<String>, String> {
        Ok(self.map.lock().unwrap().get(key).cloned())
    }

    fn get_for_provider(
        &self,
        provider: &crate::model_library::ModelProvider,
    ) -> Result<Option<String>, String> {
        crate::model_library::read_credential_for_current_provider(
            &self.store_path,
            provider,
            || self.get(&crate::model_library::api_key_name(&provider.id)),
        )
    }
}

struct AuthRuntimeForgetGuard(String);

impl Drop for AuthRuntimeForgetGuard {
    fn drop(&mut self) {
        crate::provider_auth::auth_runtime().forget(&self.0);
    }
}

/// Finding #5: DynamicRemoteInbound 必须把 `spa_shutdown` 互斥锁注入 `RemoteInbound::with_shutdown_gate`，
/// 使 `revoke_spa_components` 与 `grant_respond`（`tui_control` 与 `agent_config_edit`）严格原子互斥。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_remote_inbound_grant_respond_shutdown_gate_atomic_for_tui_and_config_edit() {
    use kaya_core::llm::{config_edit_grants, control_grants};
    use kaya_core::pty::writer_store;

    let make_dynamic =
        |fx: &RemoteFixture, downlink: Arc<RecordingDownlink>, pause: Option<&PauseHook>| {
            let llm = fx.app.state::<LLMState>();
            let (_shutdown_tx, shutdown_rx) = watch::channel(false);
            let sessions_path = sessions_path_for(&fx.home);
            std::fs::create_dir_all(sessions_path.parent().unwrap()).unwrap();
            let event_queue = test_spa_queue();
            let spa_enabled = Arc::new(AtomicBool::new(true));
            let spa_epoch = Arc::new(AtomicU64::new(1));
            let spa_shutdown = Arc::new(FastMutex::new(watch::channel(false).0));
            let cached = Arc::new(FastMutex::new(None));
            let sessions = Arc::new(Mutex::new(futures::executor::block_on(SessionMap::load(
                sessions_path,
            ))));
            let inbound = Arc::new(DynamicRemoteInbound {
                app: fx.app.handle().clone(),
                device_id: new_ulid(),
                device_path: device_path_for(&fx.home),
                fallback_device_name: "本机".into(),
                session_ticket: Arc::new(SessionRevocationTicket::always_live()),
                spa_enabled: spa_enabled.clone(),
                spa_epoch: spa_epoch.clone(),
                spa_shutdown: spa_shutdown.clone(),
                sessions,
                conversations: llm.conversations.clone(),
                dedup: Arc::new(Mutex::new(MsgIdDedup::new(64))),
                abort_flags: llm.abort_flags.clone(),
                generations: Arc::new(GenerationRegistry::new()),
                downlink_queue: event_queue,
                downlink_override: Some(downlink),
                pty_control: None,
                agent_control_override: None,
                snapshot_source: None,
                sessions_source: None,
                shutdown: shutdown_rx,
                clients_override: Some(scripted_clients(vec![])),
                cached: cached.clone(),
                before_ensure_inbound_return_hook: pause.map(PauseHook::hook),
                before_byok_cache_hit_hook: None,
                before_first_request_hook: None,
                byok_pre_send_hook: None,
                key_store_factory: None,
                oauth_lookup: None,
            });
            (inbound, spa_enabled, spa_epoch, spa_shutdown, cached)
        };

    let tui_frame = |cmd_id: &str| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: None,
        from_client_id: Some("spa-1".into()),
        payload: serde_json::json!({
            "kind": "cmd",
            "cmd_id": cmd_id,
            "cmd": "grant_respond",
            "args": {
                "grant": "tui_control",
                "allow": true,
                "tab_id": "tab-f5",
                "pid": 8152,
                "agent_id": "kimi-code",
                "conversation_id": "conv-f5"
            }
        }),
    };

    let edit_frame = |cmd_id: &str| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: None,
        from_client_id: Some("spa-1".into()),
        payload: serde_json::json!({
            "kind": "cmd",
            "cmd_id": cmd_id,
            "cmd": "grant_respond",
            "args": {
                "grant": "agent_config_edit",
                "allow": true,
                "conversation_id": "conv-f5",
                "agent_id": "claude-code",
                "keys": ["model"]
            }
        }),
    };

    // 1. 竞态：持住 spa_shutdown 锁时放行 grant_respond(tui_control)，在锁内执行 revoke 语义后释放。
    //    由于 RemoteInbound 已接线 with_shutdown_gate(spa_shutdown)，commit_if_not_shutdown 阻塞于该锁；
    //    revoke 获胜后零授权写入、不清 pending、零 ack。
    {
        let fx = remote_fixture();
        let llm = fx.app.state::<LLMState>();
        assert!(writer_store::mark_grant_request_pending(
            &llm.terminal_writers,
            "tab-f5",
            "kimi-code",
            8152,
        ));
        let downlink = Arc::new(RecordingDownlink::default());
        let pause = PauseHook::new();
        let (dynamic, spa_enabled, spa_epoch, spa_shutdown, cached) =
            make_dynamic(&fx, downlink.clone(), Some(&pause));

        pause.armed.store(true, Ordering::SeqCst);
        let dyn_task = dynamic.clone();
        let frame = tui_frame("tui-race");
        let join = tokio::spawn(async move {
            dyn_task.dispatch(&frame).await;
        });
        pause.entered.notified().await;

        {
            let (locked_tx, locked_rx) = tokio::sync::oneshot::channel::<()>();
            let (unlock_tx, unlock_rx) = std::sync::mpsc::channel::<()>();
            let gate_thread = std::thread::spawn({
                let spa_shutdown = spa_shutdown.clone();
                let spa_epoch = spa_epoch.clone();
                let spa_enabled = spa_enabled.clone();
                let cached = cached.clone();
                move || {
                    let shutdown_tx = spa_shutdown.lock();
                    let _ = locked_tx.send(());
                    unlock_rx.recv().unwrap();
                    spa_epoch.fetch_add(1, Ordering::SeqCst);
                    spa_enabled.store(false, Ordering::SeqCst);
                    let _ = shutdown_tx.send(true);
                    *cached.lock() = None;
                }
            });
            locked_rx.await.unwrap();
            pause.release.notify_one();
            // 给 worker 线程推进到 commit_if_not_shutdown -> gate.lock() 阻塞的机会；
            // 真断言位于释放锁与 join 完成后的状态校验（不依赖 sleep 作为唯一负向证明）。
            tokio::task::yield_now().await;
            assert!(
                !join.is_finished(),
                "持住 spa_shutdown 时 grant commit 必须阻塞等待门锁"
            );
            assert!(
                !control_grants::is_granted(&llm.control_grants, "tab-f5", "kimi-code", 8152),
                "持锁期间不得提前写入授权"
            );
            unlock_tx.send(()).unwrap();
            gate_thread.join().unwrap();
        }
        join.await.unwrap();

        assert!(
            !control_grants::is_granted(&llm.control_grants, "tab-f5", "kimi-code", 8152),
            "shutdown 赢下原子闸门后不得写入 control_grants"
        );
        assert!(
            !writer_store::mark_grant_request_pending(
                &llm.terminal_writers,
                "tab-f5",
                "kimi-code",
                8152,
            ),
            "shutdown 赢下原子闸门后不得清除 terminal_writers pending"
        );
        assert!(
            downlink.frames.lock().is_empty(),
            "shutdown 赢下原子闸门后不得发送 ack/error: {:?}",
            *downlink.frames.lock()
        );
    }

    // 2. 同夹具正向基线（tui_control）：持锁后不撤销即释放，授权与 pending 清理正常完成并回 ack。
    {
        let fx = remote_fixture();
        let llm = fx.app.state::<LLMState>();
        assert!(writer_store::mark_grant_request_pending(
            &llm.terminal_writers,
            "tab-f5",
            "kimi-code",
            8152,
        ));
        let downlink = Arc::new(RecordingDownlink::default());
        let pause = PauseHook::new();
        let (dynamic, _spa_enabled, _spa_epoch, spa_shutdown, _cached) =
            make_dynamic(&fx, downlink.clone(), Some(&pause));

        pause.armed.store(true, Ordering::SeqCst);
        let dyn_task = dynamic.clone();
        let frame = tui_frame("tui-ok");
        let join = tokio::spawn(async move {
            dyn_task.dispatch(&frame).await;
        });
        pause.entered.notified().await;
        {
            let (locked_tx, locked_rx) = tokio::sync::oneshot::channel::<()>();
            let (unlock_tx, unlock_rx) = std::sync::mpsc::channel::<()>();
            let gate_thread = std::thread::spawn({
                let spa_shutdown = spa_shutdown.clone();
                move || {
                    let _guard = spa_shutdown.lock();
                    let _ = locked_tx.send(());
                    unlock_rx.recv().unwrap();
                }
            });
            locked_rx.await.unwrap();
            pause.release.notify_one();
            tokio::task::yield_now().await;
            assert!(!join.is_finished());
            unlock_tx.send(()).unwrap();
            gate_thread.join().unwrap();
        }
        join.await.unwrap();

        assert!(control_grants::is_granted(
            &llm.control_grants,
            "tab-f5",
            "kimi-code",
            8152
        ));
        assert!(
            writer_store::mark_grant_request_pending(
                &llm.terminal_writers,
                "tab-f5",
                "kimi-code",
                8152,
            ),
            "未撤销时应已清除 pending（重新登记返回 true）"
        );
        let frames = downlink.frames.lock();
        assert!(frames
            .iter()
            .any(|f| f["kind"] == "ack" && f["cmd_id"] == "tui-ok"));
    }

    // 3. 竞态 + 正向基线（agent_config_edit）：经 revoke_spa_components 与直接 DynamicRemoteInbound 验证。
    {
        let fx = remote_fixture();
        let llm = fx.app.state::<LLMState>();
        assert!(config_edit_grants::mark_edit_request_pending(
            &llm.config_edit_grants,
            "conv-f5",
            "claude-code",
        ));
        let downlink = Arc::new(RecordingDownlink::default());
        let pause = PauseHook::new();
        let (dynamic, spa_enabled, spa_epoch, spa_shutdown, cached) =
            make_dynamic(&fx, downlink.clone(), Some(&pause));

        pause.armed.store(true, Ordering::SeqCst);
        let dyn_task = dynamic.clone();
        let frame = edit_frame("edit-race");
        let join = tokio::spawn(async move {
            dyn_task.dispatch(&frame).await;
        });
        pause.entered.notified().await;
        revoke_spa_components(&spa_epoch, &spa_enabled, &spa_shutdown, &cached, None);
        pause.release.notify_one();
        join.await.unwrap();

        assert!(!config_edit_grants::is_granted(
            &llm.config_edit_grants,
            "conv-f5",
            "claude-code",
        ));
        assert!(!config_edit_grants::mark_edit_request_pending(
            &llm.config_edit_grants,
            "conv-f5",
            "claude-code",
        ));
        assert!(downlink.frames.lock().is_empty());

        // 同夹具正向基线（re-enable 后允许提交）
        enable_spa_components(&spa_epoch, &spa_enabled, &spa_shutdown, &cached);
        pause.armed.store(false, Ordering::SeqCst);
        dynamic.dispatch(&edit_frame("edit-ok")).await;
        assert!(config_edit_grants::covers(
            &llm.config_edit_grants,
            "conv-f5",
            "claude-code",
            &["model".to_string()],
        ));
        assert!(config_edit_grants::mark_edit_request_pending(
            &llm.config_edit_grants,
            "conv-f5",
            "claude-code",
        ));
        assert!(downlink
            .frames
            .lock()
            .iter()
            .any(|f| f["kind"] == "ack" && f["cmd_id"] == "edit-ok"));
    }
}

/// Finding #6: `build_turn_sink` 返回可撤销的代次票据；在 `peers.enabled == true` 下执行
/// `remote_disable`（保留共享 Relay）后，旧桌面 `RemoteEventSink` 立即停止向 Relay 发射事件，
/// 且 `remote_enable` 开出第 2 代后第 1 代旧 sink 仍永久失活、仅第 2 代新 sink 正常交付。
#[tokio::test(flavor = "current_thread")]
async fn build_turn_sink_revoked_on_remote_disable_with_peer_alive_and_stays_revoked_on_reenable() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    enable_peer_access_on_disk(&fx.home);
    let remote = fx.app.state::<RemoteState>();

    enable_inner(
        fx.app.handle(),
        &remote.inner,
        enable_overrides(&relay, scripted_clients(vec![])),
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    // 1. 正向基线：第 1 代 build_turn_sink 正常将桌面 LlmEvent 送到 Relay
    let sink_gen1 = remote
        .build_turn_sink("conv-f6")
        .await
        .expect("SPA 启用时必须构造出 sink");
    assert_eq!(sink_gen1.generation(), 1);
    sink_gen1.emit(delta("conv-f6", "gen1-before-disable"));
    let ev1 = relay
        .wait_event(|e| matches!(e, MockEvent::App(_, f) if f.payload["kind"] == "event"))
        .await;
    let MockEvent::App(_, frame1) = ev1 else {
        unreachable!()
    };
    assert_eq!(frame1.payload["generation"], 1);
    assert_eq!(frame1.payload["event"]["delta"], "gen1-before-disable");

    // 2. peers.enabled=true 时执行 remote_disable：共享 Relay 存活，但第 1 代桌面 sink 必须立即撤销
    remote_disable_inner(&remote, fx.app.handle())
        .await
        .expect("disable SPA while peer stays alive");
    assert!(
        remote.inner.runtime.lock().await.is_some(),
        "peers.enabled=true 时共享 Relay 必须继续运行"
    );
    assert!(
        remote.build_turn_sink("conv-f6").await.is_none(),
        "停用后不得再构造桌面 turn sink"
    );

    sink_gen1.emit(delta("conv-f6", "gen1-after-disable"));
    sink_gen1.emit(finished("conv-f6"));

    // 用 Peer Hello 作为同条共享 Relay 信道上的活跃屏障（证明 Relay 仍畅通），并确认无 SPA event 发出
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAD";
    relay.send_app_from_device(
        encode_peer_envelope(&PeerEnvelopeV2::new(
            "stream-f6",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "对端 F6".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .unwrap(),
        peer_b,
    );
    wait_until("共享 Relay 上 peer Hello 正常处理", || {
        remote
            .peer_shared()
            .registry
            .get(peer_b)
            .is_some_and(|p| p.online)
    })
    .await;
    let first_reply = relay
        .wait_event(|e| {
            matches!(
                e,
                MockEvent::App(_, f) if matches!(f.payload["kind"].as_str(), Some("event" | "peer"))
            )
        })
        .await;
    let MockEvent::App(_, peer_reply_frame) = first_reply else {
        unreachable!()
    };
    assert_eq!(
        peer_reply_frame.payload["kind"], "peer",
        "disable 后旧 sink 不得发出 event 帧，唯一出站应为 peer 握手回包"
    );
    relay.expect_no_event(Duration::from_millis(120)).await;

    // 3. 重新启用 SPA 进入第 2 代：旧第 1 代 sink 仍永久撤销（零帧出站），第 2 代新 sink 正常交付
    update_device_at(&device_path_for(&fx.home), |d| d.spa_enabled = true)
        .await
        .unwrap();
    remote.reconcile_relay_and_access(fx.app.handle()).await;

    sink_gen1.emit(delta("conv-f6", "gen1-must-stay-dead"));

    let sink_gen2 = remote
        .build_turn_sink("conv-f6")
        .await
        .expect("第 2 代 SPA 启用后应能构造新 sink");
    assert_eq!(sink_gen2.generation(), 2);
    sink_gen2.emit(delta("conv-f6", "gen2-live"));

    let next_ev = relay
        .wait_event(|e| matches!(e, MockEvent::App(_, f) if f.payload["kind"] == "event"))
        .await;
    let MockEvent::App(_, frame2) = next_ev else {
        unreachable!()
    };
    assert_eq!(frame2.payload["generation"], 2);
    assert_eq!(
        frame2.payload["event"]["delta"], "gen2-live",
        "第 1 代旧 sink 绝不能在第 2 代重开后复活发帧"
    );

    stop_inner(&remote.inner, fx.app.handle()).await;
}

/// Finding #6 / #13b: `RemoteTurnMultiplexSink` 与 `QueueDownlink` 在 `spa_enabled == false` 时
/// 立即阻断所有尾随增量与下行帧，且按 SPA 代次构造的旧代次 sink 在切代重开后永久失效，
/// 绝不能借用或弹空新代次的 `active` 代次栈。
#[test]
fn remote_turn_multiplex_sink_and_queue_downlink_block_frames_when_spa_disabled() {
    use kaya_core::remote::protocol::AckPayload;

    let queue = test_spa_queue();
    let generations = Arc::new(GenerationRegistry::new());
    let spa_enabled = Arc::new(AtomicBool::new(true));
    let spa_epoch = Arc::new(AtomicU64::new(1));
    let (spa_tx_1, spa_rx_1) = watch::channel(false);
    let spa_shutdown = Arc::new(FastMutex::new(spa_tx_1));
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let ticket = Arc::new(SessionRevocationTicket::always_live());

    let multiplex_gen1 = RemoteTurnMultiplexSink::new(
        queue.clone(),
        generations.clone(),
        1,
        spa_rx_1.clone(),
        spa_enabled.clone(),
        spa_epoch.clone(),
        shutdown_rx.clone(),
        ticket.clone(),
    );
    let downlink_gen1 = QueueDownlink::for_generation(
        queue.clone(),
        1,
        spa_rx_1,
        spa_enabled.clone(),
        spa_epoch.clone(),
        shutdown_rx.clone(),
        ticket.clone(),
    );
    let downlink_dyn = QueueDownlink::dynamic(
        queue.clone(),
        spa_enabled.clone(),
        spa_epoch.clone(),
        spa_shutdown.clone(),
        shutdown_rx.clone(),
        ticket.clone(),
    );

    // 1. 正向基线
    multiplex_gen1.emit(committed("c-m", "hi"));
    multiplex_gen1.emit(delta("c-m", "d1"));
    downlink_gen1.send_payload(&DownPayload::Ack(AckPayload {
        cmd_id: "ack-1".into(),
    }));
    downlink_dyn.send_payload(&DownPayload::Ack(AckPayload {
        cmd_id: "ack-dyn-1".into(),
    }));
    let f1 = queue.try_pop().unwrap();
    assert_eq!(f1.spa_epoch, 1);
    assert_eq!(f1.frame.payload["generation"], 1);
    assert_eq!(
        queue.try_pop().unwrap().frame.payload["event"]["delta"],
        "d1"
    );
    assert_eq!(queue.try_pop().unwrap().frame.payload["cmd_id"], "ack-1");
    assert_eq!(
        queue.try_pop().unwrap().frame.payload["cmd_id"],
        "ack-dyn-1"
    );

    // 2. 停用 SPA（epoch 1 -> 2）：尾随 delta / finish 与 downlink 全部零入队
    let cached_dummy = Arc::new(FastMutex::new(None));
    revoke_spa_components(
        &spa_epoch,
        &spa_enabled,
        &spa_shutdown,
        &cached_dummy,
        Some(&queue),
    );
    multiplex_gen1.emit(delta("c-m", "trailing-blocked"));
    multiplex_gen1.emit(finished("c-m"));
    downlink_gen1.send_payload(&DownPayload::Ack(AckPayload {
        cmd_id: "ack-blocked".into(),
    }));
    downlink_dyn.send_payload(&DownPayload::Ack(AckPayload {
        cmd_id: "ack-dyn-blocked".into(),
    }));
    assert!(queue.try_pop().is_none(), "SPA 停用期间不得入队任何帧");

    // 3. 重新启用新代次（epoch 2 -> 3）并构造新代次 RemoteTurnMultiplexSink：
    //    - 新代次开启 turn-2（共享 GenerationRegistry -> gen=2）；
    //    - 旧 epoch-1 sink 与 downlink 永久失效，发 delta / finished / ack 零入队且绝不能弹空 epoch-3 队列；
    //    - epoch-3 的后续 delta 仍带 gen=2（证明 epoch-3 active 队列完好未被旧 sink 破坏）。
    enable_spa_components(&spa_epoch, &spa_enabled, &spa_shutdown, &cached_dummy);
    let epoch_3 = spa_epoch.load(Ordering::Acquire);
    assert_eq!(epoch_3, 3);
    let spa_rx_3 = spa_shutdown.lock().subscribe();
    let multiplex_gen3 = RemoteTurnMultiplexSink::new(
        queue.clone(),
        generations,
        epoch_3,
        spa_rx_3,
        spa_enabled,
        spa_epoch,
        shutdown_rx,
        ticket,
    );

    multiplex_gen3.emit(committed("c-m", "turn-2"));
    assert_eq!(queue.try_pop().unwrap().frame.payload["generation"], 2);

    // 旧 epoch-1 sink 试图借用或弹空 epoch-3 的 gen=2 队列：必须全部零副作用拦截
    multiplex_gen1.emit(delta("c-m", "stale-gen1-delta"));
    multiplex_gen1.emit(finished("c-m"));
    multiplex_gen1.emit(committed("c-m", "stale-gen1-committed"));
    downlink_gen1.send_payload(&DownPayload::Ack(AckPayload {
        cmd_id: "stale-gen1-ack".into(),
    }));
    assert!(
        queue.try_pop().is_none(),
        "旧 epoch-1 sink/downlink 在 epoch-3 重开后必须永久失效"
    );

    // epoch-3 队列未被旧 sink 破坏：后续 delta 与 finished 正常带 gen=2 和 spa_epoch=3
    multiplex_gen3.emit(delta("c-m", "fresh-d2"));
    multiplex_gen3.emit(finished("c-m"));
    let d2 = queue.try_pop().unwrap();
    assert_eq!(d2.spa_epoch, 3);
    assert_eq!(d2.frame.payload["generation"], 2);
    assert_eq!(d2.frame.payload["event"]["delta"], "fresh-d2");
    let fin2 = queue.try_pop().unwrap();
    assert_eq!(fin2.spa_epoch, 3);
    assert_eq!(fin2.frame.payload["generation"], 2);
    assert_eq!(fin2.frame.payload["event"]["kind"], "chat_finished");
    assert!(queue.try_pop().is_none());
}

/// Finding #7（BYOK/库配置 + wiremock 实测）: 同 `(provider_id, model)` 更新 `base_url`、
/// 轮换 API Key、或撤回凭据时，`DynamicRemoteInbound` 缓存必须失效重建或清空失败，绝不沿用旧客户端/凭据。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn dynamic_inbound_library_cache_invalidates_on_endpoint_rotation_and_revocation_byok_wiremock(
) {
    use crate::model_library::{ChatEndpointV2, ModelLibraryV2, ModelProvider, ProviderModel};

    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let home = HomeGuard::new();

    let server_a = MockServer::start().await;
    let server_b = MockServer::start().await;
    let sse_ok = "data: {\"id\":\"t\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"t\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer key-v1"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse_ok, "text/event-stream"))
        .mount(&server_a)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer key-v1"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse_ok, "text/event-stream"))
        .mount(&server_b)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer key-v2"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse_ok, "text/event-stream"))
        .mount(&server_b)
        .await;

    let fx = remote_fixture();
    let gateway = start_remote_gateway(&fx, &home).await;
    *fx.app.state::<AuthState>().snapshot.write().await = Some(logged_in_unpaid_snapshot());
    let store_path = crate::model_library::store_path().unwrap();
    std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
    let key_map = Arc::new(StdMutex::new(HashMap::<String, String>::new()));
    let provider_id = "p_00000011";
    key_map.lock().unwrap().insert(
        crate::model_library::api_key_name(provider_id),
        "key-v1".into(),
    );

    let write_provider = |base_url: String| {
        let model = serde_json::from_value::<ProviderModel>(serde_json::json!({
            "id": "gpt-test",
            "enabled": true
        }))
        .unwrap();
        let lib = ModelLibraryV2 {
            version: 2,
            providers: vec![ModelProvider {
                id: provider_id.into(),
                name: "Test Provider".into(),
                preset_id: None,
                chat: Some(ChatEndpointV2 {
                    base_url,
                    reasoning_model: None,
                    thinking: "auto".into(),
                    max_context_messages: None,
                    enabled: true,
                }),
                anthropic: None,
                openai: None,
                auth_kind: None,
                legacy_entry_id: None,
                models: vec![model],
                models_fetched_at: None,
                models_fetch_error: None,
                extra_headers: Default::default(),
            }],
        };
        std::fs::write(&store_path, serde_json::to_string(&lib).unwrap()).unwrap();
    };
    write_provider(format!("{}/v1", server_a.uri()));

    let llm = fx.app.state::<LLMState>();
    let downlink = Arc::new(RecordingDownlink::default());
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let sessions_path = sessions_path_for(&fx.home);
    std::fs::create_dir_all(sessions_path.parent().unwrap()).unwrap();
    let event_queue = test_spa_queue();
    let spa_enabled = Arc::new(AtomicBool::new(true));
    let spa_epoch = Arc::new(AtomicU64::new(1));
    let spa_shutdown = Arc::new(FastMutex::new(watch::channel(false).0));
    let cached = Arc::new(FastMutex::new(None));
    let key_map_factory = key_map.clone();
    let store_for_factory = store_path.clone();
    let inbound = DynamicRemoteInbound {
        app: fx.app.handle().clone(),
        device_id: new_ulid(),
        device_path: device_path_for(&fx.home),
        fallback_device_name: "本机".into(),
        session_ticket: Arc::new(SessionRevocationTicket::always_live()),
        spa_enabled: spa_enabled.clone(),
        spa_epoch: spa_epoch.clone(),
        spa_shutdown: spa_shutdown.clone(),
        sessions: Arc::new(Mutex::new(SessionMap::load(sessions_path).await)),
        conversations: llm.conversations.clone(),
        dedup: Arc::new(Mutex::new(MsgIdDedup::new(64))),
        abort_flags: llm.abort_flags.clone(),
        generations: Arc::new(GenerationRegistry::new()),
        downlink_queue: event_queue.clone(),
        downlink_override: Some(downlink.clone()),
        pty_control: None,
        agent_control_override: None,
        snapshot_source: None,
        sessions_source: None,
        shutdown: shutdown_rx,
        clients_override: None,
        cached: cached.clone(),
        before_ensure_inbound_return_hook: None,
        before_byok_cache_hit_hook: None,
        before_first_request_hook: None,
        byok_pre_send_hook: None,
        key_store_factory: Some(Arc::new(move || {
            Box::new(SharedFakeKeyStore {
                store_path: store_for_factory.clone(),
                map: key_map_factory.clone(),
            })
        })),
        oauth_lookup: Some(Arc::new(|_, _, _| Ok(None))),
    };

    let chat_frame = |cmd_id: &str, conv: &str| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: None,
        from_client_id: Some("spa-1".into()),
        payload: serde_json::json!({
            "kind": "cmd",
            "cmd_id": cmd_id,
            "cmd": "chat_send",
            "args": { "conversation_id": conv, "user_text": "hello" }
        }),
    };

    async fn wait_turn_finished(queue: &SpaDownlinkQueue) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let item = queue.recv_for_test().await;
                if item.frame.payload["kind"] == "event"
                    && item.frame.payload["event"]["kind"] == "chat_finished"
                {
                    assert_eq!(item.frame.payload["event"]["finish_reason"], "stop");
                    return;
                }
            }
        })
        .await
        .expect("timed out waiting for chat_finished");
    }

    // 1. 首次请求打到 server_a（Bearer key-v1）
    inbound.dispatch(&chat_frame("c1", "conv-7a")).await;
    wait_turn_finished(&event_queue).await;
    assert_eq!(server_a.received_requests().await.unwrap().len(), 1);
    assert_eq!(server_b.received_requests().await.unwrap().len(), 0);

    // 2. 更新 base_url 到 server_b（同一 provider_id + model）→ 必须失效缓存并打到 server_b
    write_provider(format!("{}/v1", server_b.uri()));
    inbound.dispatch(&chat_frame("c2", "conv-7b")).await;
    wait_turn_finished(&event_queue).await;
    assert_eq!(server_a.received_requests().await.unwrap().len(), 1);
    let reqs_b1 = server_b.received_requests().await.unwrap();
    assert_eq!(reqs_b1.len(), 1);
    assert_eq!(
        reqs_b1[0].headers.get("authorization").unwrap(),
        "Bearer key-v1"
    );

    // 3. 轮换 API Key（key-v1 -> key-v2）→ 必须失效缓存并带新 key 请求 server_b
    key_map.lock().unwrap().insert(
        crate::model_library::api_key_name(provider_id),
        "key-v2".into(),
    );
    inbound.dispatch(&chat_frame("c3", "conv-7c")).await;
    wait_turn_finished(&event_queue).await;
    let reqs_b2 = server_b.received_requests().await.unwrap();
    assert_eq!(reqs_b2.len(), 2);
    assert_eq!(
        reqs_b2[1].headers.get("authorization").unwrap(),
        "Bearer key-v2"
    );

    // 4. 撤回 API Key → 缓存必须清空且拒绝后续请求，server_b 不得再收到请求
    key_map
        .lock()
        .unwrap()
        .remove(&crate::model_library::api_key_name(provider_id));
    downlink.frames.lock().clear();
    inbound.dispatch(&chat_frame("c4", "conv-7d")).await;
    assert!(cached.lock().is_none(), "凭据撤回后必须清空缓存");
    {
        let frames = downlink.frames.lock();
        assert!(frames
            .iter()
            .any(|f| f["kind"] == "error" && f["cmd_id"] == "c4"));
    }
    assert_eq!(server_b.received_requests().await.unwrap().len(), 2);
    gateway.stop_live_listener_for_test().await;
}

/// Finding #7（OAuth LibraryProvider 指纹 + 缓存清空）: 覆盖 `ChatCfgFingerprint::Library` 对
/// `base_url`、`extra_headers`、OAuth token 轮换/撤销、以及 `build_turn_deps` 失败清空缓存的检测，
/// 并验证指纹字段绝不含原始 secret/token。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn dynamic_inbound_oauth_library_provider_fingerprint_detects_url_headers_rotation_and_revocation(
) {
    use crate::model_library::{ChatEndpointV2, ModelLibraryV2, ModelProvider, ProviderModel};
    use kaya_core::gateway::pipeline::Protocol;
    use kaya_core::gateway::state::{CatalogEntry, EntryRoute, RouteAuth, RouteSnapshot};
    use kaya_core::net::proxy::{AppProxyConfig, ResolvedProxyConfig};
    use kaya_core::oauth::OAuthTokenBundle;

    let proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let home = HomeGuard::new();
    // 模型库保留真实的 OAuth 白名单域。录制代理封住外发并核对没有请求。
    let outbound =
        crate::test_support::spawn_recording_http_proxy_with_status("{}".into(), 502).await;
    proxy.install(
        ResolvedProxyConfig::new(
            AppProxyConfig {
                enabled: true,
                host: outbound.addr.ip().to_string(),
                port: outbound.addr.port(),
                ..Default::default()
            },
            None,
        )
        .unwrap(),
    );

    let provider_id = "p_0a1b2c3d";
    let _forget_guard = AuthRuntimeForgetGuard(provider_id.into());
    let runtime = crate::provider_auth::auth_runtime();
    runtime.forget(provider_id);

    let fx = remote_fixture();
    let gateway = start_remote_gateway(&fx, &home).await;
    *fx.app.state::<AuthState>().snapshot.write().await = Some(logged_in_unpaid_snapshot());
    let store_path = crate::model_library::store_path().unwrap();
    std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();

    let write_oauth_provider = |base_url: &str, headers: &[(&str, &str)]| {
        let model = serde_json::from_value::<ProviderModel>(serde_json::json!({
            "id": "kimi-for-coding",
            "enabled": true
        }))
        .unwrap();
        let mut extra_headers = std::collections::BTreeMap::new();
        for (k, v) in headers {
            extra_headers.insert((*k).to_string(), (*v).to_string());
        }
        let lib = ModelLibraryV2 {
            version: 2,
            providers: vec![ModelProvider {
                id: provider_id.into(),
                name: "Kimi OAuth".into(),
                preset_id: Some("kimi-code-plan-cn".into()),
                chat: Some(ChatEndpointV2 {
                    base_url: base_url.into(),
                    reasoning_model: None,
                    thinking: "auto".into(),
                    max_context_messages: None,
                    enabled: true,
                }),
                anthropic: None,
                openai: None,
                auth_kind: Some("oauth".into()),
                legacy_entry_id: None,
                models: vec![model],
                models_fetched_at: None,
                models_fetch_error: None,
                extra_headers,
            }],
        };
        std::fs::write(&store_path, serde_json::to_string(&lib).unwrap()).unwrap();
    };

    let now = crate::provider_auth::system_now_epoch_secs();
    let bundle_v1 = OAuthTokenBundle {
        access_token: "oauth-access-secret-1".into(),
        refresh_token: "oauth-refresh-secret-1".into(),
        expires_at: now + 3600,
        account_id: Some("acct-1".into()),
        device_id: "dev-1".into(),
    };
    let oauth_kc_store = Arc::new(StdMutex::new(Some(bundle_v1.clone())));
    let oauth_kc_for_lookup = oauth_kc_store.clone();
    // 只从临时模型库与内存 keychain 发布目录，保留各次端点、头和凭据变更。
    let publish_oauth_route = || {
        let provider = crate::model_library::read_providers(&store_path)
            .unwrap()
            .pop()
            .unwrap();
        let model_id = provider.models[0].id.clone();
        let route_id = format!("{provider_id}:{model_id}");
        let route = EntryRoute {
            base_url: provider.chat.unwrap().base_url,
            model: model_id.clone(),
            api_key: Some(
                oauth_kc_store
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .access_token
                    .clone(),
            ),
            auth: RouteAuth::Bearer,
            oauth_bearer: true,
            oauth_preset_id: provider.preset_id,
            provider_id: provider_id.into(),
            protocol: Some(Protocol::OpenAiChat),
            route_id: route_id.clone(),
            alias: model_id.clone(),
            extra_headers: provider.extra_headers.into_iter().collect(),
            ..Default::default()
        };
        let mut snapshot = RouteSnapshot::default();
        snapshot.catalog.insert(
            route_id,
            CatalogEntry {
                provider_id: provider_id.into(),
                model_id: model_id.clone(),
                slug: Some(model_id),
                routes: [(Protocol::OpenAiChat, route)].into_iter().collect(),
                ..Default::default()
            },
        );
        gateway.core.swap_snapshot(snapshot);
    };
    runtime.store_bundle(provider_id, bundle_v1);
    write_oauth_provider("https://api.kimi.com/coding/v1", &[]);
    publish_oauth_route();

    let llm = fx.app.state::<LLMState>();
    let downlink = Arc::new(RecordingDownlink::default());
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let sessions_path = sessions_path_for(&fx.home);
    std::fs::create_dir_all(sessions_path.parent().unwrap()).unwrap();
    let event_queue = test_spa_queue();
    let spa_enabled = Arc::new(AtomicBool::new(true));
    let spa_epoch = Arc::new(AtomicU64::new(1));
    let (spa_tx, spa_rx) = watch::channel(false);
    let spa_shutdown = Arc::new(FastMutex::new(spa_tx));
    let cached = Arc::new(FastMutex::new(None));
    let key_map = Arc::new(StdMutex::new(HashMap::<String, String>::new()));
    let key_map_factory = key_map.clone();
    let store_for_factory = store_path.clone();
    let inbound = DynamicRemoteInbound {
        app: fx.app.handle().clone(),
        device_id: new_ulid(),
        device_path: device_path_for(&fx.home),
        fallback_device_name: "本机".into(),
        session_ticket: Arc::new(SessionRevocationTicket::always_live()),
        spa_enabled: spa_enabled.clone(),
        spa_epoch: spa_epoch.clone(),
        spa_shutdown: spa_shutdown.clone(),
        sessions: Arc::new(Mutex::new(SessionMap::load(sessions_path).await)),
        conversations: llm.conversations.clone(),
        dedup: Arc::new(Mutex::new(MsgIdDedup::new(64))),
        abort_flags: llm.abort_flags.clone(),
        generations: Arc::new(GenerationRegistry::new()),
        downlink_queue: event_queue,
        downlink_override: Some(downlink.clone()),
        pty_control: None,
        agent_control_override: None,
        snapshot_source: None,
        sessions_source: None,
        shutdown: shutdown_rx,
        clients_override: None,
        cached: cached.clone(),
        before_ensure_inbound_return_hook: None,
        before_byok_cache_hit_hook: None,
        before_first_request_hook: None,
        byok_pre_send_hook: None,
        key_store_factory: Some(Arc::new(move || {
            Box::new(SharedFakeKeyStore {
                store_path: store_for_factory.clone(),
                map: key_map_factory.clone(),
            })
        })),
        oauth_lookup: Some(Arc::new(move |_, _, _| {
            Ok(oauth_kc_for_lookup.lock().unwrap().clone())
        })),
    };

    // 1. 首次解析：写入 Library 指纹，且指纹内绝不含原始 token 或 header 值
    inbound
        .ensure_inbound(true, 1, &spa_rx)
        .await
        .expect("OAuth LibraryProvider 基线必须成功");
    let sig1 = cached.lock().as_ref().unwrap().sig.clone();
    match &sig1.chat {
        ChatCfgFingerprint::Library {
            provider_id: pid,
            model,
            base_url,
            auth_kind,
            config_hash,
            credential_hash,
            ..
        } => {
            assert_eq!(pid, provider_id);
            assert_eq!(model, "kimi-for-coding");
            assert_eq!(base_url, "https://api.kimi.com/coding/v1");
            assert_eq!(auth_kind, "oauth");
            assert!(!config_hash.is_empty());
            assert!(!credential_hash.contains("oauth-access-secret-1"));
            assert!(!credential_hash.contains("oauth-refresh-secret-1"));
        }
        _ => panic!("expected ChatCfgFingerprint::Library"),
    }

    // 2. 更新 base_url（仍在 kimi 白名单 host 下换路径）→ config_hash 与 base_url 变化，缓存重建
    write_oauth_provider("https://api.kimi.com/coding/v2", &[]);
    publish_oauth_route();
    inbound
        .ensure_inbound(true, 1, &spa_rx)
        .await
        .expect("更新 base_url 后应成功重建");
    let sig2 = cached.lock().as_ref().unwrap().sig.clone();
    assert!(sig2 != sig1, "base_url 变化必须打破缓存指纹");

    // 3. 修改 extra_headers → config_hash 变化，且不泄露 header 原文
    write_oauth_provider(
        "https://api.kimi.com/coding/v2",
        &[("X-Custom-Tenant", "tenant-secret-val")],
    );
    publish_oauth_route();
    inbound
        .ensure_inbound(true, 1, &spa_rx)
        .await
        .expect("更新 extra_headers 后应成功重建");
    let sig3 = cached.lock().as_ref().unwrap().sig.clone();
    assert!(sig3 != sig2, "extra_headers 变化必须打破缓存指纹");
    if let ChatCfgFingerprint::Library { config_hash, .. } = &sig3.chat {
        assert!(!config_hash.contains("tenant-secret-val"));
    }

    // 4. 轮换 OAuth token 包 → credential_hash 变化，缓存重建
    let bundle_v2 = OAuthTokenBundle {
        access_token: "oauth-access-secret-2".into(),
        refresh_token: "oauth-refresh-secret-2".into(),
        expires_at: now + 7200,
        account_id: Some("acct-1".into()),
        device_id: "dev-1".into(),
    };
    *oauth_kc_store.lock().unwrap() = Some(bundle_v2.clone());
    runtime.store_bundle(provider_id, bundle_v2.clone());
    publish_oauth_route();
    inbound
        .ensure_inbound(true, 1, &spa_rx)
        .await
        .expect("OAuth token 轮换后应成功重建");
    let sig4 = cached.lock().as_ref().unwrap().sig.clone();
    assert!(sig4 != sig3, "OAuth 凭据轮换必须打破缓存指纹");

    // 4b. 跨进程删除 Keychain（本进程 cached_bundle 仍温热）→ 必须立即 fail-closed 清空缓存（#11）
    *oauth_kc_store.lock().unwrap() = None;
    inbound
        .dispatch(&AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: None,
            from_client_id: Some("spa-1".into()),
            payload: serde_json::json!({
                "kind": "cmd",
                "cmd_id": "oauth-kc-deleted",
                "cmd": "chat_send",
                "args": { "conversation_id": "conv-oauth-kc-deleted", "user_text": "hi" }
            }),
        })
        .await;
    assert!(
        cached.lock().is_none(),
        "跨进程删除 Keychain 后即使内存缓存温热也必须清空缓存"
    );
    assert!(downlink
        .frames
        .lock()
        .iter()
        .any(|f| f["kind"] == "error" && f["cmd_id"] == "oauth-kc-deleted"));

    // 恢复 Keychain 以便继续测本进程 begin_revocation 路径
    *oauth_kc_store.lock().unwrap() = Some(bundle_v2);
    inbound
        .ensure_inbound(true, 1, &spa_rx)
        .await
        .expect("恢复 Keychain 后应重新建好缓存");

    // 5. 撤销 OAuth 凭据 → 缓存必须被清空且后续 chat_send 失败
    *oauth_kc_store.lock().unwrap() = None;
    runtime.begin_revocation(provider_id);
    inbound
        .dispatch(&AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: None,
            from_client_id: Some("spa-1".into()),
            payload: serde_json::json!({
                "kind": "cmd",
                "cmd_id": "oauth-revoked",
                "cmd": "chat_send",
                "args": { "conversation_id": "conv-oauth-revoked", "user_text": "hi" }
            }),
        })
        .await;
    assert!(cached.lock().is_none(), "OAuth 撤销后必须清空缓存");
    assert!(downlink
        .frames
        .lock()
        .iter()
        .any(|f| f["kind"] == "error" && f["cmd_id"] == "oauth-revoked"));

    // 6. 直接验证 resolve_library_fingerprint 对 api_key 与本地无密钥(keyless)分支的处理
    let local_model = serde_json::from_value::<ProviderModel>(serde_json::json!({
        "id": "llama3",
        "enabled": true
    }))
    .unwrap();
    let local_lib = ModelLibraryV2 {
        version: 2,
        providers: vec![ModelProvider {
            id: provider_id.into(),
            name: "Local Ollama".into(),
            preset_id: None,
            chat: Some(ChatEndpointV2 {
                base_url: "http://127.0.0.1:11434/v1".into(),
                reasoning_model: None,
                thinking: "auto".into(),
                max_context_messages: None,
                enabled: true,
            }),
            anthropic: None,
            openai: None,
            auth_kind: None,
            legacy_entry_id: None,
            models: vec![local_model],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: Default::default(),
        }],
    };
    std::fs::write(&store_path, serde_json::to_string(&local_lib).unwrap()).unwrap();
    let fake_keys = SharedFakeKeyStore {
        store_path: store_path.clone(),
        map: key_map.clone(),
    };
    let keyless_fp = resolve_library_fingerprint(
        &store_path,
        crate::auth_region::Region::Cn,
        false,
        provider_id,
        "llama3",
        &fake_keys,
        &|_, _, _| Ok(None),
    )
    .expect("本地端点允许 keyless 指纹");
    key_map.lock().unwrap().insert(
        crate::model_library::api_key_name(provider_id),
        "local-key-1".into(),
    );
    let keyed_fp = resolve_library_fingerprint(
        &store_path,
        crate::auth_region::Region::Cn,
        false,
        provider_id,
        "llama3",
        &fake_keys,
        &|_, _, _| Ok(None),
    )
    .expect("带 key 本地端点指纹");
    assert!(keyless_fp != keyed_fp);
    gateway.stop_live_listener_for_test().await;
    assert_eq!(outbound.hits(), 0, "指纹解析与已撤权的请求都不得外发");
}

/// Finding #11: SPA 入站分发队列饱和时必须立即对合法 SPA 请求回发关联 `cmd_id` 的
/// `RemoteErrorCode::Busy` 错误帧，非法来源静默丢弃；释放阻塞后队列与后续新命令恢复成功。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn spa_dispatch_queue_saturation_emits_correlated_busy_and_recovers_after_drain() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();

    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    enable_peer_access_on_disk(&fx.home);
    let remote = fx.app.state::<RemoteState>();
    let pause = PauseHook::new();

    enable_inner(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source(relay.url())),
            clients: Some(scripted_clients(vec![])),
            before_ensure_inbound_return_hook: Some(pause.hook()),
            spa_dispatch_queue_cap: Some(1),
            ..Default::default()
        },
    )
    .await
    .expect("enable with queue cap 1");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    // 1. 阻塞第 1 条在途命令于 ensure_inbound
    pause.armed.store(true, Ordering::SeqCst);
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "cmd-in-flight",
        "cmd": "ping"
    }));
    pause.entered.notified().await;

    // 2. 填满容量为 1 的队列，再用 Peer Hello 作同通道 FIFO 栅栏证明 cmd-queued 已落入队列
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "cmd-queued",
        "cmd": "ping"
    }));
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAE";
    relay.send_app_from_device(
        encode_peer_envelope(&PeerEnvelopeV2::new(
            "stream-f11",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "对端 F11".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .unwrap(),
        peer_b,
    );
    wait_until("Peer Hello 完成处理证明队列已满 1/1", || {
        remote
            .peer_shared()
            .registry
            .get(peer_b)
            .is_some_and(|p| p.online)
    })
    .await;

    // 3. 先发一条非法来源（from_device_id 非空且非 peer v2 帧）撞满队列，再发合法溢出帧 overflow-1：
    //    非法来源绝不产生错误广播，overflow-1 立即收到关联 Busy 错误。
    relay.send_app_from_device(
        serde_json::json!({
            "kind": "cmd",
            "cmd_id": "invalid-src-overflow",
            "cmd": "ping"
        }),
        "01ARZ3NDEKTSV4RRFFQ69G5FAF",
    );
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "overflow-1",
        "cmd": "ping"
    }));

    let busy_ev = relay
        .wait_event(|e| {
            matches!(
                e,
                MockEvent::App(_, f)
                    if matches!(f.payload["kind"].as_str(), Some("ack" | "error"))
            )
        })
        .await;
    let MockEvent::App(_, busy_frame) = busy_ev else {
        unreachable!()
    };
    assert_eq!(busy_frame.payload["kind"], "error");
    assert_eq!(
        busy_frame.payload["cmd_id"], "overflow-1",
        "非法来源不得产生 error，第一条回执必须是 overflow-1 的 Busy"
    );
    assert_eq!(busy_frame.payload["code"], "busy");

    // 4. 释放栅栏：队列里的 cmd-in-flight 与 cmd-queued 均正常完成 ack，后续新命令也恢复成功
    pause.armed.store(false, Ordering::SeqCst);
    pause.release.notify_one();

    let mut seen_acks = Vec::new();
    for _ in 0..2 {
        let ev = relay
            .wait_event(|e| matches!(e, MockEvent::App(_, f) if f.payload["kind"] == "ack"))
            .await;
        let MockEvent::App(_, f) = ev else {
            unreachable!()
        };
        seen_acks.push(f.payload["cmd_id"].as_str().unwrap().to_string());
    }
    assert_eq!(
        seen_acks,
        vec!["cmd-in-flight".to_string(), "cmd-queued".to_string()]
    );

    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "after-recovery",
        "cmd": "ping"
    }));
    let rec_ev = relay
        .wait_event(|e| {
            matches!(
                e,
                MockEvent::App(_, f)
                    if f.payload["kind"] == "ack" && f.payload["cmd_id"] == "after-recovery"
            )
        })
        .await;
    let MockEvent::App(_, rec_frame) = rec_ev else {
        unreachable!()
    };
    assert_eq!(rec_frame.payload["cmd_id"], "after-recovery");

    stop_inner(&remote.inner, fx.app.handle()).await;
}

/// Finding #11（单测）: 验证 `dispatch_spa_frame_to_worker` 在非法来源、SPA 已停用时零 error 广播，
/// 并在活跃 worker 通道关闭时可自动重建 worker 恢复分发。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn spa_dispatch_queue_helpers_suppress_busy_for_invalid_source_or_inactive_spa() {
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();

    let fx = remote_fixture();
    let llm = fx.app.state::<LLMState>();
    let downlink = Arc::new(RecordingDownlink::default());
    let downlink_dyn: Arc<dyn RemoteDownlink> = downlink.clone();
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let sessions_path = sessions_path_for(&fx.home);
    std::fs::create_dir_all(sessions_path.parent().unwrap()).unwrap();
    let event_queue = test_spa_queue();
    let spa_enabled = Arc::new(AtomicBool::new(true));
    let spa_epoch = Arc::new(AtomicU64::new(1));
    let (spa_tx, spa_rx) = watch::channel(false);
    let spa_shutdown = Arc::new(FastMutex::new(spa_tx));
    let cached = Arc::new(FastMutex::new(None));

    let dynamic = Arc::new(DynamicRemoteInbound {
        app: fx.app.handle().clone(),
        device_id: new_ulid(),
        device_path: device_path_for(&fx.home),
        fallback_device_name: "本机".into(),
        session_ticket: Arc::new(SessionRevocationTicket::always_live()),
        spa_enabled: spa_enabled.clone(),
        spa_epoch: spa_epoch.clone(),
        spa_shutdown: spa_shutdown.clone(),
        sessions: Arc::new(Mutex::new(SessionMap::load(sessions_path).await)),
        conversations: llm.conversations.clone(),
        dedup: Arc::new(Mutex::new(MsgIdDedup::new(64))),
        abort_flags: llm.abort_flags.clone(),
        generations: Arc::new(GenerationRegistry::new()),
        downlink_queue: event_queue,
        downlink_override: Some(downlink_dyn.clone()),
        pty_control: None,
        agent_control_override: None,
        snapshot_source: None,
        sessions_source: None,
        shutdown: shutdown_rx.clone(),
        clients_override: Some(scripted_clients(vec![])),
        cached: cached.clone(),
        before_ensure_inbound_return_hook: None,
        before_byok_cache_hit_hook: None,
        before_first_request_hook: None,
        byok_pre_send_hook: None,
        key_store_factory: None,
        oauth_lookup: None,
    });

    // 1. 构造一个故意不消费的饱和通道，验证非法来源（缺 client_id / 空白 client_id / 带 device_id）零错误广播
    let (full_tx, _full_rx) = mpsc::channel::<AppFrame>(1);
    full_tx
        .try_send(AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: None,
            from_client_id: Some("spa-1".into()),
            payload: serde_json::json!({ "kind": "cmd", "cmd_id": "occupy", "cmd": "ping" }),
        })
        .unwrap();
    let mut spa_worker = Some(SpaDispatchWorker {
        epoch: 1,
        spa_rx: spa_rx.clone(),
        tx: full_tx,
    });
    let mut last_warn = None;
    for bad in [
        AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: None,
            from_client_id: None,
            payload: serde_json::json!({ "kind": "cmd", "cmd_id": "bad-none", "cmd": "ping" }),
        },
        AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: None,
            from_client_id: Some("   ".into()),
            payload: serde_json::json!({ "kind": "cmd", "cmd_id": "bad-ws", "cmd": "ping" }),
        },
        AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: Some("peer-1".into()),
            from_client_id: Some("spa-1".into()),
            payload: serde_json::json!({ "kind": "cmd", "cmd_id": "bad-dev", "cmd": "ping" }),
        },
    ] {
        dispatch_spa_frame_to_worker(
            &mut spa_worker,
            &dynamic,
            &shutdown_rx,
            1,
            &mut last_warn,
            bad,
        );
    }
    assert!(
        downlink.frames.lock().is_empty(),
        "非法来源命中满队列不得发任何错误帧"
    );

    // 2. SPA 停用期间命中满队列同样零错误广播
    revoke_spa_components(&spa_epoch, &spa_enabled, &spa_shutdown, &cached, None);
    dispatch_spa_frame_to_worker(
        &mut spa_worker,
        &dynamic,
        &shutdown_rx,
        1,
        &mut last_warn,
        AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: None,
            from_client_id: Some("spa-1".into()),
            payload: serde_json::json!({ "kind": "cmd", "cmd_id": "after-disable", "cmd": "ping" }),
        },
    );
    assert!(
        downlink.frames.lock().is_empty(),
        "SPA 停用后命中满队列不得发错误帧"
    );

    // 3. 重新启用并模拟 worker 通道已关闭（Closed）→ 自动重建 worker 并恢复分发 ping ack
    enable_spa_components(&spa_epoch, &spa_enabled, &spa_shutdown, &cached);
    let (_ep, fresh_rx) = dynamic.capture_spa_generation().unwrap();
    let (closed_tx, closed_rx) = mpsc::channel::<AppFrame>(1);
    drop(closed_rx);
    let mut closed_worker = Some(SpaDispatchWorker {
        epoch: spa_epoch.load(Ordering::Acquire),
        spa_rx: fresh_rx,
        tx: closed_tx,
    });
    dispatch_spa_frame_to_worker(
        &mut closed_worker,
        &dynamic,
        &shutdown_rx,
        1,
        &mut last_warn,
        AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: None,
            from_client_id: Some("spa-1".into()),
            payload: serde_json::json!({ "kind": "cmd", "cmd_id": "respawn-ping", "cmd": "ping" }),
        },
    );
    wait_until("Closed worker 重建后处理 ping", || {
        downlink
            .frames
            .lock()
            .iter()
            .any(|f| f["kind"] == "ack" && f["cmd_id"] == "respawn-ping")
    })
    .await;
}

/// 回归锁（#10a）：`WatcherAgentControl` 围绕实际 PTY 写入（`interaction_answer` 及 `agent_command`
/// 正文 / `\r` 两段）持有 `spa_shutdown` 叶锁写栅栏，与 `revoke_spa_components` 严格原子互斥；
/// 当 SPA 撤销抢赢写栅栏锁时，PTY 写入字节数必须精确为 0（`\r` 阶段取消时还必须隔离用户输入）。
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_agent_control_write_fence_atomic_against_spa_revocation_for_answer_and_command() {
    use kaya_core::remote::peer_agent_access::{screen_fingerprint, waiting_tickets};

    const KIMI_IDLE_TAIL: &str =
        "…\n ╭──────────╮\n │ >        │\n ╰──────────╯\n  deepseek-v4-flash thinking\n";

    // 1. interaction_answer：在全部写前校验通过后、进入 write_fence 取 spa_shutdown.lock() 之前暂停，
    //    并发完成 revoke_spa_components（并额外 re-enable 到 epoch 3 验证旧 epoch-1 控制句柄永久失效），
    //    放行后必须返回 Err、0 字节写入 PTY，且未误消费 waiting ticket。
    {
        let history = kaya_core::pty::new_terminal_history_store();
        let writers = kaya_core::pty::TerminalWriterStore::new();
        let pane = spawn_fake_agent_pane_for_answer(
            "kimi-code",
            &writers,
            &history,
            "  ▶ Run this command?\r\n   ▶ 1. Approve once\r\n     2. Reject\r\n".as_bytes(),
        );
        let catalog = kaya_core::agents::catalog::load_catalog();
        let obs =
            crate::interaction_watch_tauri::collect_observations(&history, &writers, &catalog);
        let obs_pane = obs.iter().find(|o| o.tab_id == pane.tab_id).unwrap();
        let gen = obs_pane.instance_generation.as_deref().unwrap().to_owned();
        let fp = screen_fingerprint(
            &obs_pane
                .frame
                .tail(kaya_core::pty::interaction_watch::OBSERVATION_TAIL_LINES),
        );
        let (watcher, _) = kaya_core::pty::interaction_watch::InteractionWatcher::new(&catalog);
        let options = watcher.menu_options("kimi-code", &obs_pane.frame);
        waiting_tickets().lock().unwrap().observe_screen(
            &pane.tab_id,
            "kimi-code",
            Some(&gen),
            &fp,
            options,
            "Run this command?",
        );
        let tok = waiting_tickets()
            .lock()
            .unwrap()
            .projection(&pane.tab_id, "kimi-code", &gen)
            .unwrap()
            .token
            .clone();

        let spa_enabled = Arc::new(AtomicBool::new(true));
        let spa_epoch = Arc::new(AtomicU64::new(1));
        let (spa_tx, spa_rx_1) = watch::channel(false);
        let spa_shutdown = Arc::new(FastMutex::new(spa_tx));
        let cached = Arc::new(FastMutex::new(None));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(StdMutex::new(release_rx));
        let entered_tx = Arc::new(StdMutex::new(entered_tx));
        let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = entered_tx.lock().unwrap().send(());
            let _ = release_rx.lock().unwrap().recv();
        });

        let mut control = WatcherAgentControl::for_generation(
            history,
            writers,
            spa_enabled.clone(),
            spa_epoch.clone(),
            spa_shutdown.clone(),
            shutdown_rx,
            Arc::new(SessionRevocationTicket::always_live()),
            1,
            spa_rx_1,
        );
        control.before_write_fence_lock_hook = Some(hook);
        let control = Arc::new(control);

        let tab_id = pane.tab_id.clone();
        let ok_validate: AgentCommandValidator = Arc::new(|| Ok(()));
        let join = tokio::spawn(async move {
            control
                .interaction_answer_validated(&tab_id, "1", ok_validate)
                .await
        });

        // 等待写前全部校验完成并抵达 write_fence 入口
        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("interaction_answer must reach write_fence");
        })
        .await
        .unwrap();

        // 撤销 epoch 1 并立即重开 epoch 3，随后放行 write_fence
        revoke_spa_components(&spa_epoch, &spa_enabled, &spa_shutdown, &cached, None);
        enable_spa_components(&spa_epoch, &spa_enabled, &spa_shutdown, &cached);
        release_tx.send(()).unwrap();

        let err = join
            .await
            .unwrap()
            .expect_err("SPA 撤销抢赢 write_fence 后 interaction_answer 必须失败");
        assert_eq!(err, "远程访问已停用");
        assert!(
            pane.written.lock().unwrap().is_empty(),
            "SPA 撤销抢赢 write_fence 时 PTY 写入必须为 0 字节，实际: {:?}",
            *pane.written.lock().unwrap()
        );
        assert!(
            waiting_tickets()
                .lock()
                .unwrap()
                .projection(&pane.tab_id, "kimi-code", &gen)
                .is_some_and(|p| p.token == tok),
            "write_fence 拦下写入时不得误退休 waiting ticket"
        );
    }

    // 2. agent_command 正文写入前（第 1 次 write_fence）被 SPA 撤销抢赢：0 字节写入，不误隔离用户输入
    {
        let history = kaya_core::pty::new_terminal_history_store();
        let writers = kaya_core::pty::TerminalWriterStore::new();
        let pane = spawn_fake_agent_pane_for_answer(
            "kimi-code",
            &writers,
            &history,
            KIMI_IDLE_TAIL.as_bytes(),
        );

        let spa_enabled = Arc::new(AtomicBool::new(true));
        let spa_epoch = Arc::new(AtomicU64::new(1));
        let (spa_tx, spa_rx_1) = watch::channel(false);
        let spa_shutdown = Arc::new(FastMutex::new(spa_tx));
        let cached = Arc::new(FastMutex::new(None));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(StdMutex::new(release_rx));
        let entered_tx = Arc::new(StdMutex::new(entered_tx));
        let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = entered_tx.lock().unwrap().send(());
            let _ = release_rx.lock().unwrap().recv();
        });

        let mut control = WatcherAgentControl::for_generation(
            history,
            writers,
            spa_enabled.clone(),
            spa_epoch.clone(),
            spa_shutdown.clone(),
            shutdown_rx,
            Arc::new(SessionRevocationTicket::always_live()),
            1,
            spa_rx_1,
        );
        control.before_write_fence_lock_hook = Some(hook);
        let control = Arc::new(control);

        let tab_id = pane.tab_id.clone();
        let ok_validate: AgentCommandValidator = Arc::new(|| Ok(()));
        let join = tokio::spawn(async move {
            control
                .agent_command_validated(&tab_id, "/status", "kimi-code", None, ok_validate)
                .await
        });

        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("agent_command text phase must reach write_fence");
        })
        .await
        .unwrap();

        revoke_spa_components(&spa_epoch, &spa_enabled, &spa_shutdown, &cached, None);
        release_tx.send(()).unwrap();

        let err = join.await.unwrap().expect_err("正文阶段 SPA 撤销必须拒写");
        assert!(err.contains("远程访问已停用"), "got: {err}");
        assert!(
            pane.written.lock().unwrap().is_empty(),
            "正文阶段被撤销时 PTY 写入必须为 0 字节"
        );
        assert!(
            !pane.domain.is_quarantined(),
            "未写出任何字节时不应误隔离用户输入"
        );
    }

    // 3. agent_command `\r` 提交前（第 2 次 write_fence，在 SUBMIT_KEY_DELAY 睡眠与 recheck 之后）
    //    被 SPA 撤销抢赢：`\r` 0 字节写入，且 PartialPeerInput 必须触发 quarantine_user_input！
    {
        let history = kaya_core::pty::new_terminal_history_store();
        let writers = kaya_core::pty::TerminalWriterStore::new();
        let pane = spawn_fake_agent_pane_for_answer(
            "kimi-code",
            &writers,
            &history,
            KIMI_IDLE_TAIL.as_bytes(),
        );

        let spa_enabled = Arc::new(AtomicBool::new(true));
        let spa_epoch = Arc::new(AtomicU64::new(1));
        let (spa_tx, spa_rx_1) = watch::channel(false);
        let spa_shutdown = Arc::new(FastMutex::new(spa_tx));
        let cached = Arc::new(FastMutex::new(None));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(StdMutex::new(release_rx));
        let entered_tx = Arc::new(StdMutex::new(entered_tx));
        let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 2 {
                let _ = entered_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv();
            }
        });

        let mut control = WatcherAgentControl::for_generation(
            history,
            writers,
            spa_enabled.clone(),
            spa_epoch.clone(),
            spa_shutdown.clone(),
            shutdown_rx,
            Arc::new(SessionRevocationTicket::always_live()),
            1,
            spa_rx_1,
        );
        control.before_write_fence_lock_hook = Some(hook);
        let control = Arc::new(control);

        let tab_id = pane.tab_id.clone();
        let ok_validate: AgentCommandValidator = Arc::new(|| Ok(()));
        let join = tokio::spawn(async move {
            control
                .agent_command_validated(&tab_id, "/status", "kimi-code", None, ok_validate)
                .await
        });

        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("agent_command CR phase must reach 2nd write_fence");
        })
        .await
        .unwrap();

        assert_eq!(
            pane.written.lock().unwrap().as_slice(),
            b"/status",
            "第 1 段正文应已写出，第 2 段 \\r 尚未写出"
        );
        revoke_spa_components(&spa_epoch, &spa_enabled, &spa_shutdown, &cached, None);
        release_tx.send(()).unwrap();

        let err = join
            .await
            .unwrap()
            .expect_err("\\r 阶段 SPA 撤销必须中止提交");
        assert!(err.contains("远程访问已停用"), "got: {err}");
        assert_eq!(
            pane.written.lock().unwrap().as_slice(),
            b"/status",
            "\\r 阶段被撤销后绝不能再写出 \\r"
        );
        assert!(
            pane.domain.is_quarantined(),
            "正文已写出但 \\r 因 SPA 撤销中止时，必须隔离用户输入"
        );
    }
}

/// 回归锁（#10c）：
/// (a) 已排入 `downlink_rx` 与共享 `RelayTransport::OutboundQueue`（`peer_enabled == true` 保持中继存活）的
///     旧代次 SPA 帧在 SPA 关闭后必须被清理且绝不经 WebSocket 发出；
/// (b) 同一 `OutboundQueue` 中的 peer 帧不受影响、重连后完整送达；
/// (c) 重开新代次 SPA 后新代次帧正常送达且绝不复活旧代次排队帧。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn spa_revocation_purges_downlink_rx_and_shared_relay_outbound_queue_while_preserving_peer_frames(
) {
    // 1. 直接验证已排在 downlink_rx 队列中尚未被 forwarder 取出的旧代次帧，
    //    在 SPA 撤销并重开新代次后会被 spawn_tagged_spa_forwarder 的 guard 拦截零转发。
    {
        struct RecordingTransport {
            sent: StdMutex<Vec<(AppFrame, OutboundFrameMeta)>>,
            inbound_tx: broadcast::Sender<AppFrame>,
            presence_tx: broadcast::Sender<kaya_core::remote::protocol::PresenceFrame>,
            status_rx: watch::Receiver<TransportStatus>,
        }
        #[async_trait]
        impl RemoteTransport for RecordingTransport {
            async fn send(&self, frame: AppFrame) -> Result<(), RemoteError> {
                self.sent
                    .lock()
                    .unwrap()
                    .push((frame, OutboundFrameMeta::default()));
                Ok(())
            }
            async fn send_checked(
                &self,
                frame: AppFrame,
                meta: OutboundFrameMeta,
                guard: Option<PreSendGuard>,
            ) -> Result<(), RemoteError> {
                if let Some(g) = guard {
                    if !g() {
                        return Err(RemoteError::Closed("pre_send_guard_rejected".into()));
                    }
                }
                self.sent.lock().unwrap().push((frame, meta));
                Ok(())
            }
            fn subscribe(&self) -> broadcast::Receiver<AppFrame> {
                self.inbound_tx.subscribe()
            }
            fn subscribe_presence(
                &self,
            ) -> broadcast::Receiver<kaya_core::remote::protocol::PresenceFrame> {
                self.presence_tx.subscribe()
            }
            fn status(&self) -> watch::Receiver<TransportStatus> {
                self.status_rx.clone()
            }
        }

        let (in_tx, _) = broadcast::channel(4);
        let (pr_tx, _) = broadcast::channel(4);
        let (_st_tx, st_rx) = watch::channel(TransportStatus::Online);
        let rec = Arc::new(RecordingTransport {
            sent: StdMutex::new(Vec::new()),
            inbound_tx: in_tx,
            presence_tx: pr_tx,
            status_rx: st_rx,
        });
        let queue = test_spa_queue();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let spa_enabled = Arc::new(AtomicBool::new(true));
        let spa_epoch = Arc::new(AtomicU64::new(1));
        let (spa_tx_1, spa_rx_1) = watch::channel(false);
        let spa_shutdown = Arc::new(FastMutex::new(spa_tx_1));
        let cached = Arc::new(FastMutex::new(None));
        let ticket = Arc::new(SessionRevocationTicket::always_live());

        let dl_gen1 = QueueDownlink::for_generation(
            queue.clone(),
            1,
            spa_rx_1,
            spa_enabled.clone(),
            spa_epoch.clone(),
            shutdown_rx.clone(),
            ticket.clone(),
        );
        // 在 forwarder 尚未启动（尚未 pop queue）时先压入 epoch-1 帧，然后撤销并重开 epoch-3
        dl_gen1.send_frame(serde_json::json!({ "kind": "ack", "cmd_id": "stale-in-rx" }));
        revoke_spa_components(
            &spa_epoch,
            &spa_enabled,
            &spa_shutdown,
            &cached,
            Some(&queue),
        );
        enable_spa_components(&spa_epoch, &spa_enabled, &spa_shutdown, &cached);
        let epoch_3 = spa_epoch.load(Ordering::Acquire);
        let spa_rx_3 = spa_shutdown.lock().subscribe();
        let dl_gen3 = QueueDownlink::for_generation(
            queue.clone(),
            epoch_3,
            spa_rx_3,
            spa_enabled,
            spa_epoch,
            shutdown_rx.clone(),
            ticket.clone(),
        );
        dl_gen3.send_frame(serde_json::json!({ "kind": "ack", "cmd_id": "fresh-in-rx" }));

        let fwd = spawn_tagged_spa_forwarder(rec.clone(), queue, shutdown_rx, ticket);
        wait_until("forwarder 消费完 downlink_rx", || {
            !rec.sent.lock().unwrap().is_empty()
        })
        .await;
        let _ = shutdown_tx.send(true);
        let _ = fwd.await;

        let sent = rec.sent.lock().unwrap();
        assert_eq!(sent.len(), 1, "旧 epoch-1 帧绝不能转发: {sent:?}");
        assert_eq!(sent[0].0.payload["cmd_id"], "fresh-in-rx");
        assert_eq!(sent[0].1.spa_epoch, Some(epoch_3));
    }

    // 2. 全链路真实 RelayTransport::OutboundQueue + MockRelay + peers.enabled=true：
    //    让首连卡在 HelloAction::Ignore（处于 Connecting，帧滞留 OutboundQueue），
    //    混排 epoch-1 桌面 turn 帧 + epoch-1 downlink 帧 + peer 帧 → remote_disable_inner 清理 SPA 队列 →
    //    重开新代次发 epoch-3 帧 → 切回 HelloAction::Accept 断开重连冲刷队列 →
    //    验证 WS 上 0 条 epoch-1 SPA 帧、peer 帧完好送达、epoch-3 新帧完好送达。
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();

    let relay = MockRelay::start().await;
    relay.set_hello_action(HelloAction::Ignore);
    let fx = remote_fixture();
    enable_peer_access_on_disk(&fx.home);
    let remote = fx.app.state::<RemoteState>();

    enable_inner(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source(relay.url())),
            clients: Some(scripted_clients(vec![])),
            ..Default::default()
        },
    )
    .await
    .expect("enable with peer alive");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(1, _)))
        .await;

    // 2a. 排入 epoch-1 桌面 turn 帧（带 spa_epoch=1）与 peer 帧（无 spa_epoch）到同一 OutboundQueue
    let sink_gen1 = remote
        .build_turn_sink("conv-q-purge")
        .await
        .expect("epoch-1 turn sink");
    assert_eq!(sink_gen1.generation(), 1);
    sink_gen1.emit(committed("conv-q-purge", "secret-prompt"));
    sink_gen1.emit(delta("conv-q-purge", "epoch1-must-be-purged"));
    // 让 revocable forwarder 将两帧推进 RelayTransport::OutboundQueue
    tokio::time::sleep(Duration::from_millis(50)).await;

    let peer_target = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_payload = encode_peer_envelope(&PeerEnvelopeV2::new(
        "stream-keep-peer",
        1,
        PeerFrameV2::Hello(PeerHelloV2 {
            device_name: "本机".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        }),
    ))
    .unwrap();
    let transport = with_runtime(&remote.inner, |h| h.transport.clone())
        .await
        .unwrap();
    transport
        .send(AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: Some(peer_target.into()),
            from_device_id: None,
            from_client_id: None,
            payload: peer_payload,
        })
        .await
        .expect("peer frame queued into shared OutboundQueue");

    // 2b. 停用 SPA（peer_enabled == true 保持同一 RelayTransport 存活，触发 purge_spa_queued）
    remote_disable_inner(&remote, fx.app.handle())
        .await
        .expect("disable SPA with peer alive");
    assert!(
        remote.inner.runtime.lock().await.is_some(),
        "peers.enabled=true 时共享 RelayTransport 必须继续存活"
    );

    // 2c. 重开新代次 SPA 并排入 epoch-3 新帧（旧 sink_gen1 尝试继续 emit 必须零入队）
    update_device_at(&device_path_for(&fx.home), |d| d.spa_enabled = true)
        .await
        .unwrap();
    remote.reconcile_relay_and_access(fx.app.handle()).await;
    sink_gen1.emit(delta("conv-q-purge", "epoch1-zombie-after-reenable"));

    let sink_gen2 = remote
        .build_turn_sink("conv-q-purge")
        .await
        .expect("new epoch turn sink");
    assert_eq!(sink_gen2.generation(), 2);
    sink_gen2.emit(committed("conv-q-purge", "fresh-prompt"));
    sink_gen2.emit(delta("conv-q-purge", "epoch3-live-only"));
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 2d. 放行第 2 条连接：冲刷整个共享 OutboundQueue 到真实 WS
    relay.set_hello_action(HelloAction::Accept);
    relay.drop_connection();
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(2, _)))
        .await;

    let mut saw_peer = false;
    let mut saw_epoch3_delta = false;
    let mut received = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(saw_peer && saw_epoch3_delta) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for peer + epoch-3 frames; received so far: {received:?}"
        );
        let ev = tokio::time::timeout(remaining, relay.next_event())
            .await
            .expect("relay next_event timeout");
        if let MockEvent::App(serial, f) = ev {
            assert_eq!(serial, 2, "conn #1 未完成 hello_ok 不应写出业务帧");
            if f.target_device_id.as_deref() == Some(peer_target) {
                saw_peer = true;
            }
            if f.payload["kind"] == "event" && f.payload["event"]["delta"] == "epoch3-live-only" {
                assert_eq!(f.payload["generation"], 2);
                saw_epoch3_delta = true;
            }
            assert_ne!(
                f.payload["generation"], 1,
                "旧 epoch-1 的 SPA 帧绝不能经 WS 发出: {f:?}"
            );
            assert_ne!(
                f.payload["event"]["delta"], "epoch1-must-be-purged",
                "已入 OutboundQueue 的 epoch-1 帧必须已被 purge_spa_queued 清除"
            );
            assert_ne!(
                f.payload["event"]["delta"], "epoch1-zombie-after-reenable",
                "重开后旧 epoch-1 sink 绝不能复活发帧"
            );
            received.push(f);
        }
    }
    assert!(saw_peer, "共享 OutboundQueue 中的 peer 帧必须完好送达");
    assert!(saw_epoch3_delta, "新代次 SPA 帧必须正常送达");

    stop_inner(&remote.inner, fx.app.handle()).await;
}

/// 回归锁（#10b / #13b）：旧 epoch-1 的 `RemoteInbound` 入站 chat 回合在流中途暂停，
/// 期间 SPA 停用并在新 epoch-3 重开且发起同一会话的新回合；放行旧 epoch-1 尾随 delta/finished 时，
/// 旧代次 `RemoteTurnMultiplexSink` 与 `InboundRevocationGate` 绝不能污染或提前终结新 epoch-3 回合。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn spa_reenable_old_turn_trailing_events_cannot_corrupt_new_epoch_turn() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();

    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    enable_peer_access_on_disk(&fx.home);
    let remote = fx.app.state::<RemoteState>();

    let first_entered = Arc::new(tokio::sync::Notify::new());
    let first_release = Arc::new(tokio::sync::Notify::new());
    let call_idx = Arc::new(AtomicUsize::new(0));

    struct GatedTwoTurnClient {
        call_idx: Arc<AtomicUsize>,
        first_entered: Arc<tokio::sync::Notify>,
        first_release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl LLMClient for GatedTwoTurnClient {
        async fn stream_chat(
            &self,
            _request: ChatRequest,
            _abort: watch::Receiver<bool>,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError>
        {
            let idx = self.call_idx.fetch_add(1, Ordering::SeqCst);
            if idx == 0 {
                let entered = self.first_entered.clone();
                let release = self.first_release.clone();
                let stream = futures::stream::unfold(0u8, move |step| {
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        match step {
                            0 => Some((Ok(text("m1", "gen1-first")), 1)),
                            1 => {
                                entered.notify_one();
                                release.notified().await;
                                Some((Ok(text("m1", "gen1-stale-tail")), 2))
                            }
                            2 => Some((Ok(finish("m1")), 3)),
                            _ => None,
                        }
                    }
                });
                Ok(Box::pin(stream))
            } else {
                let events = vec![Ok(text("m2", "gen3-clean-reply")), Ok(finish("m2"))];
                Ok(Box::pin(futures::stream::iter(events)))
            }
        }
    }

    let client: Arc<dyn LLMClient> = Arc::new(GatedTwoTurnClient {
        call_idx,
        first_entered: first_entered.clone(),
        first_release: first_release.clone(),
    });
    let clients: ClientFactory = Arc::new(move |_| client.clone());

    enable_inner(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source(relay.url())),
            clients: Some(clients),
            ..Default::default()
        },
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    // 1. 发起 epoch-1 回合并暂停在流中途
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "turn-gen1",
        "cmd": "chat_send",
        "args": { "conversation_id": "conv-iso", "user_text": "q1" }
    }));
    first_entered.notified().await;
    relay
        .wait_event(|e| {
            matches!(
                e,
                MockEvent::App(_, f)
                    if f.payload["kind"] == "event" && f.payload["event"]["delta"] == "gen1-first"
            )
        })
        .await;

    // 2. 停用 SPA（peer 存活），再重开新代次
    remote_disable_inner(&remote, fx.app.handle())
        .await
        .expect("disable SPA");
    update_device_at(&device_path_for(&fx.home), |d| d.spa_enabled = true)
        .await
        .unwrap();
    remote.reconcile_relay_and_access(fx.app.handle()).await;

    // 3. 在同一 conv 上发起新代次回合，同时放行旧 epoch-1 流尾随 delta/finished
    first_release.notify_waiters();
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "turn-gen3",
        "cmd": "chat_send",
        "args": { "conversation_id": "conv-iso", "user_text": "q2" }
    }));

    let mut saw_gen3_delta = false;
    let mut saw_gen3_finished = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(saw_gen3_delta && saw_gen3_finished) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for gen3 turn");
        let ev = tokio::time::timeout(remaining, relay.next_event())
            .await
            .expect("relay next_event");
        if let MockEvent::App(_, f) = ev {
            if f.payload["kind"] == "event" {
                assert_ne!(
                    f.payload["event"]["delta"], "gen1-stale-tail",
                    "旧 epoch-1 尾随 delta 绝不能泄露到新代次"
                );
                if f.payload["event"]["delta"] == "gen3-clean-reply" {
                    assert_eq!(f.payload["generation"], 2);
                    saw_gen3_delta = true;
                }
                if f.payload["event"]["kind"] == "chat_finished" {
                    assert_eq!(
                        f.payload["generation"], 2,
                        "旧 epoch-1 finished 绝不能以 gen=1 或借用 gen=2 发出"
                    );
                    saw_gen3_finished = true;
                }
            }
        }
    }

    stop_inner(&remote.inner, fx.app.handle()).await;
}

/// 回归锁（#11a）：账号 A 登出时若 `inner.runtime` 短暂被持锁导致 `stop_and_clear_sync` 走后台停机，
/// 紧接着账号 B 立即登录并触发 `reconcile_relay_internal` 或 `remote_auth_tick` 时，
/// 必须先彻底撕毁账号 A 的旧 runtime 并清空 `PeerShared`，绝不能为账号 B 复用账号 A 的 runtime。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn account_a_logout_with_locked_runtime_followed_by_account_b_login_always_tears_down_a() {
    use kaya_core::remote::peer_agent_access::RemoteGrantOrigin;

    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();

    let relay_b = MockRelay::start().await;
    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    let self_id = new_ulid();
    save_device(
        &device_path_for(&fx.home),
        &DeviceIdentity {
            device_id: self_id.clone(),
            device_name: "本机".into(),
            spa_enabled: true,
        },
    )
    .await
    .unwrap();

    // 1. 挂载账号 A 的 runtime（按生产路径推进 runtime_epoch）并写入账号 A 的对端与授权起源
    let epoch_a = remote.inner.runtime_epoch.fetch_add(1, Ordering::SeqCst) + 1;
    let (handle_a, _sender_a, _sessions_a, shutdown_rx_a) =
        build_offline_runtime_for_test(&fx, &remote, &self_id, true, epoch_a).await;
    *remote.inner.active_bridge.write() = Some(handle_a.peer_bridge.clone());
    *remote.inner.runtime.lock().await = Some(handle_a);

    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAD";
    remote.inner.peer.registry.upsert_hello(
        peer_a,
        &PeerHelloV2 {
            device_name: "Account-A-Peer".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    remote.inner.peer.grant_origins.lock().insert(
        (peer_a.into(), "g-account-a".into()),
        crate::peer_tauri::bridge::TrackedRemoteGrantOrigin {
            grant_id: "g-account-a".into(),
            device_id: peer_a.into(),
            pane_id: "tab-a".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            origin: RemoteGrantOrigin::Desktop {
                conversation_id: "conv-a".into(),
            },
            queue_on_grant: false,
            created_at: std::time::Instant::now(),
            expires_at: std::time::Instant::now() + crate::peer_tauri::bridge::ORIGIN_TTL,
        },
    );

    // 2. 持住 inner.runtime 锁，使账号 A 登出的 stop_and_clear_sync 走后台 teardown 分支
    let rt_guard = remote.inner.runtime.lock().await;
    remote.stop_and_clear_sync(fx.app.handle());
    assert_eq!(remote.inner.in_flight_teardowns.load(Ordering::SeqCst), 1);
    let teardown_epoch = remote.inner.runtime_epoch.load(Ordering::SeqCst);

    // 3. 账号 B 立刻登录并发起 reconcile_relay_internal（与旧代码不同，不得提前递增 runtime_epoch）
    let mut acct_b = paid_snapshot();
    acct_b.user_id = "account-b".into();
    *fx.app.state::<AuthState>().snapshot.write().await = Some(acct_b);

    let app_b = fx.app.handle().clone();
    let inner_b = remote.inner.clone();
    let relay_b_url = relay_b.url().to_string();
    let reconcile_b = tokio::spawn(async move {
        reconcile_relay_internal(
            &app_b,
            &inner_b,
            EnableOverrides {
                ticket_source: Some(fake_ticket_source(&relay_b_url)),
                clients: Some(scripted_clients(vec![])),
                ..Default::default()
            },
            false,
            false,
        )
        .await
    });
    tokio::task::yield_now().await;
    assert!(
        !reconcile_b.is_finished(),
        "账号 B 的 reconcile 必须等待账号 A 后台 teardown 排空"
    );
    assert_eq!(
        remote.inner.runtime_epoch.load(Ordering::SeqCst),
        teardown_epoch,
        "reconcile_relay_internal 绝不能在等待 teardown 前提前递增 runtime_epoch"
    );

    // 4. 释放 runtime 锁：账号 A 的旧 runtime 必须无条件撕毁，账号 B 必须安装全新 runtime
    drop(rt_guard);
    reconcile_b
        .await
        .unwrap()
        .expect("账号 B reconcile 必须成功");
    relay_b
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    assert!(
        *shutdown_rx_a.borrow(),
        "账号 A 的旧 runtime 必须已被彻底关停"
    );
    assert!(
        remote.inner.peer.registry.list().is_empty(),
        "账号 A 的 PeerShared 必须已被清空，绝不能泄露给账号 B"
    );
    assert!(remote.inner.peer.grant_origins.lock().is_empty());
    let (epoch_b, rx_b) = with_runtime(&remote.inner, |h| (h.epoch, h.shutdown_rx.clone()))
        .await
        .expect("账号 B 应挂载全新 runtime");
    assert!(epoch_b > teardown_epoch);
    assert!(
        !rx_b.same_channel(&shutdown_rx_a),
        "账号 B 绝不能复用账号 A 的 runtime"
    );

    // 5. 同样验证 remote_auth_tick 在 runtime 短暂被持锁期间触发登出后，
    //    不会在 wait_for_in_flight_teardowns 之前错判旧 runtime 仍健康而早退！
    let relay_c = MockRelay::start().await;
    let rt_guard_b = remote.inner.runtime.lock().await;
    remote.stop_and_clear_sync(fx.app.handle());
    assert_eq!(remote.inner.in_flight_teardowns.load(Ordering::SeqCst), 1);

    let app_c = fx.app.handle().clone();
    let relay_c_url = relay_c.url().to_string();
    let tick_c = tokio::spawn(async move {
        remote_auth_tick(
            &app_c,
            EnableOverrides {
                ticket_source: Some(fake_ticket_source(&relay_c_url)),
                clients: Some(scripted_clients(vec![])),
                ..Default::default()
            },
        )
        .await;
    });
    tokio::task::yield_now().await;
    assert!(!tick_c.is_finished(), "remote_auth_tick 必须等待 teardown");

    drop(rt_guard_b);
    tick_c.await.unwrap();
    relay_c
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;
    assert!(*rx_b.borrow(), "账号 B 的旧 runtime 必须已关停");
    let rx_c = with_runtime(&remote.inner, |h| h.shutdown_rx.clone())
        .await
        .expect("账号 C 应经 remote_auth_tick 安装全新 runtime");
    assert!(!rx_c.same_channel(&rx_b));

    stop_inner(&remote.inner, fx.app.handle()).await;
}

/// 回归锁（#11b）：`enable_inner` 与 `remote_disable_inner` 共享 `starting` 串行事务锁并使用
/// `update_device_if_exists_at` 锁内原子落盘；并发交错时 `remote_disable_inner` 绝不会因锁外
/// 陈旧读而跳过写 `spa_enabled = false`，也绝不会返回 `Ok(())` 却残留启用中的 SPA。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn concurrent_enable_and_disable_serialize_and_never_leave_spa_enabled_after_disable_ok() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();

    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    let dev_path = device_path_for(&fx.home);

    // 1. device.json 根本不存在时直接 disable：返回 Ok(()) 且绝不创建 device.json
    assert!(!dev_path.exists());
    remote_disable_inner(&remote, fx.app.handle())
        .await
        .expect("missing device.json disable ok");
    assert!(
        !dev_path.exists(),
        "device.json 缺失时 remote_disable_inner 绝不能创建文件"
    );

    // 2. device.json 初始不存在，enable_inner 先拿 starting 锁写入 spa_enabled=true 并停在取票窗口，
    //    并发发起 remote_disable_inner：
    //    - 快路径立即推进 spa_disable_epoch + reconcile_seq + spa_persist_failed_revoked；
    //    - 随后在 starting 锁上等待 enable_inner 收尾，再在锁内原子把刚创建的 device.json 写为 spa_enabled=false；
    //    - remote_disable_inner 返回 Ok(()) 时，磁盘与运行态 SPA 必须均为 false。
    let relay = MockRelay::start().await;
    let ticket_entered = Arc::new(tokio::sync::Notify::new());
    let ticket_release = Arc::new(tokio::sync::Notify::new());
    let entered_tx = ticket_entered.clone();
    let release_rx = ticket_release.clone();
    let ws_url = relay.url().to_string();
    let gated_ticket: TicketSource = Arc::new(move || {
        let entered_tx = entered_tx.clone();
        let release_rx = release_rx.clone();
        let ws_url = ws_url.clone();
        Box::pin(async move {
            entered_tx.notify_one();
            release_rx.notified().await;
            Ok(("tok-race".into(), ws_url))
        })
    });

    let app_en = fx.app.handle().clone();
    let inner_en = remote.inner.clone();
    let enable_task = tokio::spawn(async move {
        enable_inner(
            &app_en,
            &inner_en,
            EnableOverrides {
                ticket_source: Some(gated_ticket),
                clients: Some(scripted_clients(vec![])),
                ..Default::default()
            },
        )
        .await
    });

    // 等 enable_inner 写完 device.json(spa_enabled=true) 并阻塞在 ticket_source
    ticket_entered.notified().await;
    assert!(
        load_device(&dev_path)
            .unwrap()
            .is_some_and(|d| d.spa_enabled),
        "enable_inner 在取票前已把 device.json 写为 spa_enabled=true"
    );

    let app_dis = fx.app.handle().clone();
    let disable_task = tokio::spawn(async move {
        let remote = app_dis.state::<RemoteState>();
        remote_disable_inner(&remote, &app_dis).await
    });
    tokio::task::yield_now().await;
    assert!(
        !disable_task.is_finished(),
        "remote_disable_inner 必须与 enable_inner 串行等待 starting 锁"
    );

    ticket_release.notify_one();
    enable_task.await.unwrap().expect("enable_inner settles");
    disable_task
        .await
        .unwrap()
        .expect("remote_disable_inner must return Ok(())");

    let persisted = load_device(&dev_path)
        .unwrap()
        .expect("device.json exists after enable+disable");
    assert!(
        !persisted.spa_enabled,
        "并发交错后 remote_disable_inner 绝不能跳过写 spa_enabled=false"
    );
    let status = build_status_payload(&remote.inner, &fx.home).await;
    assert!(
        !status.spa_enabled && !status.running,
        "remote_disable_inner 返回 Ok(()) 时绝不能残留启用中的 SPA 或未停止的中继: status={:?}",
        (status.spa_enabled, status.running)
    );
}

/// 回归锁（#12）：Plain BYOK 在缓存命中前和提交到网关前，用版本票据、模型库和 keychain
/// 复核并发的配置变更与撤权：
/// - 缓存命中前发生库写入/凭据撤销 → 清空缓存、0 次 HTTP 请求；
/// - 首次 HTTP 发包前撤销 API Key / 停用模型（`enabled = false`）/ 改写 `base_url` →
///   清空缓存、wiremock 收到精确 0 次 HTTP 请求。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn plain_byok_revalidates_before_cache_hit_and_before_first_http_send_wiremock() {
    use crate::model_library::{ChatEndpointV2, ModelProvider, ProviderModel};

    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let home = HomeGuard::new();

    let server_a = MockServer::start().await;
    let server_b = MockServer::start().await;
    let sse_ok = "data: {\"id\":\"t\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"t\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse_ok, "text/event-stream"))
        .mount(&server_a)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse_ok, "text/event-stream"))
        .mount(&server_b)
        .await;

    let fx = remote_fixture();
    let gateway = start_remote_gateway(&fx, &home).await;
    *fx.app.state::<AuthState>().snapshot.write().await = Some(logged_in_unpaid_snapshot());
    let store_path = crate::model_library::store_path().unwrap();
    std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
    let vault_locks_dir = store_path.parent().unwrap().join("vault-locks");
    let provider_id = "p_00000099";
    let key_map = Arc::new(StdMutex::new(HashMap::<String, String>::new()));
    key_map.lock().unwrap().insert(
        crate::model_library::api_key_name(provider_id),
        "key-byok-1".into(),
    );

    let write_provider = |base_url: String, model_enabled: bool| {
        let model = serde_json::from_value::<ProviderModel>(serde_json::json!({
            "id": "gpt-reval",
            "enabled": model_enabled
        }))
        .unwrap();
        let p = ModelProvider {
            id: provider_id.into(),
            name: "Reval Provider".into(),
            preset_id: None,
            chat: Some(ChatEndpointV2 {
                base_url,
                reasoning_model: None,
                thinking: "auto".into(),
                max_context_messages: None,
                enabled: true,
            }),
            anthropic: None,
            openai: None,
            auth_kind: None,
            legacy_entry_id: None,
            models: vec![model],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: Default::default(),
        };
        crate::model_library::write_providers_for_test(&store_path, &[p]).unwrap();
    };
    write_provider(format!("{}/v1", server_a.uri()), true);

    let llm = fx.app.state::<LLMState>();
    let downlink = Arc::new(RecordingDownlink::default());
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let sessions_path = sessions_path_for(&fx.home);
    std::fs::create_dir_all(sessions_path.parent().unwrap()).unwrap();
    let event_queue = test_spa_queue();
    let spa_enabled = Arc::new(AtomicBool::new(true));
    let spa_epoch = Arc::new(AtomicU64::new(1));
    let spa_shutdown = Arc::new(FastMutex::new(watch::channel(false).0));
    let cached = Arc::new(FastMutex::new(None));
    let cache_hit_pause = PauseHook::new();
    let first_req_pause = PauseHook::new();
    let key_map_factory = key_map.clone();
    let store_for_factory = store_path.clone();

    let inbound = Arc::new(DynamicRemoteInbound {
        app: fx.app.handle().clone(),
        device_id: new_ulid(),
        device_path: device_path_for(&fx.home),
        fallback_device_name: "本机".into(),
        session_ticket: Arc::new(SessionRevocationTicket::always_live()),
        spa_enabled,
        spa_epoch,
        spa_shutdown,
        sessions: Arc::new(Mutex::new(SessionMap::load(sessions_path).await)),
        conversations: llm.conversations.clone(),
        dedup: Arc::new(Mutex::new(MsgIdDedup::new(64))),
        abort_flags: llm.abort_flags.clone(),
        generations: Arc::new(GenerationRegistry::new()),
        downlink_queue: event_queue.clone(),
        downlink_override: Some(downlink.clone()),
        pty_control: None,
        agent_control_override: None,
        snapshot_source: None,
        sessions_source: None,
        shutdown: shutdown_rx,
        clients_override: None,
        cached: cached.clone(),
        before_ensure_inbound_return_hook: None,
        before_byok_cache_hit_hook: Some(cache_hit_pause.hook()),
        before_first_request_hook: Some(first_req_pause.hook()),
        byok_pre_send_hook: None,
        key_store_factory: Some(Arc::new(move || {
            Box::new(SharedFakeKeyStore {
                store_path: store_for_factory.clone(),
                map: key_map_factory.clone(),
            })
        })),
        oauth_lookup: Some(Arc::new(|_, _, _| Ok(None))),
    });

    let chat_frame = |cmd_id: &str, conv: &str| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: None,
        from_client_id: Some("spa-1".into()),
        payload: serde_json::json!({
            "kind": "cmd",
            "cmd_id": cmd_id,
            "cmd": "chat_send",
            "args": { "conversation_id": conv, "user_text": "hello" }
        }),
    };

    async fn wait_finished(queue: &SpaDownlinkQueue) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let item = queue.recv_for_test().await;
                if item.frame.payload["kind"] == "event"
                    && item.frame.payload["event"]["kind"] == "chat_finished"
                {
                    return item.frame.payload;
                }
            }
        })
        .await
        .expect("timed out waiting for chat_finished")
    }

    // 0. 正向基线：第 1 次请求命中 server_a 并建立缓存
    inbound.dispatch(&chat_frame("base-1", "conv-b0")).await;
    let baseline = wait_finished(&event_queue).await;
    assert_eq!(baseline["event"]["finish_reason"], "stop");
    assert_eq!(server_a.received_requests().await.unwrap().len(), 1);
    assert!(cached.lock().is_some());

    // 1. 缓存命中前暂停 → 撤销凭据并推进版本票据 → 放行：必须拒用缓存、清空缓存且 0 次新增 HTTP
    cache_hit_pause.armed.store(true, Ordering::SeqCst);
    let ib_task = inbound.clone();
    let f1 = chat_frame("hit-race", "conv-b1");
    let join = tokio::spawn(async move {
        ib_task.dispatch(&f1).await;
    });
    cache_hit_pause.entered.notified().await;
    key_map
        .lock()
        .unwrap()
        .remove(&crate::model_library::api_key_name(provider_id));
    crate::secret_tauri::bump_credential_version_at_for_test(&vault_locks_dir);
    cache_hit_pause.armed.store(false, Ordering::SeqCst);
    cache_hit_pause.release.notify_one();
    join.await.unwrap();
    assert!(cached.lock().is_none(), "缓存命中前版本失配必须清空缓存");
    assert_eq!(
        server_a.received_requests().await.unwrap().len(),
        1,
        "缓存命中前凭据撤销必须 0 次新增 HTTP 请求"
    );
    assert!(downlink
        .frames
        .lock()
        .iter()
        .any(|f| f["kind"] == "error" && f["cmd_id"] == "hit-race"));

    // 恢复 key，分别在提交到网关前撤销凭据、停用模型或更改端点。
    let base_a_reqs = server_a.received_requests().await.unwrap().len();
    let base_b_reqs = server_b.received_requests().await.unwrap().len();

    // 2a. 首次 HTTP 发包前撤销 API Key → 0 HTTP 请求 + 缓存清空
    key_map.lock().unwrap().insert(
        crate::model_library::api_key_name(provider_id),
        "key-byok-1".into(),
    );
    crate::secret_tauri::bump_credential_version_at_for_test(&vault_locks_dir);
    first_req_pause.armed.store(true, Ordering::SeqCst);
    inbound
        .dispatch(&chat_frame("pre-http-key", "conv-b2a"))
        .await;
    first_req_pause.entered.notified().await;
    key_map
        .lock()
        .unwrap()
        .remove(&crate::model_library::api_key_name(provider_id));
    crate::secret_tauri::bump_credential_version_at_for_test(&vault_locks_dir);
    first_req_pause.armed.store(false, Ordering::SeqCst);
    first_req_pause.release.notify_one();
    wait_finished(&event_queue).await;
    assert!(cached.lock().is_none(), "发包前撤 key 必须清空缓存");
    assert_eq!(
        server_a.received_requests().await.unwrap().len(),
        base_a_reqs,
        "发包前撤 key 绝不能发出 HTTP 请求"
    );

    // 2b. 首次 HTTP 发包前停用模型（enabled = false）→ 0 HTTP 请求 + 缓存清空
    key_map.lock().unwrap().insert(
        crate::model_library::api_key_name(provider_id),
        "key-byok-1".into(),
    );
    crate::secret_tauri::bump_credential_version_at_for_test(&vault_locks_dir);
    first_req_pause.armed.store(true, Ordering::SeqCst);
    inbound
        .dispatch(&chat_frame("pre-http-disable-model", "conv-b2b"))
        .await;
    first_req_pause.entered.notified().await;
    write_provider(format!("{}/v1", server_a.uri()), false);
    first_req_pause.armed.store(false, Ordering::SeqCst);
    first_req_pause.release.notify_one();
    wait_finished(&event_queue).await;
    assert!(cached.lock().is_none(), "发包前停用模型必须清空缓存");
    assert_eq!(
        server_a.received_requests().await.unwrap().len(),
        base_a_reqs,
        "发包前停用模型绝不能发出 HTTP 请求"
    );

    // 2c. 首次 HTTP 发包前改写 base_url（server_a -> server_b）→ 0 HTTP 请求 + 缓存清空
    write_provider(format!("{}/v1", server_a.uri()), true);
    first_req_pause.armed.store(true, Ordering::SeqCst);
    inbound
        .dispatch(&chat_frame("pre-http-mutate-url", "conv-b2c"))
        .await;
    first_req_pause.entered.notified().await;
    write_provider(format!("{}/v1", server_b.uri()), true);
    first_req_pause.armed.store(false, Ordering::SeqCst);
    first_req_pause.release.notify_one();
    wait_finished(&event_queue).await;
    assert!(cached.lock().is_none(), "发包前改写 base_url 必须清空缓存");
    assert_eq!(
        server_a.received_requests().await.unwrap().len(),
        base_a_reqs,
        "发包前改写 base_url 绝不能向旧 server_a 发出 HTTP 请求"
    );
    assert_eq!(
        server_b.received_requests().await.unwrap().len(),
        base_b_reqs,
        "发包前改写 base_url 亦不得绕过复核发出 HTTP 请求"
    );
    gateway.stop_live_listener_for_test().await;
}

/// 回归锁（#13a）：非法来源帧在进入 SPA 分发队列之前即被零副作用丢弃：
/// (a) worker 尚未创建时洪泛非法来源帧绝不触发 worker 启动；
/// (b) worker 暂停期间洪泛超过 `queue_cap` 条非法来源帧，随后合法 SPA `ping` 仍可正常入队并获 `ack`
///     （绝不被挤占触发 `Busy`），且非法帧零错误广播。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn illegal_origin_flood_cannot_saturate_spa_dispatch_queue_or_evict_valid_ping() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();

    // 1. 单元级：无 worker 时洪泛非法来源，worker 保持 None 且零错误帧
    {
        let fx = remote_fixture();
        let llm = fx.app.state::<LLMState>();
        let downlink = Arc::new(RecordingDownlink::default());
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let sessions_path = sessions_path_for(&fx.home);
        std::fs::create_dir_all(sessions_path.parent().unwrap()).unwrap();
        let event_queue = test_spa_queue();
        let dynamic = Arc::new(DynamicRemoteInbound {
            app: fx.app.handle().clone(),
            device_id: new_ulid(),
            device_path: device_path_for(&fx.home),
            fallback_device_name: "本机".into(),
            session_ticket: Arc::new(SessionRevocationTicket::always_live()),
            spa_enabled: Arc::new(AtomicBool::new(true)),
            spa_epoch: Arc::new(AtomicU64::new(1)),
            spa_shutdown: Arc::new(FastMutex::new(watch::channel(false).0)),
            sessions: Arc::new(Mutex::new(SessionMap::load(sessions_path).await)),
            conversations: llm.conversations.clone(),
            dedup: Arc::new(Mutex::new(MsgIdDedup::new(64))),
            abort_flags: llm.abort_flags.clone(),
            generations: Arc::new(GenerationRegistry::new()),
            downlink_queue: event_queue,
            downlink_override: Some(downlink.clone()),
            pty_control: None,
            agent_control_override: None,
            snapshot_source: None,
            sessions_source: None,
            shutdown: shutdown_rx.clone(),
            clients_override: Some(scripted_clients(vec![])),
            cached: Arc::new(FastMutex::new(None)),
            before_ensure_inbound_return_hook: None,
            before_byok_cache_hit_hook: None,
            before_first_request_hook: None,
            byok_pre_send_hook: None,
            key_store_factory: None,
            oauth_lookup: None,
        });
        let mut spa_worker: Option<SpaDispatchWorker> = None;
        let mut last_warn = None;
        for i in 0..10 {
            let bad = match i % 3 {
                0 => AppFrame {
                    v: PROTOCOL_VERSION,
                    target_device_id: None,
                    from_device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FZZ".into()),
                    from_client_id: Some("spa-spoof".into()),
                    payload: serde_json::json!({ "kind": "cmd", "cmd_id": format!("bad-dev-{i}"), "cmd": "ping" }),
                },
                1 => AppFrame {
                    v: PROTOCOL_VERSION,
                    target_device_id: None,
                    from_device_id: None,
                    from_client_id: None,
                    payload: serde_json::json!({ "kind": "cmd", "cmd_id": format!("bad-none-{i}"), "cmd": "ping" }),
                },
                _ => AppFrame {
                    v: PROTOCOL_VERSION,
                    target_device_id: None,
                    from_device_id: None,
                    from_client_id: Some("  \t ".into()),
                    payload: serde_json::json!({ "kind": "cmd", "cmd_id": format!("bad-ws-{i}"), "cmd": "ping" }),
                },
            };
            dispatch_spa_frame_to_worker(
                &mut spa_worker,
                &dynamic,
                &shutdown_rx,
                2,
                &mut last_warn,
                bad,
            );
        }
        assert!(
            spa_worker.is_none(),
            "非法来源帧绝不能触发 SPA dispatch worker 创建"
        );
        assert!(downlink.frames.lock().is_empty());
    }

    // 2. 全链路 MockRelay（queue_cap = 2）：暂停第 1 条合法命令，洪泛 8 条（> cap）非法来源帧，
    //    再发合法 ping：合法 ping 绝不能被拒发 Busy，而是顺利获得 ack，且全程 0 条错误广播。
    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    enable_peer_access_on_disk(&fx.home);
    let remote = fx.app.state::<RemoteState>();
    let pause = PauseHook::new();

    enable_inner(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source(relay.url())),
            clients: Some(scripted_clients(vec![])),
            before_ensure_inbound_return_hook: Some(pause.hook()),
            spa_dispatch_queue_cap: Some(2),
            ..Default::default()
        },
    )
    .await
    .expect("enable with queue cap 2");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    pause.armed.store(true, Ordering::SeqCst);
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "legit-inflight",
        "cmd": "ping"
    }));
    pause.entered.notified().await;

    // 洪泛 8 条（> queue_cap=2）非法来源（带 from_device_id 的非 peer 帧）
    for i in 0..8 {
        relay.send_app_from_device(
            serde_json::json!({
                "kind": "cmd",
                "cmd_id": format!("flood-illegal-{i}"),
                "cmd": "ping"
            }),
            "01ARZ3NDEKTSV4RRFFQ69G5FZZ",
        );
    }

    // 洪泛之后发送合法 SPA ping：队列仍应为空位充足，不得触发 Busy
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "legit-after-flood",
        "cmd": "ping"
    }));

    // Peer Hello 作同通道 FIFO 栅栏，证明 8 条非法帧 + legit-after-flood 均已过 dispatch_join
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAG";
    relay.send_app_from_device(
        encode_peer_envelope(&PeerEnvelopeV2::new(
            "stream-f13a",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "对端 F13a".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .unwrap(),
        peer_b,
    );
    wait_until(
        "Peer Hello 完成处理证明非法洪泛与合法 ping 均已过入站循环",
        || {
            remote
                .peer_shared()
                .registry
                .get(peer_b)
                .is_some_and(|p| p.online)
        },
    )
    .await;

    pause.armed.store(false, Ordering::SeqCst);
    pause.release.notify_one();

    let mut acks = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while acks.len() < 2 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for 2 acks: {acks:?}"
        );
        let ev = tokio::time::timeout(remaining, relay.next_event())
            .await
            .expect("relay next_event");
        if let MockEvent::App(_, f) = ev {
            assert_ne!(
                f.payload["kind"], "error",
                "非法来源洪泛绝不能引发 Busy 或任何 error 广播: {f:?}"
            );
            if f.payload["kind"] == "ack" {
                acks.push(f.payload["cmd_id"].as_str().unwrap().to_string());
            }
        }
    }
    assert_eq!(
        acks,
        vec![
            "legit-inflight".to_string(),
            "legit-after-flood".to_string()
        ]
    );

    stop_inner(&remote.inner, fx.app.handle()).await;
}

#[tokio::test(flavor = "current_thread")]
async fn dynamic_remote_bridge_delegates_lookup_grant_origin_when_active() {
    use kaya_core::remote::peer_agent_access::{RemoteGrantOrigin, TrackedGrantOriginSnapshot};

    let fx = remote_fixture();
    let remote = RemoteState::new();
    let dyn_bridge = remote.dynamic_bridge();
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let peer_c = "01ARZ3NDEKTSV4RRFFQ69G5FAC";

    // 1) 未挂载活跃 PeerBridge 时必须返回 None
    assert!(dyn_bridge.lookup_grant_origin(peer_b, "g-dyn-1").is_none());

    let self_id = ensure_device_at(&device_path_for(&fx.home))
        .await
        .unwrap()
        .device_id;
    let (handle, _sender, _sessions, _rx) =
        build_offline_runtime_for_test(&fx, &remote, &self_id, false, 1).await;
    *remote.inner.active_bridge.write() = Some(handle.peer_bridge.clone());
    *remote.inner.runtime.lock().await = Some(handle);

    let now = std::time::Instant::now();
    remote.inner.peer.grant_origins.lock().insert(
        (peer_b.into(), "g-dyn-1".into()),
        crate::peer_tauri::bridge::TrackedRemoteGrantOrigin {
            grant_id: "g-dyn-1".into(),
            device_id: peer_b.into(),
            pane_id: "tab-dyn".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            origin: RemoteGrantOrigin::Feishu {
                conversation_id: "feishu:oc_dyn".into(),
                chat_id: "oc_dyn".into(),
            },
            queue_on_grant: true,
            created_at: now,
            expires_at: now + crate::peer_tauri::bridge::ORIGIN_TTL,
        },
    );

    // 2) 活跃期必须透传给 PeerBridge::lookup_grant_origin，且严格按 (device_id, grant_id) 隔离
    assert_eq!(
        dyn_bridge.lookup_grant_origin(peer_b, "g-dyn-1"),
        Some(TrackedGrantOriginSnapshot {
            grant_id: "g-dyn-1".into(),
            device_id: peer_b.into(),
            pane_id: "tab-dyn".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            origin: RemoteGrantOrigin::Feishu {
                conversation_id: "feishu:oc_dyn".into(),
                chat_id: "oc_dyn".into(),
            },
        })
    );
    assert!(dyn_bridge.lookup_grant_origin(peer_c, "g-dyn-1").is_none());
    assert!(dyn_bridge
        .lookup_grant_origin(peer_b, "g-missing")
        .is_none());

    // 3) 停机卸载后重新返回 None
    stop_inner(&remote.inner, fx.app.handle()).await;
    assert!(dyn_bridge.lookup_grant_origin(peer_b, "g-dyn-1").is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn spa_guarded_client_blocks_when_aborted_or_spa_revoked_without_calling_inner() {
    struct CountingClient {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl LLMClient for CountingClient {
        async fn stream_chat(
            &self,
            _request: kaya_core::llm::client::ChatRequest,
            _abort: watch::Receiver<bool>,
        ) -> Result<
            std::pin::Pin<
                Box<
                    dyn futures::Stream<
                            Item = Result<
                                kaya_core::llm::types::StreamEvent,
                                kaya_core::llm::client::LlmError,
                            >,
                        > + Send,
                >,
            >,
            kaya_core::llm::client::LlmError,
        > {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(kaya_core::llm::client::LlmError::Api(
                "unexpected_inner_call".into(),
            ))
        }
    }

    let make_req = || kaya_core::llm::client::ChatRequest {
        model: "test-model".into(),
        messages: vec![],
        tools: vec![],
        reasoning_model: None,
        thinking_enabled: false,
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let spa_alive = Arc::new(AtomicBool::new(true));
    let spa_flag = spa_alive.clone();
    let client = SpaGuardedClient {
        inner: Arc::new(CountingClient {
            calls: calls.clone(),
        }),
        spa_guard: Some(Arc::new(move || spa_flag.load(Ordering::SeqCst))),
        session_ticket: Arc::new(SessionRevocationTicket::always_live()),
        before_first_request_hook: None,
    };

    // 1) abort=true -> 立即返回 FinishReason::Aborted 流，零调 inner
    {
        use futures::StreamExt;
        use kaya_core::llm::types::{FinishReason, StreamEvent};

        let (_abort_tx1, abort_rx1) = watch::channel(true);
        let stream1 = client
            .stream_chat(make_req(), abort_rx1)
            .await
            .expect("aborted call must yield FinishReason::Aborted stream");
        let items: Vec<_> = stream1.collect().await;
        assert_eq!(items.len(), 1);
        assert!(
            matches!(
                &items[0],
                Ok(StreamEvent::Finish {
                    finish_reason: FinishReason::Aborted,
                    usage: None,
                    ..
                })
            ),
            "expected FinishReason::Aborted, got {items:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    // 2) spa_guard=false -> 立即返回 remote_spa_revoked，零调 inner
    spa_alive.store(false, Ordering::SeqCst);
    let (_abort_tx2, abort_rx2) = watch::channel(false);
    let err2 = match client.stream_chat(make_req(), abort_rx2).await {
        Ok(_) => panic!("revoked spa call must error"),
        Err(e) => e,
    };
    assert!(
        matches!(err2, kaya_core::llm::client::LlmError::Api(ref msg) if msg == "remote_spa_revoked"),
        "expected remote_spa_revoked, got {err2:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn reconcile_relay_locked_checks_stop_and_logout_before_bumping_epoch_or_publishing() {
    let fx = remote_fixture();
    let remote = RemoteState::new();
    let device_path = device_path_for(&fx.home);
    update_device_at(&device_path, |d| d.spa_enabled = true)
        .await
        .unwrap();

    // 1) 在安装 candidate 前一刻触发 pending_stop：不得递增 runtime_epoch、不得发布 active_bridge / runtime
    let epoch_before_stop = remote.inner.runtime_epoch.load(Ordering::SeqCst);
    let inner_for_hook = remote.inner.clone();
    let hook: BeforeEnsureInboundReturnHook = Arc::new(move || {
        let inner = inner_for_hook.clone();
        Box::pin(async move {
            inner.pending_stop.store(true, Ordering::SeqCst);
        })
    });
    reconcile_relay_internal(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source("ws://127.0.0.1:9/ws")),
            clients: Some(scripted_clients(vec![])),
            peer_sender: Some(Arc::new(FakePeerSender::default())),
            before_install_runtime_hook: Some(hook),
            ..Default::default()
        },
        false,
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        remote.inner.runtime_epoch.load(Ordering::SeqCst),
        epoch_before_stop,
        "pending_stop 拦截安装时绝不得递增 runtime_epoch"
    );
    assert!(
        remote.inner.active_bridge.read().is_none(),
        "pending_stop 拦截安装时绝不得发布 active_bridge"
    );
    assert!(
        remote.inner.runtime.lock().await.is_none(),
        "pending_stop 拦截安装时绝不得写入 runtime"
    );

    // 2) 在安装 candidate 前一刻触发登出（logged_out_epoch 推进）：同样不得递增 runtime_epoch 或发布状态
    let epoch_before_logout = remote.inner.runtime_epoch.load(Ordering::SeqCst);
    let inner_for_logout = remote.inner.clone();
    let logout_hook: BeforeEnsureInboundReturnHook = Arc::new(move || {
        let inner = inner_for_logout.clone();
        Box::pin(async move {
            inner.logged_out_epoch.fetch_add(1, Ordering::SeqCst);
        })
    });
    reconcile_relay_internal(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source("ws://127.0.0.1:9/ws")),
            clients: Some(scripted_clients(vec![])),
            peer_sender: Some(Arc::new(FakePeerSender::default())),
            before_install_runtime_hook: Some(logout_hook),
            ..Default::default()
        },
        false,
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        remote.inner.runtime_epoch.load(Ordering::SeqCst),
        epoch_before_logout,
        "登出拦截安装时绝不得递增 runtime_epoch"
    );
    assert!(remote.inner.active_bridge.read().is_none());
    assert!(remote.inner.runtime.lock().await.is_none());
}

/// 端到端回归锁（R4A #13 / R4B #10 — 跨平台）：
/// 同一 SPA 代次、同一会话连续下发两笔重叠 `chat_send` 时，
/// `DynamicRemoteInbound` 经 `TurnEventSinkFactory` 为每回合分配独立的 `ScopedRemoteTurnSink`：
/// Turn 1 的事件（含 `chat_finished("aborted")`）全部带 `gen=1`，Turn 2 的事件全部带 `gen=2`。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn dynamic_remote_inbound_overlapping_same_epoch_turns_preserve_per_turn_generation() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();

    let relay = MockRelay::start().await;
    let fx = remote_fixture();
    enable_peer_access_on_disk(&fx.home);
    let remote = fx.app.state::<RemoteState>();

    let first_entered = Arc::new(tokio::sync::Notify::new());
    let call_idx = Arc::new(AtomicUsize::new(0));

    struct OverlappingClients {
        call_idx: Arc<AtomicUsize>,
        first_entered: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl LLMClient for OverlappingClients {
        async fn stream_chat(
            &self,
            _request: kaya_core::llm::client::ChatRequest,
            _abort: watch::Receiver<bool>,
        ) -> Result<
            Pin<
                Box<
                    dyn Stream<
                            Item = Result<
                                kaya_core::llm::types::StreamEvent,
                                kaya_core::llm::client::LlmError,
                            >,
                        > + Send,
                >,
            >,
            kaya_core::llm::client::LlmError,
        > {
            let idx = self.call_idx.fetch_add(1, Ordering::SeqCst);
            if idx == 0 {
                let entered = self.first_entered.clone();
                let stream = futures::stream::unfold(0u8, move |step| {
                    let entered = entered.clone();
                    async move {
                        match step {
                            0 => Some((Ok(text("m1", "t1-head")), 1)),
                            1 => {
                                entered.notify_one();
                                std::future::pending::<
                                    Option<(
                                        Result<
                                            kaya_core::llm::types::StreamEvent,
                                            kaya_core::llm::client::LlmError,
                                        >,
                                        u8,
                                    )>,
                                >()
                                .await
                            }
                            _ => None,
                        }
                    }
                });
                Ok(Box::pin(stream))
            } else {
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(text("m2", "t2-clean")),
                    Ok(finish("m2")),
                ])))
            }
        }
    }

    let client: Arc<dyn LLMClient> = Arc::new(OverlappingClients {
        call_idx,
        first_entered: first_entered.clone(),
    });
    let clients: ClientFactory = Arc::new(move |_| client.clone());

    enable_inner(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source(relay.url())),
            clients: Some(clients),
            ..Default::default()
        },
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "ov-turn-1",
        "cmd": "chat_send",
        "args": { "conversation_id": "conv-same-epoch", "user_text": "q1" }
    }));
    first_entered.notified().await;
    relay
        .wait_event(|e| {
            matches!(
                e,
                MockEvent::App(_, f)
                    if f.payload["kind"] == "event"
                        && f.payload["event"]["kind"] == "text_delta"
                        && f.payload["event"]["delta"] == "t1-head"
            )
        })
        .await;

    // 同一 SPA 代次、同一 conv 立即发出第二回合
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "ov-turn-2",
        "cmd": "chat_send",
        "args": { "conversation_id": "conv-same-epoch", "user_text": "q2" }
    }));

    let mut saw_t1_finish = false;
    let mut saw_t2_delta = false;
    let mut saw_t2_finish = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(saw_t1_finish && saw_t2_delta && saw_t2_finish) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for overlapping turns"
        );
        let ev = tokio::time::timeout(remaining, relay.next_event())
            .await
            .expect("relay next_event");
        if let MockEvent::App(_, f) = ev {
            if f.payload["kind"] == "event" {
                let gen = f.payload["generation"].as_u64().unwrap();
                let kind = f.payload["event"]["kind"].as_str().unwrap();
                if kind == "user_message_committed" && f.payload["event"]["content"] == "q2" {
                    assert_eq!(gen, 2);
                } else if kind == "text_delta" && f.payload["event"]["delta"] == "t2-clean" {
                    assert_eq!(gen, 2);
                    saw_t2_delta = true;
                } else if kind == "chat_finished" {
                    match f.payload["event"]["finish_reason"].as_str().unwrap() {
                        "aborted" => {
                            assert_eq!(gen, 1, "Turn 1 aborted 终结必须保持 gen=1");
                            saw_t1_finish = true;
                        }
                        "stop" => {
                            assert_eq!(gen, 2, "Turn 2 stop 终结必须保持 gen=2");
                            saw_t2_finish = true;
                        }
                        other => panic!("unexpected finish_reason: {other}"),
                    }
                }
            }
        }
    }

    stop_inner(&remote.inner, fx.app.handle()).await;
}

/// 端到端乱序完成回归锁（R4A #13 / R4B #10）：
/// 同 SPA 代次、同会话下 Turn 1 阻塞在 `terminal_write` 写入钩子，期间 Turn 2 启动并**先完成**
/// （`chat_finished(stop)` 必须携带 `gen=2`），随后放行 Turn 1 完成工具调用并收尾
/// （`tool_call_completed` 与 `chat_finished(aborted)` 必须携带 `gen=1`）。
#[cfg(unix)]
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn dynamic_remote_inbound_out_of_order_turn_completion_preserves_immutable_generations() {
    use kaya_core::llm::types::StreamEvent;

    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();

    let relay = MockRelay::start().await;
    let (fx, coord_actor) = remote_fixture_with_legacy_coordination().await;
    enable_peer_access_on_disk(&fx.home);
    let llm = fx.app.state::<LLMState>();
    let channel = fx.app.state::<ChannelState>();
    let remote = fx.app.state::<RemoteState>();
    channel.shared_coding_mode().store(true, Ordering::Relaxed);

    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Arc::new(StdMutex::new(entered_tx));
    let release_rx = Arc::new(StdMutex::new(release_rx));
    let write_hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = entered_tx.lock().unwrap().send(());
        let _ = release_rx.lock().unwrap().recv();
    });

    let pane = spawn_fake_agent_pane_for_answer_with_write_hook(
        "kimi-code",
        &llm.terminal_writers,
        &llm.terminal_history,
        b"kimi ready\r\n",
        Some(write_hook),
    );
    kaya_core::llm::control_grants::grant(
        &llm.control_grants,
        &pane.tab_id,
        "kimi-code".into(),
        pane.pid as i32,
    );

    let call_idx = Arc::new(AtomicUsize::new(0));
    let tab_id = pane.tab_id.clone();

    struct OutOfOrderToolClient {
        call_idx: Arc<AtomicUsize>,
        tab_id: String,
    }

    #[async_trait]
    impl LLMClient for OutOfOrderToolClient {
        async fn stream_chat(
            &self,
            _request: kaya_core::llm::client::ChatRequest,
            _abort: watch::Receiver<bool>,
        ) -> Result<
            Pin<
                Box<
                    dyn Stream<
                            Item = Result<
                                kaya_core::llm::types::StreamEvent,
                                kaya_core::llm::client::LlmError,
                            >,
                        > + Send,
                >,
            >,
            kaya_core::llm::client::LlmError,
        > {
            let idx = self.call_idx.fetch_add(1, Ordering::SeqCst);
            if idx == 0 {
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(text("m1", "t1-before-tool")),
                    Ok(StreamEvent::ToolCall {
                        message_id: "m1".into(),
                        tool_call_id: "tc-ooo-1".into(),
                        name: "terminal_write".into(),
                        args: serde_json::json!({
                            "tab_id": self.tab_id,
                            "text": "echo hi"
                        }),
                    }),
                    Ok(StreamEvent::Finish {
                        message_id: "m1".into(),
                        finish_reason: kaya_core::llm::types::FinishReason::ToolCalls,
                        usage: None,
                    }),
                ])))
            } else {
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(text("m2", "t2-finished-first")),
                    Ok(finish("m2")),
                ])))
            }
        }
    }

    let client: Arc<dyn LLMClient> = Arc::new(OutOfOrderToolClient { call_idx, tab_id });
    let clients: ClientFactory = Arc::new(move |_| client.clone());

    enable_inner(
        fx.app.handle(),
        &remote.inner,
        EnableOverrides {
            ticket_source: Some(fake_ticket_source(relay.url())),
            clients: Some(clients),
            ..Default::default()
        },
    )
    .await
    .expect("enable");
    relay
        .wait_event(|e| matches!(e, MockEvent::Hello(..)))
        .await;

    // 1) Turn 1 启动并阻塞在 terminal_write 写入钩子
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "ooo-turn-1",
        "cmd": "chat_send",
        "args": { "conversation_id": "conv-ooo-e2e", "user_text": "run write" }
    }));
    tokio::task::spawn_blocking(move || {
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("Turn 1 must enter terminal_write hook");
    })
    .await
    .unwrap();

    // 2) Turn 2 在同一 SPA 代次、同一会话启动并**先完成**（Turn 1 仍在阻塞中）
    relay.send_app(serde_json::json!({
        "kind": "cmd",
        "cmd_id": "ooo-turn-2",
        "cmd": "chat_send",
        "args": { "conversation_id": "conv-ooo-e2e", "user_text": "quick q2" }
    }));

    let mut saw_t2_delta = false;
    let mut saw_t2_finish = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(saw_t2_delta && saw_t2_finish) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for Turn 2 completion"
        );
        let ev = tokio::time::timeout(remaining, relay.next_event())
            .await
            .expect("relay next_event");
        if let MockEvent::App(_, f) = ev {
            if f.payload["kind"] == "event" {
                let gen = f.payload["generation"].as_u64().unwrap();
                let kind = f.payload["event"]["kind"].as_str().unwrap();
                if kind == "text_delta" && f.payload["event"]["delta"] == "t2-finished-first" {
                    assert_eq!(gen, 2);
                    saw_t2_delta = true;
                } else if kind == "chat_finished" {
                    assert_eq!(
                        f.payload["event"]["finish_reason"], "stop",
                        "Turn 1 尚未放行，首个 chat_finished 必须是 Turn 2 的 stop"
                    );
                    assert_eq!(gen, 2, "Turn 2 先完成绝不能弹出 Turn 1 的 gen=1");
                    saw_t2_finish = true;
                }
            }
        }
    }

    // 3) 放行 Turn 1：迟到的 ToolCallCompleted 与 ChatFinished(aborted) 必须仍携带 gen=1
    release_tx.send(()).unwrap();
    let mut saw_t1_tool_completed = false;
    let mut saw_t1_finish = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(saw_t1_tool_completed && saw_t1_finish) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for Turn 1 unwind");
        let ev = tokio::time::timeout(remaining, relay.next_event())
            .await
            .expect("relay next_event");
        if let MockEvent::App(_, f) = ev {
            if f.payload["kind"] == "event" {
                let gen = f.payload["generation"].as_u64().unwrap();
                let kind = f.payload["event"]["kind"].as_str().unwrap();
                if kind == "tool_call_completed" && f.payload["event"]["tool_call_id"] == "tc-ooo-1"
                {
                    assert_eq!(gen, 1, "Turn 1 迟到的 ToolCallCompleted 必须保持 gen=1");
                    saw_t1_tool_completed = true;
                } else if kind == "chat_finished" {
                    assert_eq!(f.payload["event"]["finish_reason"], "aborted");
                    assert_eq!(gen, 1, "Turn 1 后完成绝不能带 Turn 2 的 gen=2");
                    saw_t1_finish = true;
                }
            }
        }
    }

    stop_inner(&remote.inner, fx.app.handle()).await;
    coord_actor.shutdown().await.unwrap();
}

// ─── PR #223 审查 #6161667009 阻塞项回归测试（C2, #7, #8, #9, #10, #11, #12, #18）───

enum ControlledSendMode {
    Immediate,
    DeferredAck {
        entered: Arc<tokio::sync::Notify>,
        ack_slot: Arc<FastMutex<Option<tokio::sync::oneshot::Sender<Result<(), String>>>>>,
    },
}

struct AckControllingPeerSender {
    mode: FastMutex<ControlledSendMode>,
    wire_sent: StdMutex<Vec<(String, PeerFrameV2)>>,
    purged_all_count: AtomicUsize,
}

impl Default for AckControllingPeerSender {
    fn default() -> Self {
        Self {
            mode: FastMutex::new(ControlledSendMode::Immediate),
            wire_sent: StdMutex::new(Vec::new()),
            purged_all_count: AtomicUsize::new(0),
        }
    }
}

impl AckControllingPeerSender {
    fn arm_deferred_ack(
        &self,
    ) -> (
        Arc<tokio::sync::Notify>,
        Arc<FastMutex<Option<tokio::sync::oneshot::Sender<Result<(), String>>>>>,
    ) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let ack_slot = Arc::new(FastMutex::new(None));
        *self.mode.lock() = ControlledSendMode::DeferredAck {
            entered: entered.clone(),
            ack_slot: ack_slot.clone(),
        };
        (entered, ack_slot)
    }

    fn sent_count(&self) -> usize {
        self.wire_sent.lock().unwrap().len()
    }

    fn clear_sent(&self) {
        self.wire_sent.lock().unwrap().clear();
    }
}

impl PeerSender for AckControllingPeerSender {
    fn send_to(&self, target_device_id: &str, frame: PeerFrameV2) {
        self.wire_sent
            .lock()
            .unwrap()
            .push((target_device_id.to_string(), frame));
    }

    fn send_to_checked(
        &self,
        target_device_id: &str,
        frame: PeerFrameV2,
        guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<(), String> {
        if let Some(ref g) = guard {
            if !g() {
                return Err("pre_send_guard_rejected".to_string());
            }
        }
        self.send_to(target_device_id, frame);
        Ok(())
    }

    fn send_to_checked_acked(
        &self,
        target_device_id: &str,
        frame: PeerFrameV2,
        guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<Option<kaya_core::remote::peer_sender::PeerSendAck>, String> {
        if let Some(ref g) = guard {
            if !g() {
                return Err("pre_send_guard_rejected".to_string());
            }
        }
        let mut mode = self.mode.lock();
        match std::mem::replace(&mut *mode, ControlledSendMode::Immediate) {
            ControlledSendMode::Immediate => {
                drop(mode);
                self.send_to(target_device_id, frame);
                Ok(None)
            }
            ControlledSendMode::DeferredAck { entered, ack_slot } => {
                drop(mode);
                let (tx, rx) = tokio::sync::oneshot::channel();
                *ack_slot.lock() = Some(tx);
                entered.notify_one();
                Ok(Some(rx))
            }
        }
    }

    fn purge_peer_queued_all(&self) {
        self.purged_all_count.fetch_add(1, Ordering::SeqCst);
    }
}

async fn mount_c2_runtime_for_test(
    fx: &RemoteFixture,
    remote: &RemoteState,
    self_id: &str,
    peer_b: &str,
    sender: Arc<AckControllingPeerSender>,
) -> (
    Arc<crate::peer_tauri::bridge::PeerBridge>,
    Arc<SessionRevocationTicket>,
    Arc<SpaDownlinkQueue>,
    Arc<AtomicBool>,
    Arc<AtomicU64>,
    Arc<FastMutex<watch::Sender<bool>>>,
    watch::Receiver<bool>,
    Arc<RelayTransport>,
) {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (transport_shutdown_tx, transport_shutdown_rx) = watch::channel(true);
    let token_provider: TokenProvider =
        Arc::new(|_| Box::pin(async { Ok("offline-ticket".to_string()) }));
    let relay_cfg = RelayTransportConfig::new(
        "ws://127.0.0.1:9/ws".to_string(),
        self_id.to_string(),
        "本机".to_string(),
        env!("CARGO_PKG_VERSION").to_string(),
        token_provider,
    );
    let (relay_transport, _sup_join) = RelayTransport::start(relay_cfg, transport_shutdown_rx);
    let relay_transport = Arc::new(relay_transport);
    let transport: Arc<dyn RemoteTransport> = relay_transport.clone();
    let sessions_path = sessions_path_for(&fx.home);
    if let Some(parent) = sessions_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let sessions = Arc::new(Mutex::new(SessionMap::load(sessions_path).await));
    let llm = fx.app.state::<LLMState>();
    let pty = fx.app.state::<PtyState>();
    let logout_epoch = remote.inner.logged_out_epoch.load(Ordering::SeqCst);
    let session_ticket = Arc::new(SessionRevocationTicket::new(
        remote.inner.logged_out_epoch.clone(),
        logout_epoch,
    ));
    let assembled = crate::peer_tauri::assemble_with_sender_and_ticket(
        fx.app.handle(),
        sender.clone(),
        &transport,
        remote.inner.peer.clone(),
        &llm,
        &pty,
        self_id,
        device_path_for(&fx.home),
        "本机",
        session_ticket.clone(),
    );
    let agent_sink: Arc<dyn AgentStatusSink> = Arc::new(RecordingAgentStatusSink::default());
    let peer_sink_dyn: Arc<dyn AgentStatusSink> = assembled.sink;
    fx.registry.register("remote", agent_sink.clone());
    fx.registry.register("peer_agent", peer_sink_dyn.clone());
    let spa_enabled = Arc::new(AtomicBool::new(true));
    let spa_epoch = Arc::new(AtomicU64::new(1));
    let (spa_shutdown_tx, _) = watch::channel(false);
    let spa_shutdown = Arc::new(FastMutex::new(spa_shutdown_tx));
    let spa_downlink_queue = test_spa_queue();
    let epoch = remote.inner.runtime_epoch.fetch_add(1, Ordering::SeqCst) + 1;

    remote.inner.peer.registry.upsert_hello(
        peer_b,
        &PeerHelloV2 {
            device_name: "Peer B".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );

    let bridge = assembled.bridge.clone();
    let handle = RemoteRuntime {
        epoch,
        session_ticket: session_ticket.clone(),
        shutdown: shutdown_tx,
        transport_shutdown: transport_shutdown_tx,
        shutdown_rx: shutdown_rx.clone(),
        relay: relay_transport.clone(),
        transport: transport.clone(),
        status_rx: transport.status(),
        spa_enabled: spa_enabled.clone(),
        peer_enabled: Arc::new(AtomicBool::new(true)),
        spa_epoch: spa_epoch.clone(),
        spa_shutdown: spa_shutdown.clone(),
        spa_cached: Arc::new(FastMutex::new(None)),
        spa_downlink_queue: spa_downlink_queue.clone(),
        generations: Arc::new(GenerationRegistry::new()),
        sessions,
        abort_flags: llm.abort_flags.clone(),
        sink_registry: fx.registry.clone(),
        agent_sink,
        peer_sink_dyn,
        peer_reconcile: Arc::new(|| {}),
        peer_push_status: Arc::new(|_| {}),
        peer_sender: sender,
        peer_bridge: assembled.bridge,
        peer_node_deps: assembled.node_deps,
        peer_shared: remote.inner.peer.clone(),
        peer_self_device_id: self_id.to_string(),
    };
    let revoker = revoker_from_runtime(&handle);
    *remote.inner.active_revoker.lock() = Some(revoker);
    *remote.inner.active_bridge.write() = Some(bridge.clone());
    *remote.inner.runtime.lock().await = Some(handle);
    (
        bridge,
        session_ticket,
        spa_downlink_queue,
        spa_enabled,
        spa_epoch,
        spa_shutdown,
        shutdown_rx,
        relay_transport,
    )
}

fn c2_remote_target(peer_b: &str) -> kaya_core::remote::peer_agent_access::RemoteAgentEntry {
    kaya_core::remote::peer_agent_access::RemoteAgentEntry {
        device_id: peer_b.to_string(),
        device_name: "Peer B".into(),
        pane_id: "tab-c2".into(),
        agent_id: "kimi-code".into(),
        generation: "100:1".into(),
        state: kaya_core::agents::state_registry::AgentRunState::Waiting,
        access_mode: kaya_core::remote::peer_protocol::PeerAccessMode::Control,
        excerpt: "Confirm?".into(),
        cwd: None,
        project: None,
        repo_key: None,
        git_branch: None,
        instance_number: Some(1),
        options: vec![],
        waiting_token: Some("wt-1".into()),
        status: None,
        native_observation: None,
        state_projection: None,
        updated_at_ms: 1,
    }
}

/// 回归锁（C2）：登出/切号遇 `inner.runtime` 锁忙时，`stop_and_clear_sync` 绝不阻塞在 `runtime` 锁上，
/// 而是通过叶锁 `active_revoker` 立即同步吊销 `SessionRevocationTicket`、清理前置与传输队列、触发 shutdown；
/// 在 `_hold_rt` 仍被持有的窗口内，5 类路径（Peer read / write / menu / grant 与 SPA 全链路）全部严格拦截：
/// - `start_send` 之前被拒/失败 -> `StaleInstance` + 0 字节离机 + 预留清理；
/// - `start_send` 之后遭遇登出 -> 强制返回 `Ambiguous`。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn c2_logout_while_runtime_lock_held_immediately_revokes_all_peer_and_spa_paths() {
    use kaya_core::remote::peer_agent_access::{
        RemoteAgentBridge, RemoteGrantOrigin, RemoteWriteInput,
    };
    use kaya_core::remote::peer_protocol::PeerErrorCode;

    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();

    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    let self_id = new_ulid();
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let target = c2_remote_target(peer_b);

    // ─── Part 1: 持住 inner.runtime 锁触发 stop_and_clear_sync，验证 5 类路径立即零发帧/零写入 ───
    {
        let sender = Arc::new(AckControllingPeerSender::default());
        let (bridge, ticket, spa_queue, spa_enabled, spa_epoch, spa_shutdown, shutdown_rx, _relay) =
            mount_c2_runtime_for_test(&fx, &remote, &self_id, peer_b, sender.clone()).await;

        let spa_rx_1 = spa_shutdown.lock().subscribe();
        let queue_dl_gen = QueueDownlink::for_generation(
            spa_queue.clone(),
            1,
            spa_rx_1.clone(),
            spa_enabled.clone(),
            spa_epoch.clone(),
            shutdown_rx.clone(),
            ticket.clone(),
        );
        let queue_dl_dyn = QueueDownlink::dynamic(
            spa_queue.clone(),
            spa_enabled.clone(),
            spa_epoch.clone(),
            spa_shutdown.clone(),
            shutdown_rx.clone(),
            ticket.clone(),
        );
        let multiplex = RemoteTurnMultiplexSink::new(
            spa_queue.clone(),
            Arc::new(GenerationRegistry::new()),
            1,
            spa_rx_1,
            spa_enabled.clone(),
            spa_epoch.clone(),
            shutdown_rx.clone(),
            ticket.clone(),
        );
        // 登出前经 build_turn_sink 拿到桌面 RemoteEventSink，并提前塞入一帧到前置队列以验清理。
        let turn_sink = remote
            .build_turn_sink("conv-c2-turn")
            .await
            .expect("登出前应成功构建 turn sink");
        queue_dl_gen
            .send_frame(serde_json::json!({ "kind": "ack", "cmd_id": "pre-logout-queued" }));
        assert_eq!(spa_queue.len(), 1);

        let recording_downlink = Arc::new(RecordingDownlink::default());
        let llm = fx.app.state::<LLMState>();
        let sessions_path = sessions_path_for(&fx.home);
        let inbound = DynamicRemoteInbound {
            app: fx.app.handle().clone(),
            device_id: self_id.clone(),
            device_path: device_path_for(&fx.home),
            fallback_device_name: "本机".into(),
            session_ticket: ticket.clone(),
            spa_enabled: spa_enabled.clone(),
            spa_epoch: spa_epoch.clone(),
            spa_shutdown: spa_shutdown.clone(),
            sessions: Arc::new(Mutex::new(SessionMap::load(sessions_path).await)),
            conversations: llm.conversations.clone(),
            dedup: Arc::new(Mutex::new(MsgIdDedup::new(64))),
            abort_flags: llm.abort_flags.clone(),
            generations: Arc::new(GenerationRegistry::new()),
            downlink_queue: spa_queue.clone(),
            downlink_override: Some(recording_downlink.clone()),
            pty_control: None,
            agent_control_override: None,
            snapshot_source: None,
            sessions_source: None,
            shutdown: shutdown_rx.clone(),
            clients_override: Some(scripted_clients(vec![])),
            cached: Arc::new(FastMutex::new(None)),
            before_ensure_inbound_return_hook: None,
            before_byok_cache_hit_hook: None,
            before_first_request_hook: None,
            byok_pre_send_hook: None,
            key_store_factory: None,
            oauth_lookup: None,
        };

        let pty_history = kaya_core::pty::new_terminal_history_store();
        let pty_writers = kaya_core::pty::TerminalWriterStore::new();
        let pty_written = Arc::new(StdMutex::new(Vec::<u8>::new()));
        struct VecWriter(Arc<StdMutex<Vec<u8>>>);
        impl std::io::Write for VecWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let domain = kaya_core::pty::PaneWriteDomain::new();
        pty_writers.insert(
            "tab-c2-pty".into(),
            kaya_core::pty::writer_store::WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(Box::new(VecWriter(
                    pty_written.clone(),
                )))),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: kaya_core::pty::writer_store::FgDetectFd::for_test(),
                domain,
            },
        );
        let watcher_ctrl = WatcherAgentControl {
            history: pty_history,
            writers: pty_writers,
            spa_enabled: spa_enabled.clone(),
            spa_epoch: spa_epoch.clone(),
            spa_shutdown: spa_shutdown.clone(),
            shutdown: shutdown_rx.clone(),
            session_ticket: ticket.clone(),
            bound_generation: None,
            before_write_fence_lock_hook: None,
        };

        // 锁住 inner.runtime 模拟锁忙，同步调用 stop_and_clear_sync
        let hold_rt = remote.inner.runtime.lock().await;
        remote.stop_and_clear_sync(fx.app.handle());

        // 在 hold_rt 仍被持有期间，立刻验证同步撤权全部生效：
        assert!(!ticket.is_live(), "session_ticket 必须在锁忙时立即吊销");
        assert!(*shutdown_rx.borrow(), "shutdown_tx 必须在锁忙时立即翻转");
        assert!(
            remote.inner.active_bridge.read().is_none(),
            "active_bridge 必须同步清空"
        );
        assert_eq!(spa_queue.len(), 0, "SPA 前置队列必须在锁忙时同步清空");
        assert_eq!(spa_queue.bytes(), 0);
        assert!(
            sender.purged_all_count.load(Ordering::SeqCst) >= 1,
            "peer 出站队列必须在锁忙时同步 purge_peer_queued_all"
        );
        assert_eq!(fx.registry.len(), 0, "watcher sinks 必须同步摘除");

        // (1) Peer read -> StaleInstance + 0 帧
        assert_eq!(
            bridge.read_screen(&target, Some(8), true).await.err(),
            Some(PeerErrorCode::StaleInstance)
        );
        assert_eq!(
            bridge.read_report(&target, Some(8), true).await.err(),
            Some(PeerErrorCode::StaleInstance)
        );

        // (2a) Peer write (post-logout) -> StaleInstance + 0 帧 + 0 reservation
        let write_input = RemoteWriteInput {
            text: Some("hello".into()),
            key: None,
            submit: true,
            queue_on_grant: true,
            origin: RemoteGrantOrigin::Desktop {
                conversation_id: "conv-c2".into(),
            },
        };
        assert_eq!(
            bridge.write_input(&target, write_input.clone()).await.err(),
            Some(PeerErrorCode::StaleInstance)
        );
        assert!(remote
            .inner
            .peer
            .grant_origins
            .lock()
            .reservations
            .is_empty());

        // (3a) Peer menu (post-logout) -> StaleInstance + 0 帧
        assert_eq!(
            bridge
                .answer_menu(&target, "1".to_string(), "wt-1".to_string())
                .await
                .err(),
            Some(PeerErrorCode::StaleInstance)
        );

        // (4) Peer grant (approved=true 与 approved=false 双路径) -> 均拒绝 + 0 帧
        assert!(bridge
            .send_grant_decision(peer_b, "g-c2-t", "tab-c2", "kimi-code", "100:1", true)
            .await
            .is_err());
        assert!(bridge
            .send_grant_decision(peer_b, "g-c2-f", "tab-c2", "kimi-code", "100:1", false)
            .await
            .is_err());
        assert_eq!(
            sender.sent_count(),
            0,
            "登出后 4 类 Peer 调用在 runtime 锁忙期间绝不得发出任何帧"
        );

        // (5) SPA 全路径：DynamicRemoteInbound / WatcherAgentControl / QueueDownlink / Multiplex / RemoteEventSink
        inbound
            .dispatch(&AppFrame {
                v: PROTOCOL_VERSION,
                target_device_id: None,
                from_device_id: None,
                from_client_id: Some("spa-c2".into()),
                payload: serde_json::json!({ "kind": "cmd", "cmd_id": "c2-ping", "cmd": "ping" }),
            })
            .await;
        assert!(
            recording_downlink.frames.lock().is_empty(),
            "登出后 DynamicRemoteInbound 必须 0 下行回复"
        );

        let ok_val: AgentCommandValidator = Arc::new(|| Ok(()));
        assert!(watcher_ctrl
            .agent_command_validated("tab-c2-pty", "/help", "kimi-code", None, ok_val.clone())
            .await
            .is_err());
        assert!(watcher_ctrl
            .interaction_answer_validated("tab-c2-pty", "1", ok_val)
            .await
            .is_err());
        assert!(
            pty_written.lock().unwrap().is_empty(),
            "登出后 WatcherAgentControl 必须 0 字节写入 PTY"
        );

        queue_dl_gen.send_frame(serde_json::json!({ "kind": "ack", "cmd_id": "post-logout-gen" }));
        queue_dl_dyn.send_frame(serde_json::json!({ "kind": "ack", "cmd_id": "post-logout-dyn" }));
        multiplex.emit(committed("conv-c2", "blocked"));
        multiplex.emit(delta("conv-c2", "blocked"));
        turn_sink.emit(committed("conv-c2-turn", "blocked"));
        turn_sink.emit(delta("conv-c2-turn", "blocked"));
        assert_eq!(spa_queue.len(), 0, "登出后所有 SPA 下行入口必须 0 入队");

        drop(hold_rt);
        wait_until("等待 C2 Part 1 后台 teardown 完成", || {
            remote.inner.in_flight_teardowns.load(Ordering::SeqCst) == 0
        })
        .await;
    }

    // ─── Part 2: 在途 write_input 与 answer_menu 的 pre-start_send vs post-start_send 语义 ───
    let make_write_input = || RemoteWriteInput {
        text: Some("run test".into()),
        key: None,
        submit: true,
        queue_on_grant: true,
        origin: RemoteGrantOrigin::Desktop {
            conversation_id: "conv-c2-inflight".into(),
        },
    };

    // (2b-1) write_input 在 poll_ready 阻塞时登出，guard 拒绝（pre_send_guard_rejected）-> StaleInstance + 0 帧 + 清理 reservation
    {
        let sender = Arc::new(AckControllingPeerSender::default());
        let (bridge, ..) =
            mount_c2_runtime_for_test(&fx, &remote, &self_id, peer_b, sender.clone()).await;
        let (entered, ack_slot) = sender.arm_deferred_ack();

        let bridge_task = bridge.clone();
        let target_task = target.clone();
        let input_task = make_write_input();
        let join =
            tokio::spawn(async move { bridge_task.write_input(&target_task, input_task).await });
        entered.notified().await;

        let hold_rt = remote.inner.runtime.lock().await;
        remote.stop_and_clear_sync(fx.app.handle());
        ack_slot
            .lock()
            .take()
            .unwrap()
            .send(Err("pre_send_guard_rejected".into()))
            .unwrap();

        let res = join.await.unwrap();
        assert_eq!(
            res.err(),
            Some(PeerErrorCode::StaleInstance),
            "write_input 在 start_send 前被 guard 拒绝必须返 StaleInstance 而非 Ambiguous"
        );
        assert_eq!(sender.sent_count(), 0);
        assert!(remote
            .inner
            .peer
            .grant_origins
            .lock()
            .reservations
            .is_empty());

        drop(hold_rt);
        wait_until("等待 teardown", || {
            remote.inner.in_flight_teardowns.load(Ordering::SeqCst) == 0
        })
        .await;
    }

    // (2b-2) write_input 在 poll_ready 失败（pre_start_send_failed）-> StaleInstance + 0 帧
    {
        let sender = Arc::new(AckControllingPeerSender::default());
        let (bridge, ..) =
            mount_c2_runtime_for_test(&fx, &remote, &self_id, peer_b, sender.clone()).await;
        let (entered, ack_slot) = sender.arm_deferred_ack();

        let bridge_task = bridge.clone();
        let target_task = target.clone();
        let input_task = make_write_input();
        let join =
            tokio::spawn(async move { bridge_task.write_input(&target_task, input_task).await });
        entered.notified().await;

        let hold_rt = remote.inner.runtime.lock().await;
        remote.stop_and_clear_sync(fx.app.handle());
        ack_slot
            .lock()
            .take()
            .unwrap()
            .send(Err(
                "pre_start_send_failed: relay app 帧发送失败: broken pipe".into(),
            ))
            .unwrap();

        assert_eq!(
            join.await.unwrap().err(),
            Some(PeerErrorCode::StaleInstance)
        );
        assert_eq!(sender.sent_count(), 0);
        assert!(remote
            .inner
            .peer
            .grant_origins
            .lock()
            .reservations
            .is_empty());

        drop(hold_rt);
        wait_until("等待 teardown", || {
            remote.inner.in_flight_teardowns.load(Ordering::SeqCst) == 0
        })
        .await;
    }

    // (2c-1) write_input 已过 start_send（ack Ok(())）遇登出 -> 强制 Ambiguous
    // (2c-2) write_input 已过 start_send（post_start_send_failed）遇登出 -> 强制 Ambiguous
    for ack_result in [
        Ok(()),
        Err("post_start_send_failed: relay app 帧发送超时(10s)".to_string()),
    ] {
        let sender = Arc::new(AckControllingPeerSender::default());
        let (bridge, ..) =
            mount_c2_runtime_for_test(&fx, &remote, &self_id, peer_b, sender.clone()).await;
        let (entered, ack_slot) = sender.arm_deferred_ack();

        let bridge_task = bridge.clone();
        let target_task = target.clone();
        let input_task = make_write_input();
        let join =
            tokio::spawn(async move { bridge_task.write_input(&target_task, input_task).await });
        entered.notified().await;

        let hold_rt = remote.inner.runtime.lock().await;
        remote.stop_and_clear_sync(fx.app.handle());
        ack_slot.lock().take().unwrap().send(ack_result).unwrap();

        assert_eq!(
            join.await.unwrap().err(),
            Some(PeerErrorCode::Ambiguous),
            "write_input 一旦跨过 start_send 后登出必须报 Ambiguous"
        );

        drop(hold_rt);
        wait_until("等待 teardown", || {
            remote.inner.in_flight_teardowns.load(Ordering::SeqCst) == 0
        })
        .await;
    }

    // (3b) answer_menu 在 poll_ready 阶段遇登出（pre_send_guard_rejected / pre_start_send_failed）-> StaleInstance + 0 帧
    for pre_err in [
        "pre_send_guard_rejected",
        "pre_start_send_failed: relay app 帧发送超时(10s)",
    ] {
        let sender = Arc::new(AckControllingPeerSender::default());
        let (bridge, ..) =
            mount_c2_runtime_for_test(&fx, &remote, &self_id, peer_b, sender.clone()).await;
        let (entered, ack_slot) = sender.arm_deferred_ack();

        let bridge_task = bridge.clone();
        let target_task = target.clone();
        let join = tokio::spawn(async move {
            bridge_task
                .answer_menu(&target_task, "1".to_string(), "wt-1".to_string())
                .await
        });
        entered.notified().await;

        let hold_rt = remote.inner.runtime.lock().await;
        remote.stop_and_clear_sync(fx.app.handle());
        ack_slot
            .lock()
            .take()
            .unwrap()
            .send(Err(pre_err.into()))
            .unwrap();

        assert_eq!(
            join.await.unwrap().err(),
            Some(PeerErrorCode::StaleInstance),
            "answer_menu 在 start_send 前被拒/失败必须返 StaleInstance"
        );
        assert_eq!(sender.sent_count(), 0);

        drop(hold_rt);
        wait_until("等待 teardown", || {
            remote.inner.in_flight_teardowns.load(Ordering::SeqCst) == 0
        })
        .await;
    }

    // (3c) answer_menu 已过 start_send（Ok(()) / post_start_send_failed）遇登出 -> 强制 Ambiguous
    for ack_result in [
        Ok(()),
        Err("post_start_send_failed: relay app 帧发送失败: eof".to_string()),
    ] {
        let sender = Arc::new(AckControllingPeerSender::default());
        let (bridge, ..) =
            mount_c2_runtime_for_test(&fx, &remote, &self_id, peer_b, sender.clone()).await;
        let (entered, ack_slot) = sender.arm_deferred_ack();

        let bridge_task = bridge.clone();
        let target_task = target.clone();
        let join = tokio::spawn(async move {
            bridge_task
                .answer_menu(&target_task, "1".to_string(), "wt-1".to_string())
                .await
        });
        entered.notified().await;

        let hold_rt = remote.inner.runtime.lock().await;
        remote.stop_and_clear_sync(fx.app.handle());
        ack_slot.lock().take().unwrap().send(ack_result).unwrap();

        assert_eq!(
            join.await.unwrap().err(),
            Some(PeerErrorCode::Ambiguous),
            "answer_menu 一旦跨过 start_send 后登出必须报 Ambiguous"
        );

        drop(hold_rt);
        wait_until("等待 teardown", || {
            remote.inner.in_flight_teardowns.load(Ordering::SeqCst) == 0
        })
        .await;
    }
}

/// 回归锁（#18 Bridge 钩子）：验证 `RemoteAgentBridge::check_grant_decision_paid_access` 与
/// `try_send_grant_decision_sync` 在 `PeerBridge` 与 `DynamicRemoteBridge` 上的权限门控、
/// 同步组合守卫（`session_ticket && extra_guard`）及离线/撤销处理。
#[tokio::test(flavor = "current_thread")]
async fn peer_bridge_and_dynamic_bridge_grant_decision_paid_gate_and_sync_send_hooks() {
    let _fx = remote_fixture();
    let remote = RemoteState::new();
    let dyn_bridge = remote.dynamic_bridge();
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    // 1. 未挂载活跃桥时：paid check 返回 Err，sync send 明确 fail-closed 返回 Some(Err)
    assert!(dyn_bridge
        .check_grant_decision_paid_access(true)
        .await
        .is_err());
    assert!(matches!(
        dyn_bridge.try_send_grant_decision_sync(
            peer_b,
            "g1",
            "tab-1",
            "kimi-code",
            "1:1",
            true,
            None
        ),
        Some(Err(_))
    ));

    // 2. 挂载带有可控 paid_gate 与 session_ticket 的 PeerBridge
    let sender = Arc::new(AckControllingPeerSender::default());
    let paid_ok = Arc::new(AtomicBool::new(false));
    let paid_flag = paid_ok.clone();
    let paid_gate: crate::peer_tauri::bridge::PaidAccessGate = Arc::new(move || {
        let allow = paid_flag.load(Ordering::SeqCst);
        Box::pin(async move {
            if allow {
                Ok(())
            } else {
                Err("entitlement: paid required".into())
            }
        })
    });
    let ticket = Arc::new(SessionRevocationTicket::always_live());
    remote.inner.peer.registry.upsert_hello(
        peer_b,
        &PeerHelloV2 {
            device_name: "Peer B".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    let bridge = Arc::new(
        crate::peer_tauri::bridge::PeerBridge::with_paid_gate(
            new_ulid(),
            remote.inner.peer.clone(),
            sender.clone(),
            paid_gate,
        )
        .with_session_ticket(ticket.clone()),
    );
    *remote.inner.active_bridge.write() = Some(bridge.clone());

    // 付费门：approved=true 必须核验 paid_gate；approved=false 始终放行（拒绝授权不受订阅过期阻断）
    assert!(dyn_bridge
        .check_grant_decision_paid_access(true)
        .await
        .is_err());
    assert!(dyn_bridge
        .check_grant_decision_paid_access(false)
        .await
        .is_ok());
    paid_ok.store(true, Ordering::SeqCst);
    assert!(dyn_bridge
        .check_grant_decision_paid_access(true)
        .await
        .is_ok());

    // extra_guard 返回 false -> 同步拒绝且零发帧
    let reject_guard: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| false);
    let r_reject = dyn_bridge
        .try_send_grant_decision_sync(
            peer_b,
            "g-rej",
            "tab-1",
            "kimi-code",
            "1:1",
            true,
            Some(reject_guard),
        )
        .expect("mounted bridge returns Some");
    assert!(r_reject.is_err());
    assert_eq!(sender.sent_count(), 0);

    // 存活 + extra_guard=true -> 同步发出精确 GrantDecision 帧
    let allow_guard: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| true);
    let r_ok = dyn_bridge
        .try_send_grant_decision_sync(
            peer_b,
            "g-ok",
            "tab-1",
            "kimi-code",
            "1:1",
            true,
            Some(allow_guard.clone()),
        )
        .expect("mounted bridge returns Some");
    assert!(r_ok.is_ok());
    assert_eq!(sender.sent_count(), 1);
    sender.clear_sent();

    // 票据撤销后 -> 即使 extra_guard=true 且 approved=false 也必须同步拒绝且零发帧
    ticket.revoke();
    assert!(dyn_bridge
        .try_send_grant_decision_sync(
            peer_b,
            "g-rev-t",
            "tab-1",
            "kimi-code",
            "1:1",
            true,
            Some(allow_guard.clone()),
        )
        .unwrap()
        .is_err());
    assert!(dyn_bridge
        .try_send_grant_decision_sync(
            peer_b,
            "g-rev-f",
            "tab-1",
            "kimi-code",
            "1:1",
            false,
            Some(allow_guard),
        )
        .unwrap()
        .is_err());
    assert_eq!(sender.sent_count(), 0);
}

/// 回归锁（#7）：Bye 250ms 总预算自 `prepare_stop_handle` 提交 Bye 时刻起算，
/// 且 `finish_stop_handle` 将 `abort_remote_channel_turns` 与 `finish_shutdown_byes_until`
/// 并发 `tokio::join!` 执行，保证 `sessions` 锁争用绝不把 `transport_shutdown` 推迟过 `t0 + 250ms`。
#[tokio::test(start_paused = true)]
async fn bye_250ms_budget_starts_at_submission_and_runs_concurrently_with_session_abort() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();

    // Case A：持住 sessions 锁 200ms -> transport_shutdown 在 t0 + 250ms（而非 450ms）精确翻转
    {
        let relay = MockRelay::start().await;
        let fx = remote_fixture();
        let StopHandleFixture {
            fx,
            handle,
            transport_shutdown_rx,
            peer_sender,
            ..
        } = stop_handle_fixture(&relay, fx).await;
        let sessions = handle.sessions.clone();
        let sessions_guard = sessions.lock().await;

        let prepared = prepare_stop_handle(fx.app.handle(), handle);
        // 故意保留 Bye ack 发送端（模拟对端/写线未在 250ms 内回执）
        let _hold_acks = std::mem::take(&mut *peer_sender.writes.lock().unwrap());
        let join = tokio::spawn(finish_stop_handle(prepared));

        tokio::time::advance(Duration::from_millis(200)).await;
        tokio::task::yield_now().await;
        assert!(
            !*transport_shutdown_rx.borrow(),
            "t0 + 200ms 尚未耗尽 250ms 预算"
        );
        drop(sessions_guard);

        tokio::time::advance(Duration::from_millis(49)).await;
        tokio::task::yield_now().await;
        assert!(
            !*transport_shutdown_rx.borrow(),
            "t0 + 249ms 仍应在 Bye 截止时刻之前"
        );

        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert!(
            *transport_shutdown_rx.borrow(),
            "transport_shutdown 必须在 t0 + 250ms 精确翻转，绝不能漂移到 450ms"
        );
        join.await.unwrap();
    }

    // Case B：持住 sessions 锁 1000ms -> transport_shutdown 在锁仍持有时已于 t0 + 250ms 翻转；
    // 释放锁后 finish_stop_handle 干净退出且正确 abort 远端在途回合。
    {
        let relay = MockRelay::start().await;
        let fx = remote_fixture();
        let StopHandleFixture {
            fx,
            handle,
            transport_shutdown_rx,
            peer_sender,
            ..
        } = stop_handle_fixture(&relay, fx).await;
        let sessions = handle.sessions.clone();
        let abort_flags = handle.abort_flags.clone();
        let (abort_tx, abort_rx) = watch::channel(false);
        abort_flags
            .lock()
            .await
            .insert("conv-remote-7b".into(), Arc::new(abort_tx));
        sessions
            .lock()
            .await
            .put("remote:conv-remote-7b", "conv-remote-7b".into());

        let sessions_guard = sessions.lock().await;
        let prepared = prepare_stop_handle(fx.app.handle(), handle);
        let _hold_acks = std::mem::take(&mut *peer_sender.writes.lock().unwrap());
        let join = tokio::spawn(finish_stop_handle(prepared));

        tokio::time::advance(Duration::from_millis(250)).await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(
            *transport_shutdown_rx.borrow(),
            "即使 sessions 锁仍被持住，transport_shutdown 也必须在 t0 + 250ms 翻转"
        );
        assert!(
            !join.is_finished(),
            "sessions 锁未释放前 finish_stop_handle 仍在等待 abort_remote_channel_turns"
        );

        tokio::time::advance(Duration::from_millis(750)).await;
        drop(sessions_guard);
        join.await.unwrap();
        assert!(
            *abort_rx.borrow(),
            "释放 sessions 锁后必须完成远端会话 abort 并干净退出"
        );
    }
}

/// 回归锁（#8）：`reconcile_relay_locked` 先完成旧 runtime 的 `stop_inner`，再被动构造候选并
/// 经最终原子提交检查后才启动网络与注册 sink。旧 runtime 阻塞在 `stop_inner` 期间，并发触发
/// `remote_disable_inner` 或 `stop_and_clear_sync`，候选绝不得对外发任何 `Hello`/SPA 帧或残留 sink。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn reconcile_candidate_does_not_leak_network_sinks_or_inbound_while_stopping_old_runtime() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();

    // Case A：stop_inner 阻塞于旧 sessions 锁期间触发并发 remote_disable_inner（peers.enabled = false）
    {
        let relay = MockRelay::start().await;
        let fx = remote_fixture();
        let remote = fx.app.state::<RemoteState>();
        let self_id = ensure_device_at(&device_path_for(&fx.home))
            .await
            .unwrap()
            .device_id;
        update_device_at(&device_path_for(&fx.home), |d| d.spa_enabled = true)
            .await
            .unwrap();

        let (old_handle, _sender, old_sessions, _old_rx) =
            build_offline_runtime_for_test(&fx, &remote, &self_id, true, 1).await;
        let old_revoker = revoker_from_runtime(&old_handle);
        *remote.inner.active_revoker.lock() = Some(old_revoker);
        *remote.inner.active_bridge.write() = Some(old_handle.peer_bridge.clone());
        *remote.inner.runtime.lock().await = Some(old_handle);

        let old_sessions_guard = old_sessions.lock().await;
        let app_rec = fx.app.handle().clone();
        let inner_rec = remote.inner.clone();
        let relay_url = relay.url().to_string();
        let rec_task = tokio::spawn(async move {
            reconcile_relay_internal(
                &app_rec,
                &inner_rec,
                EnableOverrides {
                    ticket_source: Some(fake_ticket_source(&relay_url)),
                    clients: Some(scripted_clients(vec![])),
                    ..Default::default()
                },
                false,
                true,
            )
            .await
        });

        // 等待 stop_inner 已摘走旧 runtime 并阻塞在 finish_stop_handle(old_sessions_guard)
        wait_until("reconcile 进入 stop_inner 并摘除旧 runtime", || {
            remote.inner.runtime.try_lock().is_ok_and(|rt| rt.is_none())
        })
        .await;
        assert_eq!(
            fx.registry.len(),
            0,
            "旧 runtime 阻塞停机期间，候选绝不能提前注册任何 watcher sink"
        );
        assert!(remote.inner.active_bridge.read().is_none());
        relay.expect_no_event(Duration::from_millis(80)).await;

        // 并发发起 remote_disable_inner（不等 starting 锁即可推进 spa_disable_epoch）
        let before_disable_epoch = remote.inner.spa_disable_epoch.load(Ordering::SeqCst);
        let app_dis = fx.app.handle().clone();
        let dis_task = tokio::spawn(async move {
            let remote = app_dis.state::<RemoteState>();
            remote_disable_inner(&remote, &app_dis).await
        });
        wait_until("remote_disable_inner 推进 spa_disable_epoch", || {
            remote.inner.spa_disable_epoch.load(Ordering::SeqCst) > before_disable_epoch
        })
        .await;

        drop(old_sessions_guard);
        rec_task.await.unwrap().expect("reconcile returns Ok");
        dis_task.await.unwrap().expect("disable returns Ok");

        assert!(remote.inner.runtime.lock().await.is_none());
        assert!(remote.inner.active_bridge.read().is_none());
        assert_eq!(fx.registry.len(), 0, "最终不得泄漏任何 watcher sink");
        relay.expect_no_event(Duration::from_millis(120)).await;
    }

    // Case B：stop_inner 阻塞于旧 sessions 锁期间触发并发 stop_and_clear_sync（peers.enabled = true）
    {
        let relay = MockRelay::start().await;
        let fx = remote_fixture();
        enable_peer_access_on_disk(&fx.home);
        let remote = fx.app.state::<RemoteState>();
        let self_id = ensure_device_at(&device_path_for(&fx.home))
            .await
            .unwrap()
            .device_id;
        update_device_at(&device_path_for(&fx.home), |d| d.spa_enabled = true)
            .await
            .unwrap();

        let (old_handle, _sender, old_sessions, _old_rx) =
            build_offline_runtime_for_test(&fx, &remote, &self_id, true, 1).await;
        let old_revoker = revoker_from_runtime(&old_handle);
        *remote.inner.active_revoker.lock() = Some(old_revoker);
        *remote.inner.active_bridge.write() = Some(old_handle.peer_bridge.clone());
        *remote.inner.runtime.lock().await = Some(old_handle);

        let old_sessions_guard = old_sessions.lock().await;
        let app_rec = fx.app.handle().clone();
        let inner_rec = remote.inner.clone();
        let relay_url = relay.url().to_string();
        let rec_task = tokio::spawn(async move {
            reconcile_relay_internal(
                &app_rec,
                &inner_rec,
                EnableOverrides {
                    ticket_source: Some(fake_ticket_source(&relay_url)),
                    clients: Some(scripted_clients(vec![])),
                    ..Default::default()
                },
                false,
                true,
            )
            .await
        });

        wait_until("reconcile 进入 stop_inner 并摘除旧 runtime", || {
            remote.inner.runtime.try_lock().is_ok_and(|rt| rt.is_none())
        })
        .await;
        assert_eq!(fx.registry.len(), 0);
        relay.expect_no_event(Duration::from_millis(80)).await;

        remote.stop_and_clear_sync(fx.app.handle());
        drop(old_sessions_guard);
        rec_task
            .await
            .unwrap()
            .expect("reconcile exits cleanly on logout");
        wait_until("等待登出 teardown 完成", || {
            remote.inner.in_flight_teardowns.load(Ordering::SeqCst) == 0
        })
        .await;

        assert!(remote.inner.runtime.lock().await.is_none());
        assert!(remote.inner.active_bridge.read().is_none());
        assert_eq!(fx.registry.len(), 0);
        relay.expect_no_event(Duration::from_millis(120)).await;
    }
}

/// 回归锁（#9）：验证有界 `SpaDownlinkQueue` 的帧数/字节预算、P2 丢弃与驱逐、P1 合并及 P0 边沿屏障、
/// P0 因果序、3 类关键帧拒收可观测性（队列满 / 超协议上限 / 传输层 `BufferFull` & `FrameTooLarge`）
/// 以及 `purge_revoked` 归零语义。
#[tokio::test(flavor = "current_thread")]
async fn spa_downlink_queue_enforces_bounds_coalescing_p0_order_resync_visibility_and_purge() {
    let live_guard: PreSendGuard = Arc::new(|| true);
    let make_app = |payload: serde_json::Value| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: None,
        from_client_id: None,
        payload,
    };

    // 1. 小预算（max_frames=8, max_bytes=2048）且 forwarder 暂停：
    //    50 条 P2 TextDelta 有界受控；同 tab P1 status_update 就地合并但绝不跨越 P0 waiting 边沿；
    //    P0 grant + ChatFinished 驱逐 P2 并严格保因果序。
    {
        let q = SpaDownlinkQueue::new(8, 2048);
        for i in 0..50 {
            let f = make_app(serde_json::json!({
                "kind": "event",
                "generation": 1,
                "event": {
                    "kind": "text_delta",
                    "conversation_id": "conv-9",
                    "message_id": "m1",
                    "delta": format!("delta-{i:02}"),
                    "ts": i
                }
            }));
            let _ = q.push(f, 1, live_guard.clone());
        }
        assert!(
            q.len() <= 8,
            "帧数必须受 max_frames=8 约束，实际 {}",
            q.len()
        );
        assert!(
            q.bytes() <= 2048,
            "字节数必须受 max_bytes=2048 约束，实际 {}",
            q.bytes()
        );
        assert!(q.p2_dropped() > 0, "50 条 P2 必须触发有界丢弃/驱逐");

        // 清空后再单独精确验证 P1 合并 + P0 waiting 边沿屏障 + P0 grant/ChatFinished 因果序
        q.purge_revoked(None);
        for step in 0..5 {
            let status = make_app(serde_json::json!({
                "kind": "agent_event",
                "tab_id": "tab-1",
                "agent_id": "claude-code",
                "state": "running",
                "status": { "model": format!("m-{step}") }
            }));
            let _ = q.push(status, 1, live_guard.clone());
        }
        assert_eq!(
            q.p1_coalesced(),
            4,
            "同 tab 连续 5 条 status_update 应合并 4 次"
        );
        assert_eq!(q.len(), 1);

        // 写入 P0 waiting 边沿，再发一条 status_update：后者不得越过 waiting 合并前值
        let waiting = make_app(serde_json::json!({
            "kind": "agent_event",
            "tab_id": "tab-1",
            "agent_id": "claude-code",
            "state": "waiting",
            "excerpt": "approve?"
        }));
        assert_eq!(
            q.push(waiting, 1, live_guard.clone()),
            SpaEnqueueOutcome::Enqueued
        );
        let status_after = make_app(serde_json::json!({
            "kind": "agent_event",
            "tab_id": "tab-1",
            "agent_id": "claude-code",
            "state": "running",
            "status": { "model": "after-waiting" }
        }));
        assert_eq!(
            q.push(status_after, 1, live_guard.clone()),
            SpaEnqueueOutcome::Enqueued,
            "waiting 边沿之后的 status_update 不得越过边沿合并"
        );
        assert_eq!(q.p1_coalesced(), 4);

        // 用 P2 塞满剩余 5 槽，再压入 P0 grant + P0 ChatFinished -> 驱逐 P2 且严格保持因果序
        for i in 0..5 {
            let _ = q.push(
                make_app(serde_json::json!({
                    "kind": "event",
                    "generation": 1,
                    "event": {
                        "kind": "text_delta",
                        "conversation_id": "conv-9",
                        "message_id": "m1",
                        "delta": format!("fill-{i}"),
                        "ts": i
                    }
                })),
                1,
                live_guard.clone(),
            );
        }
        let grant_evt = make_app(serde_json::json!({
            "kind": "event",
            "generation": 1,
            "event": LlmEvent::TuiControlGrantRequested {
                conversation_id: "conv-9".into(),
                tab_id: "tab-1".into(),
                agent_id: "claude-code".into(),
                pid: 123,
                ts: 10,
                grant_id: None,
                device_id: None,
                device_name: None,
                generation: None,
                preview: None,
            }
        }));
        let fin_evt = make_app(serde_json::json!({
            "kind": "event",
            "generation": 1,
            "event": finished("conv-9")
        }));
        assert_eq!(
            q.push(grant_evt, 1, live_guard.clone()),
            SpaEnqueueOutcome::Enqueued
        );
        assert_eq!(
            q.push(fin_evt, 1, live_guard.clone()),
            SpaEnqueueOutcome::Enqueued
        );
        assert!(q.len() <= 8);

        let mut drained = Vec::new();
        while let Some(item) = q.try_pop() {
            drained.push(item.frame.payload);
        }
        let pos_status_pre = drained
            .iter()
            .position(|p| p["kind"] == "agent_event" && p["status"]["model"] == "m-4")
            .expect("coalesced latest pre-waiting status");
        let pos_waiting = drained
            .iter()
            .position(|p| p["kind"] == "agent_event" && p["state"] == "waiting")
            .expect("waiting edge");
        let pos_status_post = drained
            .iter()
            .position(|p| p["kind"] == "agent_event" && p["status"]["model"] == "after-waiting")
            .expect("post-waiting status");
        let pos_grant = drained
            .iter()
            .position(|p| {
                p["kind"] == "event" && p["event"]["kind"] == "tui_control_grant_requested"
            })
            .expect("grant P0");
        let pos_fin = drained
            .iter()
            .position(|p| p["kind"] == "event" && p["event"]["kind"] == "chat_finished")
            .expect("chat_finished P0");
        assert!(pos_status_pre < pos_waiting);
        assert!(pos_waiting < pos_status_post);
        assert!(pos_status_post < pos_grant);
        assert!(pos_grant < pos_fin);
    }

    // 2. 关键帧拒收可观测性（前置队列满 / 单帧超 MAX_FRAME_BYTES / 传输层 BufferFull & FrameTooLarge）
    struct FailModeTransport {
        outcomes: FastMutex<VecDeque<Result<(), RemoteError>>>,
        sent: StdMutex<Vec<AppFrame>>,
        in_tx: broadcast::Sender<AppFrame>,
        pr_tx: broadcast::Sender<kaya_core::remote::protocol::PresenceFrame>,
        st_rx: watch::Receiver<TransportStatus>,
    }
    #[async_trait]
    impl RemoteTransport for FailModeTransport {
        async fn send(&self, frame: AppFrame) -> Result<(), RemoteError> {
            self.send_checked(frame, OutboundFrameMeta::default(), None)
                .await
        }
        async fn send_checked(
            &self,
            frame: AppFrame,
            _meta: OutboundFrameMeta,
            guard: Option<PreSendGuard>,
        ) -> Result<(), RemoteError> {
            if let Some(g) = guard {
                if !g() {
                    return Err(RemoteError::Closed("pre_send_guard_rejected".into()));
                }
            }
            if let Some(next) = self.outcomes.lock().pop_front() {
                next?;
            }
            self.sent.lock().unwrap().push(frame);
            Ok(())
        }
        fn subscribe(&self) -> broadcast::Receiver<AppFrame> {
            self.in_tx.subscribe()
        }
        fn subscribe_presence(
            &self,
        ) -> broadcast::Receiver<kaya_core::remote::protocol::PresenceFrame> {
            self.pr_tx.subscribe()
        }
        fn status(&self) -> watch::Receiver<TransportStatus> {
            self.st_rx.clone()
        }
    }

    // (2a) 前置队列 P0 占满 -> critical_rejected_queue_full + last_error + status_emit + resync Notice
    {
        let last_error = Arc::new(FastMutex::new(None));
        let (st_tx, mut st_rx) = mpsc::channel(4);
        let q = Arc::new(SpaDownlinkQueue::new_with_observability(
            2,
            4096,
            Some(last_error.clone()),
            Some(st_tx),
        ));
        let p0 = |conv: &str| {
            make_app(serde_json::json!({
                "kind": "event",
                "generation": 1,
                "event": finished(conv)
            }))
        };
        assert_eq!(
            q.push(p0("c-a"), 1, live_guard.clone()),
            SpaEnqueueOutcome::Enqueued
        );
        assert_eq!(
            q.push(p0("c-b"), 1, live_guard.clone()),
            SpaEnqueueOutcome::Enqueued
        );
        assert_eq!(
            q.push(p0("c-overflow"), 1, live_guard.clone()),
            SpaEnqueueOutcome::RejectedQueueFull
        );
        assert_eq!(q.critical_rejected_queue_full(), 1);
        assert!(last_error.lock().is_some());
        assert!(st_rx.try_recv().is_ok());
        // 两条原有 P0 绝不被驱逐，排空后紧跟紧凑 resync Notice
        let f1 = q.try_pop().unwrap();
        let f2 = q.try_pop().unwrap();
        let resync = q.try_pop().unwrap();
        assert_eq!(f1.frame.payload["event"]["conversation_id"], "c-a");
        assert_eq!(f2.frame.payload["event"]["conversation_id"], "c-b");
        assert_eq!(resync.frame.payload["kind"], "notice");
        assert_eq!(resync.frame.payload["text"], SPA_RESYNC_NOTICE_TEXT);
    }

    // (2b) 超大 P0 帧（> MAX_FRAME_BYTES）-> critical_rejected_too_large + last_error + resync Notice
    {
        let last_error = Arc::new(FastMutex::new(None));
        let (st_tx, mut st_rx) = mpsc::channel(4);
        let q = Arc::new(SpaDownlinkQueue::new_with_observability(
            8,
            MAX_FRAME_BYTES * 2,
            Some(last_error.clone()),
            Some(st_tx),
        ));
        let huge_p0 = make_app(serde_json::json!({
            "kind": "event",
            "generation": 1,
            "event": committed("conv-huge", &"X".repeat(MAX_FRAME_BYTES + 1024))
        }));
        assert_eq!(
            q.push(huge_p0, 1, live_guard.clone()),
            SpaEnqueueOutcome::RejectedTooLarge
        );
        assert_eq!(q.critical_rejected_too_large(), 1);
        assert!(last_error.lock().is_some());
        assert!(st_rx.try_recv().is_ok());
        let resync = q.try_pop().unwrap();
        assert_eq!(resync.frame.payload["kind"], "notice");
        assert_eq!(resync.frame.payload["conversation_id"], "conv-huge");
    }

    // (2c) 传输层返回 BufferFull 与 FrameTooLarge -> critical_rejected_transport == 2 + last_error + 2 条 resync Notice
    {
        let last_error = Arc::new(FastMutex::new(None));
        let (st_tx, mut st_rx) = mpsc::channel(4);
        let q = Arc::new(SpaDownlinkQueue::new_with_observability(
            16,
            65536,
            Some(last_error.clone()),
            Some(st_tx),
        ));
        let (in_tx, _) = broadcast::channel(4);
        let (pr_tx, _) = broadcast::channel(4);
        let (_t_st_tx, t_st_rx) = watch::channel(TransportStatus::Online);
        let tr = Arc::new(FailModeTransport {
            outcomes: FastMutex::new(VecDeque::from([
                Err(RemoteError::BufferFull),
                Ok(()), // resync notice #1
                Err(RemoteError::FrameTooLarge {
                    actual: MAX_FRAME_BYTES + 1,
                    max: MAX_FRAME_BYTES,
                }),
                Ok(()), // resync notice #2
            ])),
            sent: StdMutex::new(Vec::new()),
            in_tx,
            pr_tx,
            st_rx: t_st_rx,
        });
        assert_eq!(
            q.push(
                make_app(serde_json::json!({
                    "kind": "event",
                    "generation": 1,
                    "event": finished("conv-tr-full")
                })),
                1,
                live_guard.clone(),
            ),
            SpaEnqueueOutcome::Enqueued
        );
        assert_eq!(
            q.push(
                make_app(serde_json::json!({
                    "kind": "event",
                    "generation": 1,
                    "event": finished("conv-tr-large")
                })),
                1,
                live_guard.clone(),
            ),
            SpaEnqueueOutcome::Enqueued
        );
        let (sd_tx, sd_rx) = watch::channel(false);
        let ticket = Arc::new(SessionRevocationTicket::always_live());
        let fwd = spawn_tagged_spa_forwarder(tr.clone(), q.clone(), sd_rx, ticket);
        wait_until("forwarder 发出两条 resync Notice", || {
            tr.sent.lock().unwrap().len() >= 2
        })
        .await;
        let _ = sd_tx.send(true);
        let _ = fwd.await;

        assert_eq!(q.critical_rejected_transport(), 2);
        assert!(last_error.lock().is_some());
        assert!(st_rx.try_recv().is_ok());
        let sent = tr.sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].payload["kind"], "notice");
        assert_eq!(sent[0].payload["conversation_id"], "conv-tr-full");
        assert_eq!(sent[1].payload["kind"], "notice");
        assert_eq!(sent[1].payload["conversation_id"], "conv-tr-large");
    }

    // 3. purge_revoked：清队列且 bytes 归零；随后启动 forwarder 零发帧
    {
        let q = Arc::new(SpaDownlinkQueue::new(16, 65536));
        let _ = q.push(
            make_app(serde_json::json!({ "kind": "ack", "cmd_id": "ep1" })),
            1,
            live_guard.clone(),
        );
        assert_eq!(q.len(), 1);
        assert!(q.bytes() > 0);
        assert_eq!(q.purge_revoked(Some(1)), 1);
        assert_eq!(q.len(), 0);
        assert_eq!(q.bytes(), 0);

        let (in_tx, _) = broadcast::channel(4);
        let (pr_tx, _) = broadcast::channel(4);
        let (_t_st_tx, t_st_rx) = watch::channel(TransportStatus::Online);
        let tr = Arc::new(FailModeTransport {
            outcomes: FastMutex::new(VecDeque::new()),
            sent: StdMutex::new(Vec::new()),
            in_tx,
            pr_tx,
            st_rx: t_st_rx,
        });
        let (sd_tx, sd_rx) = watch::channel(false);
        let fwd = spawn_tagged_spa_forwarder(
            tr.clone(),
            q,
            sd_rx,
            Arc::new(SessionRevocationTicket::always_live()),
        );
        tokio::task::yield_now().await;
        let _ = sd_tx.send(true);
        let _ = fwd.await;
        assert!(tr.sent.lock().unwrap().is_empty());
    }
}

/// 回归锁（#10）：`ScopedRemoteTurnSink` 在持 `state` 锁期间同步完成 `SpaDownlinkQueue` 入队，
/// 消除 `emit(TextDelta / ToolCallCompleted)` 与并发 `emit(ChatFinished)` 的交错反转；
/// 终结后的迟到事件被严格丢弃。
#[test]
fn scoped_remote_turn_sink_serializes_concurrent_events_before_terminal_in_queue() {
    let run_race = |non_terminal_event: LlmEvent, expected_second_kind: &str| {
        let queue = test_spa_queue();
        let generations = Arc::new(GenerationRegistry::new());
        let spa_enabled = Arc::new(AtomicBool::new(true));
        let spa_epoch = Arc::new(AtomicU64::new(1));
        let (_spa_tx, spa_rx) = watch::channel(false);
        let (_sd_tx, shutdown_rx) = watch::channel(false);
        let multiplex = RemoteTurnMultiplexSink::new(
            queue.clone(),
            generations,
            1,
            spa_rx,
            spa_enabled,
            spa_epoch,
            shutdown_rx,
            Arc::new(SessionRevocationTicket::always_live()),
        );

        let armed = Arc::new(AtomicBool::new(false));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Arc::new(StdMutex::new(entered_tx));
        let release_rx = Arc::new(StdMutex::new(release_rx));
        let armed_hook = armed.clone();
        let hook: Arc<dyn Fn(&LlmEvent) + Send + Sync> = Arc::new(move |_| {
            if armed_hook.swap(false, Ordering::SeqCst) {
                let _ = entered_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv();
            }
        });

        let sink = multiplex.for_turn_with_hook(hook);
        sink.emit(committed("conv-10", "hello"));

        armed.store(true, Ordering::SeqCst);
        let sink_t1 = sink.clone();
        let t1 = std::thread::spawn(move || {
            sink_t1.emit(non_terminal_event);
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("Thread 1 必须进入 before_enqueue_hook 并持住 state 锁");

        let (t2_done_tx, t2_done_rx) = std::sync::mpsc::channel::<()>();
        let sink_t2 = sink.clone();
        let t2 = std::thread::spawn(move || {
            sink_t2.emit(finished("conv-10"));
            let _ = t2_done_tx.send(());
        });

        // 在 Thread 1 仍持 state 锁时，Thread 2 绝不可能抢先完成 ChatFinished 入队
        assert!(
            t2_done_rx.recv_timeout(Duration::from_millis(60)).is_err(),
            "ChatFinished 必须阻塞在 state 锁上等待先进入的非终结事件完成入队"
        );

        release_tx.send(()).unwrap();
        t1.join().unwrap();
        t2.join().unwrap();
        t2_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("释放 barrier 后 ChatFinished 必须完成");

        // 终结后的迟到 TextDelta 必须被严格丢弃
        sink.emit(delta("conv-10", "late-after-finished"));

        let mut kinds = Vec::new();
        while let Some(item) = queue.try_pop() {
            assert_eq!(item.frame.payload["generation"], 1);
            kinds.push(
                item.frame.payload["event"]["kind"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
        assert_eq!(
            kinds,
            vec![
                "user_message_committed".to_string(),
                expected_second_kind.to_string(),
                "chat_finished".to_string(),
            ],
            "并发事件与 ChatFinished 必须严格保序且终结后迟到事件归零"
        );
    };

    // 1) TextDelta vs ChatFinished
    run_race(delta("conv-10", "d1"), "text_delta");

    // 2) ToolCallCompleted vs ChatFinished
    let tool_done = LlmEvent::ToolCallCompleted {
        conversation_id: "conv-10".into(),
        message_id: "m1".into(),
        tool_call_id: "tc-10".into(),
        result: None,
        error: None,
        stage: "exec".into(),
        turn_id: None,
        turn_origin: None,
        inline_optimize_attempt_id: None,
        ts: 2,
    };
    run_race(tool_done, "tool_call_completed");
}

/// 回归锁（#11-wiring）：在 BYOK 凭据复核通过后、客户端提交到网关前暂停，分别注入：
/// - Case A：SPA 撤销；
/// - Case B：跨进程 `bump_library_gate_epoch_cross_process_for_test`（不动进程内 `LIBRARY_CONFIG_VERSION`）；
/// - Case C：跨进程 `bump_credential_gate_epoch_cross_process_at_for_test`（不动进程内 `SECRET_CREDENTIAL_VERSION`）；
/// 放行后 wiremock 必须收到 **0** 条 HTTP 请求且 B/C 清空缓存；最后解除暂停验证正常基线收到 1 条请求。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn byok_pre_send_check_blocks_http_on_spa_revocation_and_cross_process_epoch_bumps() {
    use crate::model_library::{ChatEndpointV2, ModelLibraryV2, ModelProvider, ProviderModel};

    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let home = HomeGuard::new();

    let server = MockServer::start().await;
    let sse_ok = "data: {\"id\":\"t\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"t\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer key-11"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse_ok, "text/event-stream"))
        .mount(&server)
        .await;

    let fx = remote_fixture();
    let gateway = start_remote_gateway(&fx, &home).await;
    *fx.app.state::<AuthState>().snapshot.write().await = Some(logged_in_unpaid_snapshot());
    let store_path = crate::model_library::store_path().unwrap();
    let vault_locks_dir = store_path.parent().unwrap().join("vault-locks");
    std::fs::create_dir_all(&vault_locks_dir).unwrap();

    let provider_id = "p_00000111";
    let key_map = Arc::new(StdMutex::new(HashMap::<String, String>::new()));
    key_map.lock().unwrap().insert(
        crate::model_library::api_key_name(provider_id),
        "key-11".into(),
    );
    let model = serde_json::from_value::<ProviderModel>(serde_json::json!({
        "id": "gpt-test-11",
        "enabled": true
    }))
    .unwrap();
    let lib = ModelLibraryV2 {
        version: 2,
        providers: vec![ModelProvider {
            id: provider_id.into(),
            name: "Provider 11".into(),
            preset_id: None,
            chat: Some(ChatEndpointV2 {
                base_url: format!("{}/v1", server.uri()),
                reasoning_model: None,
                thinking: "auto".into(),
                max_context_messages: None,
                enabled: true,
            }),
            anthropic: None,
            openai: None,
            auth_kind: None,
            legacy_entry_id: None,
            models: vec![model],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: Default::default(),
        }],
    };
    std::fs::write(&store_path, serde_json::to_string(&lib).unwrap()).unwrap();

    let llm = fx.app.state::<LLMState>();
    let downlink = Arc::new(RecordingDownlink::default());
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let sessions_path = sessions_path_for(&fx.home);
    std::fs::create_dir_all(sessions_path.parent().unwrap()).unwrap();
    let event_queue = test_spa_queue();
    let spa_enabled = Arc::new(AtomicBool::new(true));
    let spa_epoch = Arc::new(AtomicU64::new(1));
    let spa_shutdown = Arc::new(FastMutex::new(watch::channel(false).0));
    let cached = Arc::new(FastMutex::new(None));
    type OneShotGate = (
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    );
    let gate_slot: Arc<FastMutex<Option<OneShotGate>>> = Arc::new(FastMutex::new(None));
    let gate_slot_hook = gate_slot.clone();
    let pre_send_hook: PreSendHook = Arc::new(move || {
        let gate = gate_slot_hook.lock().take();
        Box::pin(async move {
            if let Some((entered_tx, release_rx)) = gate {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
            }
        })
    });
    let arm_gate = || {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *gate_slot.lock() = Some((entered_tx, release_rx));
        (entered_rx, release_tx)
    };
    let key_map_factory = key_map.clone();
    let store_for_factory = store_path.clone();

    let inbound = Arc::new(DynamicRemoteInbound {
        app: fx.app.handle().clone(),
        device_id: new_ulid(),
        device_path: device_path_for(&fx.home),
        fallback_device_name: "本机".into(),
        session_ticket: Arc::new(SessionRevocationTicket::always_live()),
        spa_enabled: spa_enabled.clone(),
        spa_epoch: spa_epoch.clone(),
        spa_shutdown: spa_shutdown.clone(),
        sessions: Arc::new(Mutex::new(SessionMap::load(sessions_path).await)),
        conversations: llm.conversations.clone(),
        dedup: Arc::new(Mutex::new(MsgIdDedup::new(64))),
        abort_flags: llm.abort_flags.clone(),
        generations: Arc::new(GenerationRegistry::new()),
        downlink_queue: event_queue.clone(),
        downlink_override: Some(downlink.clone()),
        pty_control: None,
        agent_control_override: None,
        snapshot_source: None,
        sessions_source: None,
        shutdown: shutdown_rx,
        clients_override: None,
        cached: cached.clone(),
        before_ensure_inbound_return_hook: None,
        before_byok_cache_hit_hook: None,
        before_first_request_hook: None,
        byok_pre_send_hook: Some(pre_send_hook),
        key_store_factory: Some(Arc::new(move || {
            Box::new(SharedFakeKeyStore {
                store_path: store_for_factory.clone(),
                map: key_map_factory.clone(),
            })
        })),
        oauth_lookup: Some(Arc::new(|_, _, _| Ok(None))),
    });

    let chat_frame = |cmd_id: &str, conv: &str| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: None,
        from_client_id: Some("spa-11".into()),
        payload: serde_json::json!({
            "kind": "cmd",
            "cmd_id": cmd_id,
            "cmd": "chat_send",
            "args": { "conversation_id": conv, "user_text": "hello" }
        }),
    };

    async fn wait_finished(queue: &SpaDownlinkQueue) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let item = queue.recv_for_test().await;
                if item.frame.payload["kind"] == "event"
                    && item.frame.payload["event"]["kind"] == "chat_finished"
                {
                    return item.frame.payload;
                }
            }
        })
        .await
        .expect("timed out waiting for chat_finished")
    }

    // Case A：复核通过后、发 HTTP 前一刻撤销 SPA -> 0 HTTP 请求
    {
        let (entered_rx, release_tx) = arm_gate();
        inbound.dispatch(&chat_frame("p11-a", "conv-11a")).await;
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .expect("Case A 必须到达 pre_send_hook")
            .unwrap();
        revoke_spa_components(
            &spa_epoch,
            &spa_enabled,
            &spa_shutdown,
            &cached,
            Some(&event_queue),
        );
        let _ = release_tx.send(());
        wait_until("等待 Case A 回合退出", || {
            fx.app
                .state::<LLMState>()
                .abort_flags
                .try_lock()
                .is_ok_and(|m| m.is_empty())
        })
        .await;
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "Case A: 发包前撤销 SPA 必须 0 HTTP 请求"
        );
    }

    // 重新启用 SPA 进入 Case B
    enable_spa_components(&spa_epoch, &spa_enabled, &spa_shutdown, &cached);

    // Case B：复核通过后、发 HTTP 前一刻跨进程推进 library gate epoch（不改 LIBRARY_CONFIG_VERSION）-> 0 HTTP + 清缓存
    {
        let cfg_ver_before = crate::model_library::library_config_version();
        let (entered_rx, release_tx) = arm_gate();
        inbound.dispatch(&chat_frame("p11-b", "conv-11b")).await;
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .expect("Case B 必须到达 pre_send_hook")
            .unwrap();
        crate::model_library::bump_library_gate_epoch_cross_process_for_test(&store_path).unwrap();
        assert_eq!(
            crate::model_library::library_config_version(),
            cfg_ver_before,
            "跨进程 library epoch 推进不应依赖进程内 LIBRARY_CONFIG_VERSION"
        );
        let _ = release_tx.send(());
        let fin_b = wait_finished(&event_queue).await;
        let reqs_b = server.received_requests().await.unwrap().len();
        assert_eq!(
            reqs_b, 0,
            "Case B: 跨进程模型库 epoch 变化必须 0 HTTP 请求, fin_b={fin_b}"
        );
        assert!(
            cached.lock().is_none(),
            "Case B: 跨进程模型库变更必须清空缓存, fin_b={fin_b}"
        );
    }

    // Case C：复核通过后、发 HTTP 前一刻跨进程推进 credential gate epoch（不改 SECRET_CREDENTIAL_VERSION）-> 0 HTTP + 清缓存
    {
        let cred_ver_before = crate::secret_tauri::secret_credential_version();
        let (entered_rx, release_tx) = arm_gate();
        inbound.dispatch(&chat_frame("p11-c", "conv-11c")).await;
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .expect("Case C 必须到达 pre_send_hook")
            .unwrap();
        crate::secret_tauri::bump_credential_gate_epoch_cross_process_at_for_test(&vault_locks_dir)
            .unwrap();
        assert_eq!(
            crate::secret_tauri::secret_credential_version(),
            cred_ver_before,
            "跨进程 credential epoch 推进不应依赖进程内 SECRET_CREDENTIAL_VERSION"
        );
        let _ = release_tx.send(());
        let fin_c = wait_finished(&event_queue).await;
        let reqs_c = server.received_requests().await.unwrap().len();
        assert_eq!(
            reqs_c, 0,
            "Case C: 跨进程凭据 epoch 变化必须 0 HTTP 请求, fin_c={fin_c}"
        );
        assert!(
            cached.lock().is_none(),
            "Case C: 跨进程凭据变更必须清空缓存, fin_c={fin_c}"
        );
    }

    // 基线：解除 hook 后正常发起 1 次真实 HTTP 请求
    inbound.dispatch(&chat_frame("p11-ok", "conv-11ok")).await;
    let baseline = wait_finished(&event_queue).await;
    assert_eq!(baseline["event"]["finish_reason"], "stop");
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        1,
        "正常基线应打到 wiremock 恰好 1 次"
    );

    // 已装配且仍有有效凭据的客户端，在网关停用后也必须零上游请求。
    let cached_inbound = cached.lock().as_ref().unwrap().inbound.clone();
    gateway.stop_live_listener_for_test().await;
    cached_inbound
        .dispatch(&chat_frame("p11-gateway-off", "conv-11-off"))
        .await;
    let stopped = wait_finished(&event_queue).await;
    assert_eq!(stopped["event"]["finish_reason"], "error");
    assert_eq!(
        stopped["event"]["error"],
        LlmError::Api("gateway_unavailable".into()).to_string()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

/// 回归锁（#12-wiring）：`remote_status_entry` 对 `cwd` 经过 `sanitize_spa_cwd` 清洗：
/// 保留正常 Unix / Windows / 中文目录名，脱敏密钥与 PII 形态路径（零明文泄漏），
/// 清除 ANSI/控制字符，并对超长多字节 UTF-8 路径按 `SPA_CWD_MAX_BYTES` 安全截断。
#[test]
fn remote_status_entry_sanitizes_cwd_via_sanitize_spa_cwd() {
    use kaya_core::agents::state_registry::{
        new_agent_state_registry, reconcile_observed_instance, seed, update_observed_cwd,
        AgentRunState,
    };
    use kaya_core::remote::agent_sink::SPA_CWD_MAX_BYTES;

    let run_case = |raw_cwd: &str| -> Option<String> {
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane-cwd",
            "kimi-code",
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane-cwd", "kimi-code", Some("77:1"));
        assert!(update_observed_cwd(
            &registry,
            "pane-cwd",
            "kimi-code",
            "77:1",
            1,
            Some(raw_cwd),
        ));
        let mut desktop =
            crate::interaction_watch_tauri::agent_status_entries_from_registry(&registry);
        assert_eq!(desktop.len(), 1);
        desktop[0].instance_generation = Some("77:1".into());
        remote_status_entry(desktop.remove(0), &registry)
            .expect("non-AGY running entry")
            .cwd
    };

    // 1. 正常 Unix / Windows / 中文路径保持原样
    assert_eq!(
        run_case("/Users/alice/projects/kaya").as_deref(),
        Some("/Users/alice/projects/kaya")
    );
    assert_eq!(
        run_case(r"C:\Users\dev\work\kaya").as_deref(),
        Some(r"C:\Users\dev\work\kaya")
    );
    assert_eq!(
        run_case("/Users/开发者/工作区/测试项目").as_deref(),
        Some("/Users/开发者/工作区/测试项目")
    );

    // 2. 密钥/PII 形态路径必须脱敏且零明文泄漏
    let secret_raw =
        "/tmp/sk-proj-abc123456789012345678901234567890/AKIAIOSFODNN7EXAMPLE/ghp_1234567890abcdefghijklmnopqrstuvwxyz/alice@example.com";
    let scrubbed = run_case(secret_raw).expect("scrubbed path retained");
    assert!(
        scrubbed.contains("[REDACTED:"),
        "密钥/PII 路径必须含 [REDACTED:...] 标记: {scrubbed}"
    );
    for raw_token in [
        "sk-proj-abc123456789012345678901234567890",
        "AKIAIOSFODNN7EXAMPLE",
        "ghp_1234567890abcdefghijklmnopqrstuvwxyz",
        "alice@example.com",
    ] {
        assert!(
            !scrubbed.contains(raw_token),
            "禁止泄漏原始敏感片段 {raw_token}: {scrubbed}"
        );
    }

    // 3. ANSI 转义与控制字符必须剥离
    let ansi_clean = run_case("/tmp/\x1b[31mred\x1b[0m/dir\x07\r\nname").expect("ansi cleaned");
    assert!(!ansi_clean.contains('\x1b'));
    assert!(!ansi_clean.contains('\x07'));
    assert!(!ansi_clean.contains('\r'));
    assert!(!ansi_clean.contains('\n'));
    assert!(ansi_clean.contains("red"));
    assert!(ansi_clean.contains("dir"));

    // 4. 超长多字节 UTF-8 路径按 SPA_CWD_MAX_BYTES 安全截断且无损坏占位符
    let long_utf8 = format!("/{}", "中文目录/".repeat(200));
    let bounded = run_case(&long_utf8).expect("bounded utf8 path");
    assert!(
        bounded.len() <= SPA_CWD_MAX_BYTES,
        "截断后字节数不得超过 {SPA_CWD_MAX_BYTES}，实际 {}",
        bounded.len()
    );
    assert!(!bounded.contains('\u{FFFD}'));
}

/// 回归锁（C2）：`stop_and_clear_sync` 遇 `inner.runtime` 与 `sessions` 锁同时竞争时，
/// 仍必须把 `abort_remote_channel_turns` 纳入 `TeardownGuard` 保护范围：
/// 在 `sessions` 锁释放且在途回合真正中止之前，`in_flight_teardowns` 保持 `> 0`，
/// `wait_for_in_flight_teardowns` 不得提前放行新账号复用同 `conv_id`。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn pr223_c2_stop_and_clear_sync_holds_teardown_guard_until_contended_abort_completes() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();

    let fx = remote_fixture();
    let remote = fx.app.state::<RemoteState>();
    let self_id = new_ulid();
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAC";
    let sender = Arc::new(AckControllingPeerSender::default());
    let _mounted = mount_c2_runtime_for_test(&fx, &remote, &self_id, peer_b, sender).await;

    // 预置一个在途 SPA 会话 + abort flag，然后同时锁住 sessions 与 runtime。
    let (sessions_arc, abort_rx) = {
        let rt = remote.inner.runtime.lock().await;
        let h = rt.as_ref().unwrap();
        {
            let mut s = h.sessions.lock().await;
            s.put("remote:conv-c2-guard", "conv-c2-guard".into());
        }
        let (tx, rx) = watch::channel(false);
        h.abort_flags
            .lock()
            .await
            .insert("conv-c2-guard".into(), Arc::new(tx));
        (h.sessions.clone(), rx)
    };

    let hold_sessions = sessions_arc.lock().await;
    let hold_rt = remote.inner.runtime.lock().await;

    // 在两个锁同时忙时触发登出同步撤权：不得阻塞，且 in_flight_teardowns > 0。
    remote.stop_and_clear_sync(fx.app.handle());
    assert!(
        remote.inner.in_flight_teardowns.load(Ordering::SeqCst) > 0,
        "登出后台 teardown 必须持有 TeardownGuard"
    );

    // 释放 runtime 锁，但仍扣住 sessions 锁，使 abort_remote_channel_turns 阻塞在 sessions.lock().await。
    drop(hold_rt);
    let inner_wait = remote.inner.clone();
    let wait_done = Arc::new(AtomicBool::new(false));
    let wait_done_clone = wait_done.clone();
    let waiter = tokio::spawn(async move {
        wait_for_in_flight_teardowns(&inner_wait).await;
        wait_done_clone.store(true, Ordering::SeqCst);
    });

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !wait_done.load(Ordering::SeqCst),
        "在途 SPA 回合尚未完成 abort 前，TeardownGuard 绝不得提前释放"
    );
    assert!(
        remote.inner.in_flight_teardowns.load(Ordering::SeqCst) > 0,
        "sessions 锁未放行前 in_flight_teardowns 必须保持 > 0"
    );

    // 放行 sessions 锁 → abort 完成、abort_rx 翻 true、wait_for_in_flight_teardowns 随即收敛。
    drop(hold_sessions);
    tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("放行 sessions 后 teardown 应迅速收敛")
        .unwrap();
    assert!(*abort_rx.borrow(), "在途 SPA 回合必须已收到 abort 信号");
    assert_eq!(remote.inner.in_flight_teardowns.load(Ordering::SeqCst), 0);
}

/// 回归锁（#8）：`reconcile_relay_locked` Step 4 原子提交与启动期间遭遇并发登出或 SPA-only 停用时，
/// 绝不对外拨号建立 WebSocket 或发出 `Hello`，且零 runtime / 零 watcher sink 残留。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn pr223_fix8_step4_atomic_start_blocks_dial_and_hello_on_concurrent_logout_or_disable() {
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_bg = accepted.clone();
    let accept_task = tokio::spawn(async move {
        while let Ok((_stream, _)) = listener.accept().await {
            accepted_bg.fetch_add(1, Ordering::SeqCst);
        }
    });
    let ws_url = format!("ws://{addr}/ws");

    // 1) 在 Step 4 挂出 active_revoker 后立即触发 stop_and_clear_sync（登出竞态）
    {
        let fx = remote_fixture();
        let remote = fx.app.state::<RemoteState>();
        update_device_at(&device_path_for(&fx.home), |d| d.spa_enabled = true)
            .await
            .unwrap();
        let app_for_hook = fx.app.handle().clone();
        let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            app_for_hook
                .state::<RemoteState>()
                .stop_and_clear_sync(&app_for_hook);
        });
        reconcile_relay_internal(
            fx.app.handle(),
            &remote.inner,
            EnableOverrides {
                ticket_source: Some(fake_ticket_source(&ws_url)),
                clients: Some(scripted_clients(vec![])),
                peer_sender: Some(Arc::new(FakePeerSender::default())),
                after_install_revoker_hook: Some(hook),
                ..Default::default()
            },
            false,
            true,
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            0,
            "Step 4 遭遇并发登出时绝不得建立任何 TCP/WS 连接或发送 Hello"
        );
        assert!(remote.inner.runtime.lock().await.is_none());
        assert!(remote.inner.active_bridge.read().is_none());
        assert!(remote.inner.active_revoker.lock().is_none());
    }

    // 2) 在 Step 4 挂出 active_revoker 后立即触发 SPA-only 停用（spa_disable_epoch + spa_persist_failed_revoked）
    {
        let fx = remote_fixture();
        let remote = fx.app.state::<RemoteState>();
        update_device_at(&device_path_for(&fx.home), |d| d.spa_enabled = true)
            .await
            .unwrap();
        let inner_for_hook = remote.inner.clone();
        let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            inner_for_hook
                .spa_disable_epoch
                .fetch_add(1, Ordering::SeqCst);
            inner_for_hook
                .spa_persist_failed_revoked
                .store(true, Ordering::SeqCst);
            if let Some(r) = inner_for_hook.active_revoker.lock().clone() {
                revoke_spa_components(
                    &r.spa_epoch,
                    &r.spa_enabled,
                    &r.spa_shutdown,
                    &r.spa_cached,
                    Some(&r.spa_downlink_queue),
                );
            }
        });
        reconcile_relay_internal(
            fx.app.handle(),
            &remote.inner,
            EnableOverrides {
                ticket_source: Some(fake_ticket_source(&ws_url)),
                clients: Some(scripted_clients(vec![])),
                peer_sender: Some(Arc::new(FakePeerSender::default())),
                after_install_revoker_hook: Some(hook),
                ..Default::default()
            },
            false,
            true,
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            0,
            "Step 4 遭遇 SPA-only 并发停用时绝不得建立任何 TCP/WS 连接或发送 Hello"
        );
        assert!(remote.inner.runtime.lock().await.is_none());
        assert!(remote.inner.active_revoker.lock().is_none());
    }

    accept_task.abort();
}

/// 回归锁（#9）：
/// 1) 队列被纯 `P1AgentTelemetry` 占满（无 P2）时，新到 P0 关键帧必须驱逐最旧 P1 入队，且仍绝不驱逐已有 P0；
/// 2) 传输层连续多次 `BufferFull`（含 resync `Notice` 首次与后续多次尝试）时，forwarder 必须保留并退避重试
///    `pending_resync` 直到传输层恢复送达，绝不静默丢弃。
#[tokio::test(flavor = "current_thread")]
async fn pr223_fix9_p0_evicts_p1_and_forwarder_retries_resync_through_sustained_buffer_full() {
    let live_guard: PreSendGuard = Arc::new(|| true);
    let make_app = |payload: serde_json::Value| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: None,
        from_client_id: None,
        payload,
    };

    // Part A: 纯 P1 占满队列 → P0 驱逐最旧 P1 入队；纯 P0 占满队列 → 绝不驱逐已有 P0 并挂 resync
    {
        let q = SpaDownlinkQueue::new(3, 64 * 1024);
        for i in 0..3 {
            let p1 = make_app(serde_json::json!({
                "kind": "agent_event",
                "tab_id": format!("tab-p1-{i}"),
                "agent_id": "claude-code",
                "state": "running",
                "status": { "model": format!("m-{i}") }
            }));
            assert_eq!(
                q.push(p1, 1, live_guard.clone()),
                SpaEnqueueOutcome::Enqueued
            );
        }
        assert_eq!(q.len(), 3);
        assert_eq!(q.p1_evicted(), 0);

        let p0_fin = make_app(serde_json::json!({
            "kind": "event",
            "generation": 1,
            "event": finished("conv-p0-vs-p1")
        }));
        assert_eq!(
            q.push(p0_fin, 1, live_guard.clone()),
            SpaEnqueueOutcome::Enqueued,
            "纯 P1 满队列时 P0 必须驱逐最旧 P1 成功入队"
        );
        assert_eq!(q.p1_evicted(), 1);
        assert_eq!(q.len(), 3);

        // 再塞入 2 条 P0 驱逐剩余 2 条 P1，此时队列全部为 3 条 P0
        for cid in ["conv-p0-2", "conv-p0-3"] {
            let f = make_app(serde_json::json!({
                "kind": "event",
                "generation": 1,
                "event": finished(cid)
            }));
            assert_eq!(
                q.push(f, 1, live_guard.clone()),
                SpaEnqueueOutcome::Enqueued
            );
        }
        assert_eq!(q.p1_evicted(), 3);
        assert_eq!(q.len(), 3);

        // 第 4 条 P0 必须被拒（绝不驱逐已有 P0）并挂载 pending_resync
        let p0_overflow = make_app(serde_json::json!({
            "kind": "event",
            "generation": 1,
            "event": finished("conv-p0-overflow")
        }));
        assert_eq!(
            q.push(p0_overflow, 1, live_guard.clone()),
            SpaEnqueueOutcome::RejectedQueueFull
        );
        assert_eq!(q.len(), 3);
    }

    // Part B: 持续 BufferFull 下 resync Notice 经退避重试最终送达
    {
        struct SustainedFullTransport {
            remaining_full: AtomicUsize,
            attempts: AtomicUsize,
            delivered: FastMutex<Vec<AppFrame>>,
            status_rx: watch::Receiver<TransportStatus>,
        }
        #[async_trait::async_trait]
        impl RemoteTransport for SustainedFullTransport {
            fn status(&self) -> watch::Receiver<TransportStatus> {
                self.status_rx.clone()
            }
            async fn send(&self, frame: AppFrame) -> Result<(), RemoteError> {
                self.send_checked(frame, OutboundFrameMeta::default(), None)
                    .await
            }
            async fn send_checked(
                &self,
                frame: AppFrame,
                _meta: OutboundFrameMeta,
                guard: Option<PreSendGuard>,
            ) -> Result<(), RemoteError> {
                if let Some(g) = guard {
                    if !g() {
                        return Err(RemoteError::Closed("pre_send_guard_rejected".into()));
                    }
                }
                self.attempts.fetch_add(1, Ordering::SeqCst);
                let prev = self.remaining_full.load(Ordering::SeqCst);
                if prev > 0 {
                    self.remaining_full.fetch_sub(1, Ordering::SeqCst);
                    return Err(RemoteError::BufferFull);
                }
                self.delivered.lock().push(frame);
                Ok(())
            }
            fn subscribe(&self) -> broadcast::Receiver<AppFrame> {
                broadcast::channel(4).1
            }
            fn subscribe_presence(
                &self,
            ) -> broadcast::Receiver<kaya_core::remote::protocol::PresenceFrame> {
                broadcast::channel(4).1
            }
        }

        let (_st_tx, status_rx) = watch::channel(TransportStatus::Online);
        // 前 4 次 send_checked 均返回 BufferFull：
        // #1: 原始 P0 ChatFinished 被拒；#2: 即时 resync 首次发送被拒；#3/#4: 重试 resync 仍满；#5: 成功送达 resync!
        let transport = Arc::new(SustainedFullTransport {
            remaining_full: AtomicUsize::new(4),
            attempts: AtomicUsize::new(0),
            delivered: FastMutex::new(Vec::new()),
            status_rx,
        });
        let queue = Arc::new(SpaDownlinkQueue::new(8, 64 * 1024));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let ticket = Arc::new(SessionRevocationTicket::always_live());
        let join =
            spawn_tagged_spa_forwarder(transport.clone(), queue.clone(), shutdown_rx, ticket);

        let p0_fin = make_app(serde_json::json!({
            "kind": "event",
            "generation": 1,
            "event": finished("conv-resync-retry")
        }));
        assert_eq!(
            queue.push(p0_fin, 1, live_guard.clone()),
            SpaEnqueueOutcome::Enqueued
        );

        wait_until(
            "持续 BufferFull 解除后 resync Notice 必须最终送达",
            || !transport.delivered.lock().is_empty(),
        )
        .await;

        let delivered = transport.delivered.lock().clone();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].payload["kind"], "notice");
        assert!(
            transport.attempts.load(Ordering::SeqCst) >= 5,
            "应经历原始 P0 被拒 + 至少 3 次 resync BufferFull 重试后送达"
        );

        let _ = shutdown_tx.send(true);
        let _ = join.await;
    }
}

#[tokio::test]
async fn audit_sessions_source_filters_agy_reports_and_local_agy_tools_without_affecting_local_read(
) {
    let tmp = tempfile::tempdir().unwrap();
    let session_id = "s_agy_audit_filter";
    let events = vec![
        serde_json::json!({
            "kind": "session-start",
            "ts": 1,
            "sessionId": session_id
        }),
        // 1) 已打标 Coding AGY 汇报全回合（含 tool-call-decided / tool-call-completed / reasoning-chunk / assistant-turn）
        serde_json::json!({
            "kind": "user-input",
            "ts": 2,
            "sessionId": session_id,
            "text": "[host] coding report",
            "desktopOnlyLocalAgy": true
        }),
        serde_json::json!({
            "kind": "tool-call-decided",
            "ts": 3,
            "sessionId": session_id,
            "toolCallId": "tc_tagged",
            "name": "terminal_read",
            "args": { "tab_id": "tab-agy" },
            "decision": "allow",
            "desktopOnlyLocalAgy": true
        }),
        serde_json::json!({
            "kind": "tool-call-completed",
            "ts": 4,
            "sessionId": session_id,
            "toolCallId": "tc_tagged",
            "name": "terminal_read",
            "status": "done",
            "output": "TAGGED_AGY_SECRET",
            "outputLength": 17,
            "outputTruncated": false,
            "desktopOnlyLocalAgy": true
        }),
        serde_json::json!({
            "kind": "reasoning-chunk",
            "ts": 5,
            "sessionId": session_id,
            "messageId": "m_tagged",
            "delta": "AGY reasoning",
            "deltaLength": 13,
            "desktopOnlyLocalAgy": true
        }),
        serde_json::json!({
            "kind": "assistant-turn",
            "ts": 6,
            "sessionId": session_id,
            "text": "TAGGED_AGY_SUMMARY",
            "finishReason": "stop",
            "toolCallIds": ["tc_tagged"],
            "llmCallCount": 2,
            "lastAssistantFinishReason": "stop",
            "systemPromptFingerprint": { "version": "v5", "lengthBytes": 0, "hashShort": "", "hasTerminalBlock": false },
            "durationMs": 10,
            "desktopOnlyLocalAgy": true
        }),
        // 2) 历史未打标 Coding AGY 汇报全回合
        serde_json::json!({
            "kind": "user-input",
            "ts": 10,
            "sessionId": session_id,
            "text": r#"[host] Coding read-only report: [{"tab_id":"tab-agy","agent_id":"antigravity-cli","agy_status":"waiting"}]"#
        }),
        serde_json::json!({
            "kind": "tool-call-decided",
            "ts": 11,
            "sessionId": session_id,
            "toolCallId": "tc_legacy_rep",
            "name": "agent_report",
            "args": { "tab_id": "tab-agy" },
            "decision": "allow"
        }),
        serde_json::json!({
            "kind": "tool-call-completed",
            "ts": 12,
            "sessionId": session_id,
            "toolCallId": "tc_legacy_rep",
            "name": "agent_report",
            "status": "done",
            "output": "LEGACY_AGY_SCROLLBACK",
            "outputLength": 21,
            "outputTruncated": false
        }),
        serde_json::json!({
            "kind": "reasoning-chunk",
            "ts": 13,
            "sessionId": session_id,
            "messageId": "m_leg",
            "delta": "legacy agy cot",
            "deltaLength": 14
        }),
        serde_json::json!({
            "kind": "assistant-turn",
            "ts": 14,
            "sessionId": session_id,
            "text": "LEGACY_AGY_SUMMARY",
            "finishReason": "stop",
            "toolCallIds": ["tc_legacy_rep"],
            "llmCallCount": 2,
            "lastAssistantFinishReason": "stop",
            "systemPromptFingerprint": { "version": "v5", "lengthBytes": 0, "hashShort": "", "hasTerminalBlock": false },
            "durationMs": 10
        }),
        // 3) 普通回合命中 metadata.localAgy: true 工具（先有 tool-call-completed，关联 tool-call-decided 与 assistant-turn）
        serde_json::json!({
            "kind": "user-input",
            "ts": 20,
            "sessionId": session_id,
            "text": "check my active tabs"
        }),
        serde_json::json!({
            "kind": "tool-call-completed",
            "ts": 21,
            "sessionId": session_id,
            "toolCallId": "tc_ord_agy",
            "name": "terminal_read",
            "status": "done",
            "output": "ORDINARY_LOCAL_AGY_SCREEN",
            "outputLength": 25,
            "outputTruncated": false,
            "metadata": { "inAltScreen": true, "localAgy": true }
        }),
        serde_json::json!({
            "kind": "tool-call-decided",
            "ts": 22,
            "sessionId": session_id,
            "toolCallId": "tc_ord_agy",
            "name": "terminal_read",
            "args": { "tab_id": "tab-agy" },
            "decision": "allow"
        }),
        serde_json::json!({
            "kind": "assistant-turn",
            "ts": 23,
            "sessionId": session_id,
            "text": "ORDINARY_AGY_ANSWER",
            "finishReason": "stop",
            "toolCallIds": ["tc_ord_agy"],
            "llmCallCount": 2,
            "lastAssistantFinishReason": "stop",
            "systemPromptFingerprint": { "version": "v5", "lengthBytes": 0, "hashShort": "", "hasTerminalBlock": false },
            "durationMs": 10
        }),
        // 4) 普通含 "what is antigravity-cli?" 问答不被误杀
        serde_json::json!({
            "kind": "user-input",
            "ts": 30,
            "sessionId": session_id,
            "text": "what is antigravity-cli?"
        }),
        serde_json::json!({
            "kind": "tool-call-decided",
            "ts": 31,
            "sessionId": session_id,
            "toolCallId": "tc_plain",
            "name": "list_dir",
            "args": { "path": "." },
            "decision": "allow"
        }),
        serde_json::json!({
            "kind": "tool-call-completed",
            "ts": 32,
            "sessionId": session_id,
            "toolCallId": "tc_plain",
            "name": "list_dir",
            "status": "done",
            "output": "README.md",
            "outputLength": 9,
            "outputTruncated": false
        }),
        serde_json::json!({
            "kind": "assistant-turn",
            "ts": 33,
            "sessionId": session_id,
            "text": "antigravity-cli is a local terminal agent.",
            "finishReason": "stop",
            "toolCallIds": ["tc_plain"],
            "llmCallCount": 2,
            "lastAssistantFinishReason": "stop",
            "systemPromptFingerprint": { "version": "v5", "lengthBytes": 0, "hashShort": "", "hasTerminalBlock": false },
            "durationMs": 10
        }),
    ];

    for ev in &events {
        kaya_core::audit::io::append_event_to_dir(
            tmp.path().to_path_buf(),
            session_id.to_string(),
            ev.clone(),
        )
        .await
        .unwrap();
    }

    // 本地桌面读取完整保留全部 19 条事件
    let local_events = kaya_core::audit::io::read_session_in(tmp.path(), session_id).unwrap();
    assert_eq!(local_events.len(), events.len());

    // Remote SPA 读取仅保留 session-start + 普通问答 4 条事件，零 AGY 汇报/工具残留
    let source = AuditSessionsSource {
        base_dir: tmp.path().to_path_buf(),
    };
    let remote_events = source.read_session(session_id).await.unwrap();
    let remote_dump = serde_json::to_string(&remote_events).unwrap();
    assert!(!remote_dump.contains("TAGGED_AGY_SECRET"), "{remote_dump}");
    assert!(!remote_dump.contains("TAGGED_AGY_SUMMARY"), "{remote_dump}");
    assert!(
        !remote_dump.contains("LEGACY_AGY_SCROLLBACK"),
        "{remote_dump}"
    );
    assert!(!remote_dump.contains("LEGACY_AGY_SUMMARY"), "{remote_dump}");
    assert!(
        !remote_dump.contains("ORDINARY_LOCAL_AGY_SCREEN"),
        "{remote_dump}"
    );
    assert!(
        !remote_dump.contains("ORDINARY_AGY_ANSWER"),
        "{remote_dump}"
    );
    assert!(!remote_dump.contains("tc_tagged"), "{remote_dump}");
    assert!(!remote_dump.contains("tc_legacy_rep"), "{remote_dump}");
    assert!(!remote_dump.contains("tc_ord_agy"), "{remote_dump}");

    // 保留普通 "what is antigravity-cli?" 问答与 session-start
    assert_eq!(remote_events.len(), 6);
    assert_eq!(remote_events[0]["kind"], "session-start");
    assert_eq!(remote_events[1]["kind"], "user-input");
    assert_eq!(remote_events[1]["text"], "check my active tabs");
    assert_eq!(remote_events[2]["kind"], "user-input");
    assert_eq!(remote_events[2]["text"], "what is antigravity-cli?");
    assert_eq!(remote_events[3]["toolCallId"], "tc_plain");
    assert_eq!(remote_events[4]["toolCallId"], "tc_plain");
    assert_eq!(
        remote_events[5]["text"],
        "antigravity-cli is a local terminal agent."
    );
}
