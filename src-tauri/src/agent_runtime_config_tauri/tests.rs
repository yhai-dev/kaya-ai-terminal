//! `agent_runtime_config_tauri` 的单测:生产核验通道闸、按键编码、
//! 已核验状态回灌(CRITICAL 1:Claude 的 picker 证据必须进 registry 与
//! 扇出快照)。

use kaya_core::pty::screen_frame::ScreenFrame;
use std::time::{Duration, Instant};

fn load_catalog() -> kaya_core::agents::catalog::Catalog {
    kaya_core::agents::catalog::load_catalog_from(None)
}
use kaya_core::agents::running::ProcRow;
use kaya_core::agents::runtime_config::{
    RuntimeConfigField, RuntimeConfigOutcome, RuntimeConfigPatch, RuntimeFieldFailure,
};
use kaya_core::agents::state_registry::{self, AgentRunState, AgentStateRegistry};
use kaya_core::llm::scrub::ScrubLevel;
use kaya_core::pty::interaction_watch::AgentUiStatus;

use super::{
    encode_runtime_key, instance_identity_for_pid, live_route_matches_library,
    merge_verified_values, model_route_ready, production_verified_fields, record_verified_outcome,
    runtime_route_local_keyless, split_by_verified_channels, tail_of,
};
use crate::agent_runtime::RuntimeKey;
use kaya_core::agents::instance::{process_started_at, InstanceIdentity};

fn patch_of(
    model: Option<&str>,
    thinking: Option<&str>,
    permission: Option<&str>,
) -> RuntimeConfigPatch {
    RuntimeConfigPatch {
        model: model.map(str::to_string),
        thinking: thinking.map(str::to_string),
        permission: permission.map(str::to_string),
    }
}

#[test]
fn queued_model_requires_a_live_credentialed_gateway_route() {
    assert!(model_route_ready(true, true, true, true, true, true));
    assert!(!model_route_ready(false, true, true, true, true, true));
    assert!(!model_route_ready(true, false, true, true, true, true));
    assert!(!model_route_ready(true, true, false, true, true, true));
    assert!(!model_route_ready(true, true, true, false, true, true));
    assert!(!model_route_ready(true, true, true, true, false, true));
    // 网关快照未刷新但 Keychain 已删 key:不能依旧别名切换。
    assert!(!model_route_ready(true, true, true, true, true, false));
}

/// 免 key 判定只认**该模型在 agent 精确协议下的实际路由 URL**
/// (`gateway_protocol_slice` 单一口径,2026-11-21):本地回环端点免 key,
/// 同 provider 其它切片的本地地址不得借免 key;`responses_via_chat` 把
/// codex 的入站 Responses 改向 Chat 端点后,以 Chat 端点的地址为准
/// (两种地址相反的覆盖)。
#[test]
fn local_gateway_endpoint_needs_no_api_key_for_its_agent_protocol() {
    use crate::model_library::{ChatEndpointV2, ModelProvider, ProviderEndpointV2, ProviderModel};

    fn ep(base_url: &str, wire: &str) -> ProviderEndpointV2 {
        ProviderEndpointV2 {
            base_url: base_url.into(),
            wire: wire.into(),
            enabled: true,
        }
    }
    fn chat_ep(base_url: &str) -> ChatEndpointV2 {
        ChatEndpointV2 {
            base_url: base_url.into(),
            reasoning_model: None,
            thinking: "auto".into(),
            max_context_messages: None,
            enabled: true,
        }
    }
    fn provider(
        anthropic: Option<&str>,
        openai: Option<(&str, &str)>,
        chat: Option<&str>,
    ) -> ModelProvider {
        ModelProvider {
            id: "p_keyless01".into(),
            name: "keyless".into(),
            preset_id: None,
            chat: chat.map(chat_ep),
            anthropic: anthropic.map(|u| ep(u, "chat")),
            openai: openai.map(|(u, w)| ep(u, w)),
            auth_kind: None,
            legacy_entry_id: None,
            models: vec![ProviderModel {
                id: "m".into(),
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
            }],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: std::collections::BTreeMap::new(),
        }
    }
    /// 手改库形态置偏好键(JSON 路径,不经 struct 字段)。
    fn flagged(p: &ModelProvider) -> ProviderModel {
        let mut v = serde_json::to_value(&p.models[0]).unwrap();
        v["responses_via_chat"] = serde_json::json!(true);
        serde_json::from_value(v).unwrap()
    }

    let local = "http://127.0.0.1:11434/v1";
    let remote = "https://api.example.com/v1";
    // kimi-code:chat 端点本地 → 免 key。
    let kimi_chat = provider(None, None, Some(local));
    assert!(runtime_route_local_keyless(
        "kimi-code",
        &kimi_chat,
        &kimi_chat.models[0]
    ));
    // claude-code:anthropic 本地 → 免 key;chat 本地不算(精确协议)。
    let claude_local = provider(Some(local), None, None);
    assert!(runtime_route_local_keyless(
        "claude-code",
        &claude_local,
        &claude_local.models[0]
    ));
    let claude_chat = provider(None, None, Some(local));
    assert!(!runtime_route_local_keyless(
        "claude-code",
        &claude_chat,
        &claude_chat.models[0]
    ));
    // kimi-code:openai(wire=responses)本地 + chat 远程 → Chat 入站走 chat
    // 远程,不得借本地 openai 免 key。
    let kimi_mixed = provider(None, Some((local, "responses")), Some(remote));
    assert!(!runtime_route_local_keyless(
        "kimi-code",
        &kimi_mixed,
        &kimi_mixed.models[0]
    ));
    // codex:原生 responses 本地 + chat 远程(无偏好)→ 原生优先,免 key。
    let codex_native_local = provider(None, Some((local, "responses")), Some(remote));
    assert!(runtime_route_local_keyless(
        "codex",
        &codex_native_local,
        &codex_native_local.models[0]
    ));
    // codex:原生 responses 远程 + chat 本地(无偏好)→ 原生优先,不得免 key。
    let codex_native_remote = provider(None, Some((remote, "responses")), Some(local));
    assert!(!runtime_route_local_keyless(
        "codex",
        &codex_native_remote,
        &codex_native_remote.models[0]
    ));
    // —— responses_via_chat:两种地址相反 ——
    // 原生回环 / Chat 远程 + true:实际路由 = Chat 远程 → 不得免 key。
    let via_chat_remote = provider(None, Some((local, "responses")), Some(remote));
    assert!(!runtime_route_local_keyless(
        "codex",
        &via_chat_remote,
        &flagged(&via_chat_remote)
    ));
    // 原生远程 / Chat 回环 + true:实际路由 = Chat 回环 → 命中原有本地免 key。
    let via_chat_local = provider(None, Some((remote, "responses")), Some(local));
    assert!(runtime_route_local_keyless(
        "codex",
        &via_chat_local,
        &flagged(&via_chat_local)
    ));
}

/// Codex 的快照代际复验(2026-11-21 Task 3):实际网关快照的精确别名
/// 路由(provider/model/URL/adapter)必须与库计算一致,否则保守拒绝 —
/// 防止保存刚落库、快照仍旧时让实际仍走旧远端路由的请求借到新本地
/// 切片的免 key。其他 agent 不受此分支约束。
#[test]
fn codex_live_route_must_match_library_snapshot() {
    use crate::model_library::{ChatEndpointV2, ModelProvider, ProviderEndpointV2, ProviderModel};
    use kaya_core::gateway::pipeline::Protocol;
    use kaya_core::gateway::state::{AdapterKind, CatalogEntry, EntryRoute, RouteSnapshot};

    fn ep(base_url: &str, wire: &str) -> ProviderEndpointV2 {
        ProviderEndpointV2 {
            base_url: base_url.into(),
            wire: wire.into(),
            enabled: true,
        }
    }
    fn chat_ep(base_url: &str) -> ChatEndpointV2 {
        ChatEndpointV2 {
            base_url: base_url.into(),
            reasoning_model: None,
            thinking: "auto".into(),
            max_context_messages: None,
            enabled: true,
        }
    }
    fn provider(openai: (&str, &str), chat: &str) -> ModelProvider {
        ModelProvider {
            id: "p_codex01".into(),
            name: "codex-fixture".into(),
            preset_id: None,
            chat: Some(chat_ep(chat)),
            anthropic: None,
            openai: Some(ep(openai.0, openai.1)),
            auth_kind: None,
            legacy_entry_id: None,
            models: vec![ProviderModel {
                id: "m".into(),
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
            }],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: std::collections::BTreeMap::new(),
        }
    }
    /// 手改库形态置偏好键(JSON 路径,不经 struct 字段)。
    fn flagged(p: &ModelProvider) -> ProviderModel {
        let mut v = serde_json::to_value(&p.models[0]).unwrap();
        v["responses_via_chat"] = serde_json::json!(true);
        serde_json::from_value(v).unwrap()
    }
    fn entry_route(
        base_url: &str,
        model: &str,
        adapter: Option<AdapterKind>,
        alias: &str,
    ) -> EntryRoute {
        EntryRoute {
            base_url: base_url.to_string(),
            model: model.to_string(),
            api_key: Some("real-key".to_string()),
            protocol: Some(Protocol::OpenAiResponses),
            adapter,
            route_id: format!("p_codex01:{model}"),
            alias: alias.to_string(),
            provider_id: "p_codex01".to_string(),
            auth: kaya_core::gateway::state::RouteAuth::Bearer,
            oauth_bearer: false,
            oauth_preset_id: None,
            extra_headers: Vec::new(),
            session_fallback: None,
            account_id: None,
            upstream_flavor: None,
        }
    }
    /// 快照:codex 绑定路由 + 同 (provider, model) 的目录行(Bound 优先,
    /// 目录行供 slug 解析分支)。
    fn snapshot(bound: EntryRoute, catalog_route: EntryRoute) -> RouteSnapshot {
        let catalog_model = catalog_route.model.clone();
        let key = format!("p_codex01:{catalog_model}");
        let mut routes_map = std::collections::BTreeMap::new();
        routes_map.insert(Protocol::OpenAiResponses, catalog_route);
        let mut snap = RouteSnapshot::default();
        snap.routes.insert("codex".to_string(), bound);
        snap.catalog.insert(
            key,
            CatalogEntry {
                provider_id: "p_codex01".into(),
                model_id: catalog_model,
                provider_name: "codex-fixture".into(),
                display_name: "codex-fixture (m)".into(),
                slug: Some("codex-fixture".into()),
                legacy_entry_id: None,
                routes: routes_map,
            },
        );
        snap
    }

    let local = "http://127.0.0.1:11434/v1";
    let remote = "https://api.example.com/v1";
    // 生产传入的是模型库 DTO 的**完整** `kaya/<slug>` 别名;
    // EntryRoute.alias / CatalogEntry.slug 保持不带前缀(与网关装配同形)。
    let alias_segment = "codex-fixture";
    let full_alias = "kaya/codex-fixture";

    // ① Bound 路(别名 == 绑定路由别名):一致(强制行,快照已刷新成
    // Chat 适配)→ 过。
    let p = provider((remote, "responses"), local);
    let m = flagged(&p);
    let bound = entry_route(
        local,
        "m",
        Some(AdapterKind::ResponsesToChat),
        alias_segment,
    );
    let snap = snapshot(bound.clone(), bound);
    assert!(live_route_matches_library(
        "codex", full_alias, &p, &m, &snap
    ));

    // ①′ Catalog 路(绑定是别的模型,按 slug 命中目录行):路由事实一致
    // → 过。
    let other_bound = entry_route(remote, "other", None, "other-bound");
    let catalog_route = entry_route(
        local,
        "m",
        Some(AdapterKind::ResponsesToChat),
        alias_segment,
    );
    let snap_catalog = snapshot(other_bound, catalog_route);
    assert!(live_route_matches_library(
        "codex",
        full_alias,
        &p,
        &m,
        &snap_catalog
    ));

    // ② 混合代际窗口:库已强制走本地 Chat,快照仍旧按远端原生路由 →
    // 拒绝(不得让旧远端路由借到新本地切片的免 key)。
    let stale_bound = entry_route(remote, "m", None, alias_segment);
    let snap_stale = snapshot(stale_bound.clone(), stale_bound);
    assert!(!live_route_matches_library(
        "codex",
        full_alias,
        &p,
        &m,
        &snap_stale
    ));

    // ③ 反向窗口:库已清除强制(走远端原生),快照仍按本地 Chat 适配 →
    // 拒绝。
    let p2 = provider((remote, "responses"), local);
    let stale_adapted = entry_route(
        local,
        "m",
        Some(AdapterKind::ResponsesToChat),
        alias_segment,
    );
    let snap_stale2 = snapshot(stale_adapted.clone(), stale_adapted);
    assert!(!live_route_matches_library(
        "codex",
        full_alias,
        &p2,
        &p2.models[0],
        &snap_stale2
    ));

    // ④ 快照没有 codex 路由(绑定未投影)→ 保守拒绝。
    let mut snap_empty = RouteSnapshot::default();
    snap_empty.catalog = snap_stale2.catalog.clone();
    assert!(!live_route_matches_library(
        "codex",
        full_alias,
        &p,
        &m,
        &snap_empty
    ));

    // ⑤ 其他 agent 不受 Codex 分支约束。
    assert!(live_route_matches_library(
        "kimi-code",
        full_alias,
        &p,
        &m,
        &snap_empty
    ));

    // ⑥ 无前缀裸别名(`codex-fixture`)不是可解析别名 → 保守拒绝
    // (回归:helper 不得自行拼 `kaya/`,生产传入的已是完整别名)。
    let consistent = entry_route(
        local,
        "m",
        Some(AdapterKind::ResponsesToChat),
        alias_segment,
    );
    let snap_consistent = snapshot(consistent.clone(), consistent);
    assert!(!live_route_matches_library(
        "codex",
        alias_segment,
        &p,
        &m,
        &snap_consistent
    ));

    // ⑦ 实质不符(模型 id 不同)→ 拒绝。
    let wrong_model = entry_route(
        local,
        "other",
        Some(AdapterKind::ResponsesToChat),
        alias_segment,
    );
    let snap_wrong = snapshot(wrong_model.clone(), wrong_model);
    assert!(!live_route_matches_library(
        "codex",
        full_alias,
        &p,
        &m,
        &snap_wrong
    ));
}

/// Codex 的**模型**、**思考强度**与 **Permission** 都已取得隔离环境
/// codex-cli 0.166.0 真机证据(直参 / 原生 picker + 新鲜 `/status` 核验
/// + 三实例 session-only 验收);Permission 只开放闭集里的 `auto` 与
/// `read only` 两个 preset。
#[test]
fn codex_all_three_fields_are_verifiable() {
    let verified = production_verified_fields("codex");
    assert!(verified.contains(&RuntimeConfigField::Model));
    assert!(verified.contains(&RuntimeConfigField::Thinking));
    assert!(verified.contains(&RuntimeConfigField::Permission));
    assert_eq!(verified.len(), 3, "codex 三项都已取证:{verified:?}");
}

/// OpenCode 的模型已取得隔离环境 1.19.5 真机证据(**样式焦点证据**):
/// `/models` 对话框的行焦点是背景色,目标行由完整行锚点唯一定位,提交前
/// 必须确认弹层里唯一的 focused-row 背景落在目标行上。
#[test]
fn opencode_all_three_fields_are_verifiable() {
    let verified = production_verified_fields("opencode");
    assert!(verified.contains(&RuntimeConfigField::Model));
    assert!(verified.contains(&RuntimeConfigField::Thinking));
    assert!(verified.contains(&RuntimeConfigField::Permission));
    assert_eq!(verified.len(), 3, "opencode 三项都已取证:{verified:?}");
}

/// Claude三项保留；Kimi三项也保留（Permission 已取得隔离环境
/// Kimi Code 2.5.0 三实例 session-only 证据）。
#[test]
fn claude_and_kimi_keep_only_evidenced_channels() {
    for agent_id in ["claude-code", "kimi-code"] {
        let verified = production_verified_fields(agent_id);
        assert_eq!(verified.len(), 3, "{agent_id}");
        assert!(verified.contains(&RuntimeConfigField::Model));
        assert!(verified.contains(&RuntimeConfigField::Thinking));
        assert!(verified.contains(&RuntimeConfigField::Permission));
    }
    // 未声明控制面的 agent:一项都没有。
    assert!(production_verified_fields("some-other-agent").is_empty());
}

/// 拆分:可核验的字段进执行补丁,其余进字段级 unsupported。
///
/// Kimi 三项都可核验 → 整批进执行补丁,零失败项。
#[test]
fn kimi_permission_is_executable_after_session_only_evidence() {
    let (executable, failures) = split_by_verified_channels(
        "kimi-code",
        &patch_of(Some("kaya/mock"), Some("high"), Some("never ask")),
    );
    assert_eq!(executable.model.as_deref(), Some("kaya/mock"));
    assert_eq!(executable.thinking.as_deref(), Some("high"));
    assert_eq!(executable.permission.as_deref(), Some("never ask"));
    assert!(failures.is_empty(), "{failures:?}");
    // 权限字段单独提交也走执行通道(不再被前置拆掉)。
    let (permission_only, permission_failures) =
        split_by_verified_channels("kimi-code", &patch_of(None, None, Some("manual")));
    assert_eq!(permission_only.permission.as_deref(), Some("manual"));
    assert!(permission_failures.is_empty(), "{permission_failures:?}");
}

#[test]
fn split_marks_unverifiable_fields_unsupported() {
    // codex 三项都已取证(0.166.0 真机证据);未声明控制面的字段才拆掉。
    let (executable, failures) = split_by_verified_channels(
        "codex",
        &patch_of(Some("kaya/gpt"), Some("high"), Some("auto")),
    );
    assert_eq!(executable.model.as_deref(), Some("kaya/gpt"));
    assert_eq!(executable.thinking.as_deref(), Some("high"));
    assert_eq!(executable.permission.as_deref(), Some("auto"));
    assert!(failures.is_empty(), "{failures:?}");
    // 闭集外的权限值在前端就被拒(数据层闭集闸),不进执行通道。
    let (_closed, closed_failures) =
        split_by_verified_channels("codex", &patch_of(None, None, Some("full access")));
    assert!(closed_failures.is_empty(), "{closed_failures:?}");
}

/// 全字段都不可核验 → 执行补丁为空(零写入)。
///
/// 未声明控制面的 agent 才走这条路(OpenCode / Codex 的三项都已有真机
/// 证据)。
#[test]
fn split_yields_empty_patch_when_nothing_is_verifiable() {
    let (executable, failures) =
        split_by_verified_channels("some-other-agent", &patch_of(Some("kaya/x"), None, None));
    assert!(executable.requested().is_empty());
    assert_eq!(failures.len(), 1);
}

/// 按键编码:raw 终端里与用户敲的键等价。
#[test]
fn runtime_keys_encode_to_terminal_bytes() {
    assert_eq!(encode_runtime_key(&RuntimeKey::Enter), b"\r".to_vec());
    assert_eq!(encode_runtime_key(&RuntimeKey::Escape), vec![0x1b]);
    assert_eq!(encode_runtime_key(&RuntimeKey::Tab), b"\t".to_vec());
    assert_eq!(
        encode_runtime_key(&RuntimeKey::BackTab),
        vec![0x1b, b'[', b'Z']
    );
    assert_eq!(encode_runtime_key(&RuntimeKey::Up), vec![0x1b, b'[', b'A']);
    assert_eq!(
        encode_runtime_key(&RuntimeKey::Down),
        vec![0x1b, b'[', b'B']
    );
    assert_eq!(
        encode_runtime_key(&RuntimeKey::Left),
        vec![0x1b, b'[', b'D']
    );
    assert_eq!(
        encode_runtime_key(&RuntimeKey::Right),
        vec![0x1b, b'[', b'C']
    );
    // Claude 的 session-only 提交键是普通 `s`;Kimi 的是 Alt+S。
    assert_eq!(encode_runtime_key(&RuntimeKey::Char('s')), b"s".to_vec());
    assert_eq!(encode_runtime_key(&RuntimeKey::Alt('s')), vec![0x1b, b's']);
    // Ctrl+T(OpenCode 变体循环)。
    assert_eq!(encode_runtime_key(&RuntimeKey::Ctrl('t')), vec![0x14]);
    assert_eq!(
        encode_runtime_key(&RuntimeKey::Text("/model".into())),
        b"/model".to_vec()
    );
}

/// 尾部截取:状态栏解析只看尾部 N 行(watcher 同口径)。
#[test]
fn tail_of_keeps_last_lines() {
    let text = "a\nb\nc\nd";
    assert_eq!(tail_of(text, 2), "c\nd");
    assert_eq!(tail_of(text, 99), text);
}

/// **CRITICAL 1**:Claude 的状态栏只有 Permission(实测:状态栏没有模型
/// 段),模型 / 思考的证据在 picker 里 —— 已核验生效的两个字段必须
/// 进 registry,并出现在扇出的快照里。
#[test]
fn claude_picker_verified_fields_reach_registry_and_snapshot() {
    let _home_lock = crate::HOME_LOCK.lock();
    let _home = RuntimeStatusTestHome::new();
    let registry: AgentStateRegistry = state_registry::new_agent_state_registry();
    state_registry::seed(
        &registry,
        "t1",
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        Vec::new(),
        None,
    );
    // 执行结果:模型 / 思考核验通过;状态栏只给出 Permission。
    let mut outcome = RuntimeConfigOutcome {
        applied: vec![RuntimeConfigField::Model, RuntimeConfigField::Thinking],
        failed: Vec::new(),
        status: AgentUiStatus {
            permission: Some("manual".into()),
            ..Default::default()
        },
    };
    let patch = patch_of(Some("kaya/deepseek-flash"), Some("high"), None);
    let recorded = record_verified_outcome(
        &mut outcome,
        &patch,
        &registry,
        "t1",
        "claude-code",
        true,
        Some("7:0".to_string()),
    )
    .expect("实例没换,不该报错");
    assert!(recorded, "已核验字段必须写进 registry");
    // outcome 里也带上(前端拿得到)。
    assert_eq!(outcome.status.model.as_deref(), Some("kaya/deepseek-flash"));
    assert_eq!(outcome.status.thinking.as_deref(), Some("high"));
    // registry 里也有。
    let verified = state_registry::verified_runtime_status(&registry, "t1").unwrap();
    assert_eq!(verified.model.as_deref(), Some("kaya/deepseek-flash"));
    assert_eq!(verified.thinking.as_deref(), Some("high"));
    // 扇出的快照(前端与桌面快照共用同一份状态)里也有。
    let merged = crate::interaction_watch_tauri::finalize_ui_status_for_registry(
        "claude-code",
        "t1",
        &registry,
        ScrubLevel::Strict,
    );
    assert_eq!(merged.model.as_deref(), Some("kaya/deepseek-flash"));
    assert_eq!(merged.thinking.as_deref(), Some("high"));
}

/// 状态栏**已有**该字段时:状态栏的值优先(它更新鲜)。
#[test]
fn screen_value_wins_over_requested_value() {
    let outcome = RuntimeConfigOutcome {
        applied: vec![RuntimeConfigField::Model],
        failed: Vec::new(),
        status: AgentUiStatus {
            model: Some("DeepSeek-offical".into()),
            ..Default::default()
        },
    };
    let patch = patch_of(Some("kaya/deepseek-flash"), None, None);
    let merged = merge_verified_values(&outcome, &patch);
    assert_eq!(merged.model.as_deref(), Some("DeepSeek-offical"));
}

/// 实例在执行期间被换 → 不写 registry(旧核验结果作废)。
#[test]
fn changed_instance_does_not_record_verified_status() {
    let registry: AgentStateRegistry = state_registry::new_agent_state_registry();
    state_registry::seed(
        &registry,
        "t1",
        "kimi-code",
        AgentRunState::Idle,
        String::new(),
        Vec::new(),
        None,
    );
    let mut outcome = RuntimeConfigOutcome {
        applied: vec![RuntimeConfigField::Model],
        failed: Vec::new(),
        // 状态栏**有**模型段(否则「没记录」可能只是因为状态为空,测不到
        // 实例闸)。
        status: AgentUiStatus {
            model: Some("K3".into()),
            ..Default::default()
        },
    };
    let err = record_verified_outcome(
        &mut outcome,
        &patch_of(Some("kaya/x"), None, None),
        &registry,
        "t1",
        "kimi-code",
        false, // 实例已换
        Some("7:0".to_string()),
    )
    .expect_err("实例已换必须报 instance_changed");
    assert_eq!(err, "agent_runtime_instance_changed");
    assert!(state_registry::verified_runtime_status(&registry, "t1").is_none());
    // 目标值属于**旧实例** → 不得合成进 outcome(那是假状态);只保留
    // 真正观察到的值(屏幕解析出来的那个)。
    assert_eq!(
        outcome.status.model.as_deref(),
        Some("K3"),
        "实例已换时不得把目标值合成进状态"
    );
}

/// 没有字段核验通过 → 不写 registry(没有事实)。
#[test]
fn nothing_applied_records_nothing() {
    let registry: AgentStateRegistry = state_registry::new_agent_state_registry();
    state_registry::seed(
        &registry,
        "t1",
        "kimi-code",
        AgentRunState::Idle,
        String::new(),
        Vec::new(),
        None,
    );
    let mut outcome = RuntimeConfigOutcome {
        applied: Vec::new(),
        failed: vec![RuntimeFieldFailure {
            field: RuntimeConfigField::Model,
            code: "agent_runtime_verify_failed".into(),
            evidence: None,
        }],
        status: AgentUiStatus::default(),
    };
    let recorded = record_verified_outcome(
        &mut outcome,
        &patch_of(Some("kaya/x"), None, None),
        &registry,
        "t1",
        "kimi-code",
        true,
        Some("7:0".to_string()),
    )
    .expect("实例没换,不该报错");
    assert!(!recorded);
    assert!(state_registry::verified_runtime_status(&registry, "t1").is_none());
}

/// **同 agent 换实例**后,旧实例的已验证状态不得再发出去(它是假事实)。
#[test]
fn same_agent_replacement_blocks_publish() {
    let registry: AgentStateRegistry = state_registry::new_agent_state_registry();
    state_registry::seed(
        &registry,
        "t1",
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        Vec::new(),
        None,
    );
    // 旧实例(代号 111)核验过一份状态。
    state_registry::record_verified_runtime_status(
        &registry,
        "t1",
        "claude-code",
        Some("111:0".to_string()),
        AgentUiStatus {
            model: Some("old-instance-model".into()),
            ..Default::default()
        },
    );
    // 当前实例是 222(同 agent 换实例)→ 旧状态不得发出去。
    assert!(!super::verified_status_publishable(
        &registry,
        "t1",
        "claude-code",
        Some("222:0"),
    ));
    // 代号一致 → 可发。
    assert!(super::verified_status_publishable(
        &registry,
        "t1",
        "claude-code",
        Some("111:0"),
    ));
}

/// **采样期间前台换了**(A → B)→ 两份读数不一致:身份与实例不得撕裂。
#[test]
fn foreground_sample_rejects_change_between_captures() {
    let catalog = load_catalog();
    let rows = || Vec::<ProcRow>::new();
    // 表读取前后的前台进程组不同 → 两份读数不一致(上层判「实例已换」)。
    let pgids = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let readings = super::foreground_readings(
        {
            let pgids = pgids.clone();
            move || {
                let index = pgids.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(if index == 0 { 4242 } else { 4243 })
            }
        },
        rows,
        &catalog,
        false,
        Some(1),
    )
    .expect("表里没有进程时只是读不到,不是撕裂");
    assert_ne!(readings.before, readings.after);
}

/// 采样一致时:身份与实例来自**同一份快照**(unix:实例 = 前台进程组)。
#[test]
fn foreground_sample_keeps_agent_and_instance_consistent() {
    let catalog = load_catalog();
    let rows = || {
        vec![ProcRow {
            pid: 4242,
            ppid: 1,
            tokens: vec!["claude".into()],
            shim_tokens: Vec::new(),
            script_segments: Vec::new(),
            native_command: None,
        }]
    };
    let readings =
        super::foreground_readings(|| Some(4242), rows, &catalog, false, Some(1)).unwrap();
    assert_eq!(readings.before.agent_id.as_deref(), Some("claude-code"));
    assert_eq!(readings.before.instance_pid, Some(4242));
    assert_eq!(readings.after.agent_id.as_deref(), Some("claude-code"));
    assert_eq!(readings.after.instance_pid, Some(4242));
}

/// 画面读取失败的两形态:**pane 真没了** → 实例已换(Exited);**瞬时不可用**
/// → 不是空闲(Busy,可重试)。
#[test]
fn screen_errors_distinguish_gone_from_transient() {
    use super::ScreenError;
    assert_eq!(
        super::screen_error_verdict(&ScreenError::Gone),
        crate::agent_runtime::RuntimeSessionState::Exited
    );
    assert_eq!(
        super::screen_error_verdict(&ScreenError::Unavailable),
        crate::agent_runtime::RuntimeSessionState::Busy
    );
    // 单步等待:Gone → 错误(实例已换)。
    // Unavailable → **在同一步内重试**(不再是「单步超时」):它既不是
    // 「画面没变」也不是「实例已换」—— 见
    // `transient_screen_unavailable_is_retried_inside_the_same_step`。
    assert!(ScreenError::Gone != ScreenError::Unavailable);
}

/// 渲染超预算 → 「这一次没赶上」(瞬时不可用),不返回陈旧画面。
#[test]
fn render_overrun_is_transient_unavailable() {
    use super::ScreenError;
    let past = std::time::Instant::now() - Duration::from_millis(1);
    assert_eq!(
        super::render_within_deadline(past).unwrap_err(),
        ScreenError::Unavailable
    );
    assert!(
        super::render_within_deadline(std::time::Instant::now() + Duration::from_secs(1)).is_ok()
    );
}

/// **早期 refresh 失败**也要清掉旧实例的核验事实 —— 同一 pane 上旧
/// 实例留下的状态是假事实(只压住一次扇出不够:它会一直挂在卡片上)。
#[test]
fn early_refresh_failure_clears_stale_verified_facts() {
    let registry: AgentStateRegistry = state_registry::new_agent_state_registry();
    state_registry::seed(
        &registry,
        "t1",
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        Vec::new(),
        None,
    );
    state_registry::record_verified_runtime_status(
        &registry,
        "t1",
        "claude-code",
        Some("111:0".to_string()),
        AgentUiStatus {
            model: Some("old-instance-model".into()),
            ..Default::default()
        },
    );
    assert!(state_registry::verified_runtime_status(&registry, "t1").is_some());
    // refresh 发现「不是同一个实例」→ 统一处置:作废 + 返回固定码。
    let code = super::handle_refresh_failure(
        &registry,
        "t1",
        "claude-code",
        "agent_runtime_instance_changed".to_string(),
    );
    assert_eq!(code, "agent_runtime_instance_changed");
    assert!(
        state_registry::verified_runtime_status(&registry, "t1").is_none(),
        "早期失败也必须清掉旧实例的核验事实"
    );
}

/// **扇出复核不一致**同样要清掉旧事实(不只是压住那次扇出)。
#[test]
fn fanout_mismatch_clears_stale_verified_facts() {
    let registry: AgentStateRegistry = state_registry::new_agent_state_registry();
    state_registry::seed(
        &registry,
        "t1",
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        Vec::new(),
        None,
    );
    state_registry::record_verified_runtime_status(
        &registry,
        "t1",
        "claude-code",
        Some("111:0".to_string()),
        AgentUiStatus {
            model: Some("old-instance-model".into()),
            ..Default::default()
        },
    );
    // 现场代号对不上(执行期间换了实例)→ 不可扇出 + 事实作废。
    assert!(!super::prepare_verified_fanout(
        &registry,
        "t1",
        "claude-code",
        Some("222:0"),
        false,
    ));
    assert!(
        state_registry::verified_runtime_status(&registry, "t1").is_none(),
        "扇出不一致必须清掉旧实例的核验事实"
    );

    // 一致 → 可扇出,事实保留。
    state_registry::record_verified_runtime_status(
        &registry,
        "t1",
        "claude-code",
        Some("222:0".to_string()),
        AgentUiStatus {
            model: Some("new-instance-model".into()),
            ..Default::default()
        },
    );
    assert!(super::prepare_verified_fanout(
        &registry,
        "t1",
        "claude-code",
        Some("222:0"),
        true,
    ));
    assert!(state_registry::verified_runtime_status(&registry, "t1").is_some());
}

/// 代号**没记录过**时不得当成当前实例的事实(必须精确等于 Some(代号))。
#[test]
fn publishable_rejects_missing_recorded_generation() {
    let registry: AgentStateRegistry = state_registry::new_agent_state_registry();
    state_registry::seed(
        &registry,
        "t1",
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        Vec::new(),
        None,
    );
    // 没有记录过任何已验证状态 → 代号是 None。
    assert!(!super::verified_status_publishable(
        &registry,
        "t1",
        "claude-code",
        Some("111:0"),
    ));
    // 记过一份(代号 111)→ 代号 111 可发,222 不可发。
    state_registry::record_verified_runtime_status(
        &registry,
        "t1",
        "claude-code",
        Some("111:0".to_string()),
        AgentUiStatus {
            model: Some("m".into()),
            ..Default::default()
        },
    );
    assert!(super::verified_status_publishable(
        &registry,
        "t1",
        "claude-code",
        Some("111:0"),
    ));
    assert!(!super::verified_status_publishable(
        &registry,
        "t1",
        "claude-code",
        Some("222:0"),
    ));
}

/// **核验路径**:会话报「实例没了 / 被换」→ 字段失败必须是
/// `agent_runtime_instance_changed`(旧意图作废),而不是可重试的
/// `agent_runtime_verify_failed`。
#[test]
fn driver_propagates_gone_verification_as_instance_changed() {
    use crate::agent_runtime::{Driver, RuntimeSession, RuntimeSessionState};
    use kaya_core::agents::runtime_config::RuntimeConfigOutcome;

    struct GoneSession;
    impl RuntimeSession for GoneSession {
        fn agent_id(&self) -> &str {
            "claude-code"
        }
        fn state(&self) -> RuntimeSessionState {
            RuntimeSessionState::Idle
        }
        fn read_screen(&mut self) -> Result<String, String> {
            Ok("screen".into())
        }
        fn write_key(&mut self, _key: RuntimeKey) -> Result<(), String> {
            Ok(())
        }
        fn verified_status(&mut self) -> Result<AgentUiStatus, String> {
            Err(format!(
                "{}该 tab 已不存在",
                crate::agent_runtime::RUNTIME_SESSION_ERR_GONE
            ))
        }
        fn instance_generation(&self) -> String {
            "7:0".to_string()
        }
        fn model_target(
            &mut self,
            _alias: &str,
        ) -> Result<Option<kaya_core::agents::runtime_config::ModelTarget>, String> {
            Ok(None)
        }
    }

    let mut session = GoneSession;
    let mut drv = Driver::new(&mut session, "claude-code");
    let err = drv.verified_status().expect_err("实例没了必须失败");
    assert_eq!(err.code, "agent_runtime_instance_changed");
    let _ = RuntimeConfigOutcome::default();
}

/// 核验路径:瞬时不可用 → 可重试的 verify_failed(不是 instance_changed)。
#[test]
fn driver_keeps_transient_verification_as_verify_failed() {
    use crate::agent_runtime::{Driver, RuntimeSession, RuntimeSessionState};

    struct TransientSession;
    impl RuntimeSession for TransientSession {
        fn agent_id(&self) -> &str {
            "claude-code"
        }
        fn state(&self) -> RuntimeSessionState {
            RuntimeSessionState::Idle
        }
        fn read_screen(&mut self) -> Result<String, String> {
            Ok("screen".into())
        }
        fn write_key(&mut self, _key: RuntimeKey) -> Result<(), String> {
            Ok(())
        }
        fn verified_status(&mut self) -> Result<AgentUiStatus, String> {
            Err(format!(
                "{}画面暂不可读",
                crate::agent_runtime::RUNTIME_SESSION_ERR_UNAVAILABLE
            ))
        }
        fn instance_generation(&self) -> String {
            "7:0".to_string()
        }
        fn model_target(
            &mut self,
            _alias: &str,
        ) -> Result<Option<kaya_core::agents::runtime_config::ModelTarget>, String> {
            Ok(None)
        }
    }

    let mut session = TransientSession;
    let mut drv = Driver::new(&mut session, "claude-code");
    let err = drv.verified_status().expect_err("瞬时不可读必须失败");
    assert_eq!(err.code, "agent_runtime_verify_failed");
}

/// 读屏的硬上限常量必须是「有界」的(不是无限等待)。
#[test]
fn screen_read_budget_is_bounded() {
    assert!(super::RUNTIME_SCREEN_READ_TIMEOUT <= Duration::from_secs(2));
    assert!(super::RUNTIME_WRITE_TIMEOUT <= Duration::from_secs(2));
}

/// 实例读数与执行路径**共用**同一套代号算法(Task 5 fix round 1)。
///
/// 前端保存时记下的号必须与执行时复核的号**同一个数** —— 两边算法哪怕
/// 差一点,那道闸就会永远判「不符」(功能全废)或永远判「相符」(保护
/// 落空)。两处都走 `instance_identity_for_pid`,这条测试把它钉住。
#[test]
fn instance_read_generation_matches_execution_formula() {
    let pid = std::process::id() as i32;
    let expected = InstanceIdentity {
        pid,
        started_at: process_started_at(pid),
    }
    .generation();
    assert_eq!(instance_identity_for_pid(pid).generation(), expected);
    // 另一个 pid → 另一个代号(取不到启动时间时退化成 pid,仍分得开)。
    assert_ne!(instance_identity_for_pid(pid + 1).generation(), expected);
}

// ============================================================================
// 2026-10-30 最终评审 IMPORTANT 3:执行必须有界,不得无限等
// ============================================================================
//
// 旧顺序:先 `domain.acquire().unwrap()`(**无期限**)→ 再取运行时单飞。后果:
// 第二次调用无限期等在写入域上 —— 「已经在途」变成「界面卡住」。
//
// 新顺序:单飞先行(不等待,立刻 busy)→ 再**有界**地取写入域。

/// 第二次调用:单飞先行 → **立刻**返回 `agent_runtime_busy`,不得等
/// 写入域。
#[test]
fn second_invocation_returns_busy_without_waiting_for_the_domain() {
    let executions = super::RuntimeExecutions::new();
    let domain = kaya_core::pty::pane_writer::PaneWriteDomain::new();
    // 第一次执行占住单飞与写入域。
    let (_guard, _pane) = super::acquire_execution_slots(
        &executions,
        "p1",
        &domain,
        Instant::now() + Duration::from_secs(1),
    )
    .expect("第一次应拿到槽位");
    // 第二次:写入域仍被占着,但**单飞**先命中 → 立刻 busy。
    //
    // 域的截止时间给 30s:若实现先去等域,这次调用会挂 30s(测试会以
    // 远超下面的上界失败);正确实现是立刻返回。
    let started = Instant::now();
    let err = super::acquire_execution_slots(
        &executions,
        "p1",
        &domain,
        Instant::now() + Duration::from_secs(30),
    )
    .expect_err("同 pane 的第二次执行必须被单飞挡下");
    assert_eq!(err, "agent_runtime_busy");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "第二次调用必须立刻返回,不得等写入域(实际 {:?})",
        started.elapsed()
    );
}

/// 写入域被**别的写路径**(用户终端输入 / chat 转发)占着时:到期返回固定
/// 的可重试竞争码,**不无限等**。
#[test]
fn domain_contention_returns_busy_after_the_deadline() {
    let executions = super::RuntimeExecutions::new();
    let domain = kaya_core::pty::pane_writer::PaneWriteDomain::new();
    // 别的写路径占着域(单飞没被占 —— 这是另一条路径)。
    let _pane = domain.acquire().unwrap();
    let started = Instant::now();
    let err = super::acquire_execution_slots(
        &executions,
        "p1",
        &domain,
        Instant::now() + Duration::from_millis(300),
    )
    .expect_err("域被占着且到期 → 必须报竞争码");
    assert_eq!(err, "agent_runtime_busy");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(200),
        "必须等到截止时间才放弃:{elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "到期即放弃,不得无限等:{elapsed:?}"
    );
}

/// 单飞与域都在空闲时:正常拿到两个槽位。
#[test]
fn execution_slots_are_granted_when_idle() {
    let executions = super::RuntimeExecutions::new();
    let domain = kaya_core::pty::pane_writer::PaneWriteDomain::new();
    let (_guard, _pane) = super::acquire_execution_slots(
        &executions,
        "p1",
        &domain,
        Instant::now() + Duration::from_secs(1),
    )
    .expect("空闲时应拿到槽位");
    assert!(executions.is_running("p1"));
    // 别的 pane 不受影响(写入域是 **per-pane** 的 —— 生产上 p2 有自己的域)。
    let domain2 = kaya_core::pty::pane_writer::PaneWriteDomain::new();
    let (_guard2, _pane2) = super::acquire_execution_slots(
        &executions,
        "p2",
        &domain2,
        Instant::now() + Duration::from_secs(1),
    )
    .expect("别的 pane 不受同 pane 单飞影响");
}

// ============================================================================
// 状态裁决纯函数(2026-10-30 review I1/M3)
// ============================================================================

/// Claude 空闲帧:分隔线 + 空输入行 + 状态行(catalog 注释里的实测形态)。
const CLAUDE_IDLE_TAIL: &str = "\
────────────────────────────
❯
⏵⏵ auto mode on (shift+tab to cycle)";

/// Claude **忙碌**帧:工作提示在屏,但**空输入行照常在屏** —— 官方文档
/// 明写工作期间也能打字(回车把消息排队)。这正是旧实现的漏洞:注册表
/// 只作否决时,冷启动撞上「agent 正在干活」→ 注册表停在 `Running` →
/// 执行器退化成「单帧命中 idle_patterns 即空闲」→ 往忙碌 agent 里打
/// `/model`,给用户塞一条排队消息。
const CLAUDE_BUSY_TAIL: &str = "\
✻ Cogitating… (esc to interrupt)
────────────────────────────
❯
⏵⏵ auto mode on (shift+tab to cycle)";

fn claude_watcher() -> kaya_core::pty::interaction_watch::InteractionWatcher {
    let catalog = load_catalog();
    kaya_core::pty::interaction_watch::InteractionWatcher::new(&catalog).0
}

/// 忙碌帧 + 注册表未报 Idle → **Busy**(2026-10-30 review I1 的核心断言)。
#[test]
fn busy_frame_is_not_idle_without_registry_idle() {
    let watcher = claude_watcher();
    // 前提:单帧 idle 判定确实会命中(空输入行常驻)—— 这正是漏洞来源。
    assert!(
        watcher.is_idle("claude-code", &ScreenFrame::for_test(CLAUDE_BUSY_TAIL, 0)),
        "帧形态前提:忙碌帧里的空输入行会让单帧 idle 判定命中"
    );
    assert_eq!(
        super::decide_runtime_state(
            "claude-code",
            &ScreenFrame::for_test(CLAUDE_BUSY_TAIL, 0),
            &watcher,
            false
        ),
        super::RuntimeSessionState::Busy,
        "注册表未报 Idle 时一律判 Busy,绝不能往忙碌 agent 里打字"
    );
}

/// 空闲帧 + 注册表报了 Idle → `Idle`(正常路径不被误伤)。
#[test]
fn idle_frame_with_registry_idle_is_idle() {
    let watcher = claude_watcher();
    assert_eq!(
        super::decide_runtime_state(
            "claude-code",
            &ScreenFrame::for_test(CLAUDE_IDLE_TAIL, 0),
            &watcher,
            true
        ),
        super::RuntimeSessionState::Idle
    );
}

/// 空闲帧但注册表没报 Idle → `Busy`(默认拒绝式:注册表是必要条件)。
#[test]
fn idle_frame_without_registry_idle_is_busy() {
    let watcher = claude_watcher();
    assert!(
        watcher.is_idle("claude-code", &ScreenFrame::for_test(CLAUDE_IDLE_TAIL, 0)),
        "帧形态前提:空闲帧命中 idle 判定"
    );
    assert_eq!(
        super::decide_runtime_state(
            "claude-code",
            &ScreenFrame::for_test(CLAUDE_IDLE_TAIL, 0),
            &watcher,
            false
        ),
        super::RuntimeSessionState::Busy,
        "注册表未报 Idle(冷启动 / 菜单被解答后)时不得凭单帧就判空闲"
    );
}

/// waiting 菜单在屏 → `Waiting`(优先于空闲判定)。
#[test]
fn waiting_frame_is_waiting() {
    let watcher = claude_watcher();
    let tail = "Do you want to proceed?\n1. Yes\n2. No";
    assert_eq!(
        super::decide_runtime_state(
            "claude-code",
            &ScreenFrame::for_test(tail, 0),
            &watcher,
            false
        ),
        super::RuntimeSessionState::Waiting
    );
}

#[test]
fn bounded_read_timeout_rejects_overlap_and_discards_late_result() {
    let gate = std::sync::Arc::new(super::RuntimeReadGate::default());
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let result = gate.run_until(Instant::now() + Duration::from_millis(20), move || {
        // 由用例释放，避免并发编译使主线程晚于200ms回来时工作已经自行结束。
        // 主线程断言失败也会drop sender，worker不会遗留。
        let _ = release_rx.recv();
        7
    });
    assert!(result.is_err());
    let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let marked = started.clone();
    assert!(gate
        .run_until(Instant::now() + Duration::from_secs(1), move || {
            marked.store(true, std::sync::atomic::Ordering::SeqCst);
        })
        .is_err());
    assert!(!started.load(std::sync::atomic::Ordering::SeqCst));
    release_tx.send(()).unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while gate.active.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    assert_eq!(gate.run_until(until, || 9).unwrap(), 9);
}

struct RefreshWriteProbe(std::sync::Arc<std::sync::atomic::AtomicUsize>);
impl std::io::Write for RefreshWriteProbe {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .fetch_add(bytes.len(), std::sync::atomic::Ordering::SeqCst);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn refresh_fixture(
    gate: std::sync::Arc<super::RuntimeReadGate>,
    identity: std::sync::Arc<dyn Fn(i32) -> InstanceIdentity + Send + Sync>,
    deadline: Instant,
) -> (
    tauri::App<tauri::test::MockRuntime>,
    super::PtyRuntimeSession<tauri::test::MockRuntime>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::{atomic::AtomicBool, Arc};
    let app = tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .unwrap();
    let written = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let writer: kaya_core::pty::session::SharedWriter = Arc::new(parking_lot::Mutex::new(
        Box::new(RefreshWriteProbe(written.clone())),
    ));
    let domain = kaya_core::pty::PaneWriteDomain::new();
    let alive = Arc::new(AtomicBool::new(true));
    let writers = kaya_core::pty::TerminalWriterStore::default();
    writers.insert(
        "fixture".into(),
        kaya_core::pty::writer_store::WriterEntry {
            writer: writer.clone(),
            domain: domain.clone(),
            alive: alive.clone(),
            fg_fd: kaya_core::pty::FgDetectFd::for_test(),
        },
    );
    let continuation_check = writers
        .automatic_continuation_check("fixture", "4242:100", &domain, "claude-code")
        .unwrap();
    let mut session = super::PtyRuntimeSession::new(
        app.handle().clone(),
        "fixture".into(),
        "claude-code".into(),
        writer,
        domain,
        alive,
        Default::default(),
        writers,
        load_catalog(),
        state_registry::new_agent_state_registry(),
        deadline,
    );
    session.read_gate = gate;
    session.continuation_check = continuation_check;
    session.read_hooks = Some(super::RuntimeReadHooks {
        foreground: Arc::new(|| {
            // 一次观察 = before / after 两份读数(同一份进程表解释出的两次
            // 前台进程组采样)。
            let sample = super::ForegroundSample {
                agent_id: Some("claude-code".into()),
                instance_pid: Some(4242),
            };
            Ok(super::ForegroundReadings {
                before: sample.clone(),
                after: sample,
            })
        }),
        identity,
        death: Arc::new(|_pid| false),
    });
    (app, session, written)
}

fn observe_runtime_screen(session: &mut super::PtyRuntimeSession<tauri::test::MockRuntime>) {
    use crate::agent_runtime::RuntimeSession;
    if kaya_core::pty::history::get_history_entry(&session.history, "fixture").is_none() {
        let mut history = kaya_core::pty::history::TerminalHistoryEntry::new(std::sync::Arc::new(
            std::sync::atomic::AtomicBool::new(true),
        ));
        history.feed("result\r\n❯ \r\nfooter\x1b[2;3H".as_bytes());
        session.history.lock().unwrap().insert(
            "fixture".into(),
            std::sync::Arc::new(std::sync::Mutex::new(history)),
        );
    }
    // 与真实Driver的read/observe一致，写前保留据以选择本键的原控件画面。
    session.read_screen().unwrap();
}

#[test]
fn runtime_key_styles_text_read_preserves_styled_poll_baseline() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::Arc;
    let (_app, mut session, _) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(2),
    );
    session.refresh().unwrap();
    observe_runtime_screen(&mut session);
    session.read_styled_screen().unwrap().unwrap();
    session.read_screen().unwrap();
    assert!(session
        .read_styled_screen_within(Duration::from_millis(30))
        .unwrap()
        .is_none());
}

#[test]
fn automatic_config_ticket_is_fixed_before_waiting_and_cannot_survive_resume() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::Arc;
    let gate = Arc::new(super::RuntimeReadGate::default());
    let identity = Arc::new(|pid| InstanceIdentity {
        pid,
        started_at: 100,
    });
    let (_app, mut session, written) =
        refresh_fixture(gate, identity, Instant::now() + Duration::from_secs(2));
    session.refresh().unwrap();
    let registration = session.domain.registration_id().to_owned();
    let dir = tempfile::tempdir().unwrap();
    let fence = Arc::new(
        kaya_core::agents::observation::AutomaticContinuationFence::load(
            dir.path().join("scopes.json"),
            "collector",
        ),
    );
    let scope = fence
        .register(
            kaya_core::agents::observation::ScopeIdentity::new(
                "device",
                "boot",
                "installation",
                4242,
                100,
                "fixture",
                "4242:100",
                &registration,
                "pty",
            )
            .unwrap(),
            kaya_core::agents::observation::InitialScopeState::Open,
        )
        .unwrap();
    session
        .writers
        .set_automatic_continuation_fence(fence.clone());
    session
        .writers
        .refresh_observation_required_agents(|| Ok(vec!["claude-code".into()]));
    let expected_registration = registration.clone();
    session
        .writers
        .set_observation_binding_validator(Arc::new(move |tab, generation, writer| {
            tab == "fixture" && generation == "4242:100" && writer == expected_registration
        }));
    let ticket = super::admit_runtime_continuation(
        &session.writers,
        "fixture",
        Some("4242:100"),
        &session.domain,
        "claude-code",
        false,
    )
    .unwrap();
    session.continuation_check = ticket;

    let domain_wait = session.domain.acquire().unwrap();
    let paused = fence
        .pause(
            &scope.scope_id,
            kaya_core::agents::observation::FenceReason::NativeInterrupt,
        )
        .unwrap();
    fence.resume(&scope.scope_id, paused.revision).unwrap();
    drop(domain_wait);

    let error = session.write_key(RuntimeKey::Escape).unwrap_err();
    assert_eq!(
        error,
        kaya_core::agents::observation::AUTOMATIC_CONTINUATION_PAUSED
    );
    assert_eq!(written.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(super::admit_runtime_continuation(
        &session.writers,
        "fixture",
        None,
        &session.domain,
        "claude-code",
        true,
    )
    .unwrap()
    .is_none());
    assert!(super::admit_runtime_continuation(
        &session.writers,
        "fixture",
        None,
        &session.domain,
        "claude-code",
        false,
    )
    .is_err());
}

#[test]
fn refresh_started_at_timeout_never_pins_and_keeps_os_read_single_flight() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    let gate = Arc::new(super::RuntimeReadGate::default());
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release = Mutex::new(release_rx);
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let identity = Arc::new(move |pid| {
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_millis(1500));
        }
        InstanceIdentity {
            pid,
            started_at: 100,
        }
    });
    let (_app, mut session, written) = refresh_fixture(
        gate.clone(),
        identity.clone(),
        Instant::now() + Duration::from_secs(1),
    );
    let start = Instant::now();
    session.request_deadline = start + Duration::from_millis(80);
    session.operation_deadline = session.request_deadline;
    let lease = session.domain.acquire().unwrap();
    let result = session.refresh();
    let ticket = session.domain.enqueue_user(1, false).unwrap();
    assert_eq!(
        ticket.input_target(None),
        None,
        "late started_at must not pin runtime/cache evidence"
    );
    assert!(result.is_err());
    assert!(
        start.elapsed() < Duration::from_millis(800),
        "refresh waited for unbounded OS work"
    );
    assert_eq!(session.instance.pid, 0);
    assert!(session.observed_agent_id.is_empty());
    let (_second_app, mut second, _) = refresh_fixture(
        gate.clone(),
        identity,
        Instant::now() + Duration::from_secs(1),
    );
    assert!(second.refresh().is_err());
    assert_eq!(
        reads.load(Ordering::SeqCst),
        1,
        "second refresh must not dispatch more OS work"
    );
    release_tx.send(()).unwrap();
    let until = Instant::now() + Duration::from_secs(1);
    while gate.active.load(Ordering::SeqCst) {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    assert!(session.observed_agent_id.is_empty());
    assert_eq!(ticket.input_target(None), None);
    // 新票也不得看到旧 worker 迟到发布的缓存，而不只检查超时前的票快照。
    assert_eq!(
        session
            .domain
            .enqueue_user(1, false)
            .unwrap()
            .input_target(None),
        None
    );
    assert_eq!(written.load(Ordering::SeqCst), 0);
    drop(ticket);
    drop(lease);
    let _second_lease = second.domain.acquire().unwrap();
    second.refresh().unwrap();
    assert_eq!(
        second.instance,
        InstanceIdentity {
            pid: 4242,
            started_at: 100
        }
    );
}

#[test]
fn refresh_rejects_started_at_replacement_before_pin() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let count = AtomicUsize::new(0);
    let identity = Arc::new(move |pid| InstanceIdentity {
        pid,
        started_at: if count.fetch_add(1, Ordering::SeqCst) == 0 {
            100
        } else {
            200
        },
    });
    let (_app, mut session, written) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        identity,
        Instant::now() + Duration::from_secs(1),
    );
    let _lease = session.domain.acquire().unwrap();
    assert!(
        session.refresh().is_err(),
        "identity must still match after started_at I/O"
    );
    assert_eq!(
        session
            .domain
            .enqueue_user(1, false)
            .unwrap()
            .input_target(None),
        None
    );
    assert_eq!(written.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn catalog_preflight_timeout_does_not_block_executor_or_dispatch_second_read() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let gate = Arc::new(super::RuntimeReadGate::default());
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let tick = Arc::new(AtomicBool::new(false));
    let mark = tick.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(5)).await;
        mark.store(true, Ordering::SeqCst);
    });
    let start = Instant::now();
    let result = super::preload_runtime_catalog_until(
        start + Duration::from_millis(80),
        gate.clone(),
        move || {
            let _ = release_rx.recv_timeout(Duration::from_millis(1500));
            load_catalog()
        },
    )
    .await;
    assert!(result.is_err(), "late catalog must not enter execution");
    assert!(
        tick.load(Ordering::SeqCst),
        "catalog I/O blocked the async executor"
    );
    assert!(start.elapsed() < Duration::from_millis(800));
    let read_again = Arc::new(AtomicBool::new(false));
    let mark = read_again.clone();
    assert!(super::preload_runtime_catalog_until(
        Instant::now() + Duration::from_secs(1),
        gate.clone(),
        move || {
            mark.store(true, Ordering::SeqCst);
            load_catalog()
        }
    )
    .await
    .is_err());
    assert!(!read_again.load(Ordering::SeqCst));
    let (_app, mut session, written) = refresh_fixture(
        gate.clone(),
        Arc::new(|_| panic!("catalog still owns the shared OS read slot")),
        Instant::now() + Duration::from_secs(1),
    );
    assert!(session.refresh().is_err());
    assert_eq!(written.load(Ordering::SeqCst), 0);
    assert_eq!(
        session
            .domain
            .enqueue_user(1, false)
            .unwrap()
            .input_target(None),
        None
    );
    release_tx.send(()).unwrap();
    let until = Instant::now() + Duration::from_secs(1);
    while gate.active.load(Ordering::SeqCst) {
        assert!(Instant::now() < until);
        tokio::task::yield_now().await;
    }
    assert!(
        super::preload_runtime_catalog_until(until, gate, load_catalog)
            .await
            .is_ok()
    );
}

#[test]
fn expired_execution_slot_request_cannot_acquire_free_domain() {
    let executions = super::RuntimeExecutions::new();
    let domain = kaya_core::pty::pane_writer::PaneWriteDomain::new();
    let result = super::acquire_execution_slots(&executions, "pane", &domain, Instant::now());
    assert!(result.is_err());
    assert!(!executions.is_running("pane"));
}

#[test]
fn unavailable_instance_evidence_clears_fields_but_preserves_roster() {
    let registry = state_registry::new_agent_state_registry();
    state_registry::seed(
        &registry,
        "pane",
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        Vec::new(),
        Some(AgentUiStatus {
            model: Some("old".into()),
            thinking: Some("high".into()),
            permission: Some("manual".into()),
            context_pct: Some(42),
            ..Default::default()
        }),
    );
    state_registry::record_verified_runtime_status(
        &registry,
        "pane",
        "claude-code",
        Some("1:1".into()),
        AgentUiStatus {
            model: Some("old".into()),
            thinking: Some("high".into()),
            permission: Some("manual".into()),
            ..Default::default()
        },
    );
    super::invalidate_unavailable_evidence(&registry, "pane", "claude-code");
    assert!(state_registry::verified_runtime_status(&registry, "pane").is_none());
    let entry = state_registry::entry_snapshot(&registry, "pane").unwrap();
    assert_eq!(entry.agent_id, "claude-code");
    assert_eq!(entry.state, AgentRunState::Idle);
    let status = entry.ui_status.unwrap();
    assert_eq!(status.model, None);
    assert_eq!(status.thinking, None);
    assert_eq!(status.permission, None);
    assert_eq!(status.context_pct, Some(42));
}

#[test]
fn stale_idle_frame_before_busy_event_rejects_runtime_patch_without_keys() {
    use crate::agent_runtime::{execute_runtime_patch, RuntimeSession, RuntimeSessionState};
    use kaya_core::pty::interaction_watch::{InteractionWatcher, TabObservation};
    let registry = state_registry::new_agent_state_registry();
    state_registry::seed(
        &registry,
        "pane",
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        Vec::new(),
        None,
    );
    let mut watcher = claude_watcher();
    let observation = TabObservation::from_frame(
        "pane".into(),
        Some("claude-code".into()),
        // 光标放在 `❯` 输入行(row 1):2026-11-24 起 Idle 事件/证明要求
        // 输入区为空的光标证据。
        kaya_core::pty::screen_frame::ScreenFrame::for_test_with_cursor(CLAUDE_IDLE_TAIL, 3, 1, 1),
        Some("42:123".into()),
        None,
    );
    for _ in 0..10 {
        watcher.poll(std::slice::from_ref(&observation));
    }
    let proof = watcher
        .runtime_idle_proof(&observation)
        .expect("real watcher stable proof");
    state_registry::replace_runtime_idle_proofs(
        &registry,
        [("pane".into(), proof)].into_iter().collect(),
    );
    let entry = state_registry::entry_snapshot(&registry, "pane").unwrap();
    assert!(super::runtime_idle_evidence_matches(
        &entry,
        "claude-code",
        "42:123",
        CLAUDE_IDLE_TAIL,
        3
    ));
    struct Session {
        entry: state_registry::AgentInstanceState,
        watcher: InteractionWatcher,
        writes: usize,
    }
    impl RuntimeSession for Session {
        fn agent_id(&self) -> &str {
            "claude-code"
        }
        fn instance_generation(&self) -> String {
            "42:123".into()
        }
        fn state(&self) -> RuntimeSessionState {
            super::decide_runtime_state(
                "claude-code",
                &ScreenFrame::for_test(CLAUDE_BUSY_TAIL, 0),
                &self.watcher,
                super::runtime_idle_evidence_matches(
                    &self.entry,
                    "claude-code",
                    "42:123",
                    CLAUDE_BUSY_TAIL,
                    3,
                ),
            )
        }
        fn read_screen(&mut self) -> Result<String, String> {
            Ok(CLAUDE_BUSY_TAIL.into())
        }
        fn write_key(&mut self, _: RuntimeKey) -> Result<(), String> {
            self.writes += 1;
            Err("unexpected key".into())
        }
        fn verified_status(&mut self) -> Result<AgentUiStatus, String> {
            Ok(AgentUiStatus::default())
        }
        fn model_target(
            &mut self,
            _: &str,
        ) -> Result<Option<kaya_core::agents::runtime_config::ModelTarget>, String> {
            Ok(None)
        }
    }
    let mut session = Session {
        entry,
        watcher,
        writes: 0,
    };
    assert_eq!(
        execute_runtime_patch(
            &mut session,
            "claude-code",
            &patch_of(None, None, Some("manual"))
        )
        .unwrap_err(),
        "agent_runtime_not_idle"
    );
    assert_eq!(session.writes, 0);
    assert!(!super::runtime_idle_evidence_matches(
        &session.entry,
        "claude-code",
        "42:124",
        CLAUDE_IDLE_TAIL,
        3
    ));
    assert!(!super::runtime_idle_evidence_matches(
        &session.entry,
        "claude-code",
        "42:123",
        CLAUDE_IDLE_TAIL,
        4
    ));

    super::invalidate_unavailable_evidence(&registry, "pane", "claude-code");
    assert!(state_registry::entry_snapshot(&registry, "pane")
        .unwrap()
        .runtime_idle_proof
        .is_none());
}

struct RuntimeStatusTestHome {
    _dir: tempfile::TempDir,
    old_home: Option<std::ffi::OsString>,
    old_profile: Option<std::ffi::OsString>,
}
impl RuntimeStatusTestHome {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        let old_profile = std::env::var_os("USERPROFILE");
        // 调用方整个用例持有 HOME_LOCK，Drop 先恢复环境再释放锁。
        unsafe {
            std::env::set_var("HOME", dir.path());
            std::env::set_var("USERPROFILE", dir.path());
        }
        Self {
            _dir: dir,
            old_home,
            old_profile,
        }
    }
}
impl Drop for RuntimeStatusTestHome {
    fn drop(&mut self) {
        unsafe {
            for (key, old) in [("HOME", &self.old_home), ("USERPROFILE", &self.old_profile)] {
                match old {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

#[test]
fn runtime_immediate_publish_preserves_fields_without_file_fallback_and_rejects_late_or_changed() {
    let _home_lock = crate::HOME_LOCK.lock();
    let _home = RuntimeStatusTestHome::new();
    let registry = state_registry::new_agent_state_registry();
    state_registry::seed(
        &registry,
        "pane",
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        Vec::new(),
        Some(AgentUiStatus {
            model: Some("stale-screen".into()),
            thinking: Some("high".into()),
            permission: Some("manual".into()),
            context_pct: Some(42),
            context_detail: Some("token sk-abcdefghijklmnopqrstuvwxyz123456".into()),
            ..Default::default()
        }),
    );
    state_registry::record_verified_runtime_status(
        &registry,
        "pane",
        "claude-code",
        Some("1:2".into()),
        AgentUiStatus {
            model: Some("new-verified".into()),
            ..Default::default()
        },
    );
    crate::interaction_watch_tauri::STATUS_FALLBACK_CALLS.with(|count| count.set(0));
    let mut emitted = Vec::new();
    super::publish_runtime_status(
        Instant::now() + Duration::from_secs(1),
        &registry,
        "pane",
        "claude-code",
        Some("1:2"),
        |payload| emitted.push(payload),
    );
    assert_eq!(
        crate::interaction_watch_tauri::STATUS_FALLBACK_CALLS.with(|count| count.get()),
        0,
        "runtime immediate event must not call filesystem/cache fallback"
    );
    assert_eq!(emitted.len(), 1);
    let status = emitted[0].status.as_ref().unwrap();
    assert_eq!(status.model.as_deref(), Some("new-verified"));
    assert_eq!(status.thinking.as_deref(), Some("high"));
    assert_eq!(status.permission.as_deref(), Some("manual"));
    assert_eq!(status.context_pct, Some(42));
    assert!(!status
        .context_detail
        .as_deref()
        .unwrap()
        .contains("sk-abcdefghijklmnopqrstuvwxyz123456"));
    for (deadline, generation) in [
        (Instant::now(), "1:2"),
        (Instant::now() + Duration::from_secs(1), "1:1"),
    ] {
        super::publish_runtime_status(
            deadline,
            &registry,
            "pane",
            "claude-code",
            Some(generation),
            |_| panic!("late or replaced instance must not emit"),
        );
    }
    assert_eq!(
        state_registry::entry_snapshot(&registry, "pane")
            .unwrap()
            .state,
        AgentRunState::Idle
    );
}

#[tokio::test(flavor = "current_thread")]
async fn runtime_log_wait_uses_remaining_budget_and_never_stacks_blocked_writes() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let gate = Arc::new(super::RuntimeReadGate::default());
    let writes = Arc::new(AtomicUsize::new(0));
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let marked = writes.clone();
    // 先证明实际写入已开始，不假设 CI 的阻塞池与 OS 线程能在 25ms 内调度。
    // 真实时间仅用于有界防挂；期限到达由启动握手后的虚拟时钟确定推进。
    let deadline = Instant::now() + Duration::from_secs(30);
    let blocked = tokio::spawn(super::wait_runtime_log_until(
        deadline,
        gate.clone(),
        move || {
            marked.fetch_add(1, Ordering::SeqCst);
            started_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        },
    ));
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .expect("diagnostic write did not start")
        .unwrap();
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    let marked = writes.clone();
    super::wait_runtime_log_until(
        Instant::now() + Duration::from_secs(1),
        gate.clone(),
        move || {
            marked.fetch_add(1, Ordering::SeqCst);
        },
    )
    .await;
    assert_eq!(
        writes.load(Ordering::SeqCst),
        1,
        "stuck log must not accumulate another write"
    );
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    blocked.await.unwrap();
    assert!(
        gate.active.load(Ordering::SeqCst),
        "deadline must stop waiting without releasing the unfinished OS write"
    );
    let marked = writes.clone();
    super::wait_runtime_log_until(
        Instant::now() - Duration::from_secs(1),
        gate.clone(),
        move || {
            marked.fetch_add(1, Ordering::SeqCst);
        },
    )
    .await;
    assert_eq!(
        writes.load(Ordering::SeqCst),
        1,
        "expired request must not dispatch a log"
    );
    release_tx.send(()).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while gate.active.load(Ordering::SeqCst) {
        assert!(Instant::now() < until);
        tokio::task::yield_now().await;
    }
    let marked = writes.clone();
    // 虚拟时钟不改变 std::Instant；用真实 gate 证明 OS 写结束后才放行新写。
    gate.run_until(until, move || {
        marked.fetch_add(1, Ordering::SeqCst);
    })
    .unwrap();
    assert_eq!(writes.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn coordination_runtime_each_key_rechecks_policy_and_keeps_unclosed_write_held() {
    use crate::agent_runtime::RuntimeSession;
    use kaya_core::coordination::{
        engine::CoordinationEngine, model::SchedulingAuthority, proactivity::PolicyUpdateCommand,
        proactivity::ProactivityMode,
    };
    for revoke_after_first_key in [false, true] {
        let directory = tempfile::Builder::new().prefix("cfg-").tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        engine
            .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        engine.cutover_complete(1).await.unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        engine
            .enroll_project(
                project.clone(),
                "claude-code",
                project.revision,
                None,
                false,
                vec![],
            )
            .await
            .unwrap();
        let (_app, mut session, written) = refresh_fixture(
            std::sync::Arc::new(super::RuntimeReadGate::default()),
            std::sync::Arc::new(|pid| InstanceIdentity {
                pid,
                started_at: 100,
            }),
            Instant::now() + Duration::from_secs(10),
        );
        state_registry::seed(
            &session.state_registry,
            "fixture",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        state_registry::reconcile_observed_instance(
            &session.state_registry,
            "fixture",
            "claude-code",
            Some("4242:100"),
        );
        state_registry::update_registry_cwd(
            &session.state_registry,
            "fixture",
            root.join("src").to_str().unwrap(),
        );
        let registry = session.state_registry.clone();
        let domain = session.domain.clone();
        let permit = domain.acquire().unwrap();
        // 原生采样与每键gate在真实阻塞执行线程中运行，actor仍可并发撤权。
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (continue_tx, continue_rx) = std::sync::mpsc::channel();
        let gate_engine = engine.clone();
        let runtime = tokio::runtime::Handle::current();
        let task = tokio::task::spawn_blocking(move || {
            session.refresh().unwrap();
            session
                .prepare_coordination(
                    gate_engine,
                    SchedulingAuthority::Coordination,
                    1,
                    "a".repeat(64),
                    vec!["thinking".into()],
                    runtime,
                )
                .unwrap();
            if revoke_after_first_key {
                observe_runtime_screen(&mut session);
                session.write_key(RuntimeKey::Char('x')).unwrap();
            }
            let lease = session
                .coordination
                .as_ref()
                .unwrap()
                .lease
                .as_ref()
                .unwrap()
                .clone();
            let _ = ready_tx.send(lease);
            continue_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            observe_runtime_screen(&mut session);
            assert!(session.write_key(RuntimeKey::Enter).is_err());
            drop(session);
            drop(permit);
        });
        let lease = ready_rx.await.unwrap();
        engine
            .store()
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: 0,
                mode: ProactivityMode::Off,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000,
            })
            .await
            .unwrap();
        continue_tx.send(()).unwrap();
        task.await.unwrap();
        assert_eq!(
            written.load(std::sync::atomic::Ordering::SeqCst),
            usize::from(revoke_after_first_key)
        );
        let effect = engine
            .execution_effect(&lease.effect.effect_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            effect.state,
            if revoke_after_first_key {
                kaya_core::coordination::outbox::OutboxState::Ambiguous
            } else {
                kaya_core::coordination::outbox::OutboxState::Dropped
            }
        );
        assert_eq!(
            engine.execution().held_claims().await.unwrap().len(),
            usize::from(revoke_after_first_key)
        );
        assert!(engine
            .store()
            .list_acceptances(lease.effect.work_item_id)
            .await
            .unwrap()
            .is_empty());
        drop(registry);
        actor.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn legacy_runtime_each_key_refuses_after_cutover_begins() {
    use crate::agent_runtime::RuntimeSession;
    use kaya_core::coordination::{engine::CoordinationEngine, model::SchedulingAuthority};
    let directory = tempfile::tempdir().unwrap();
    let (engine, actor) =
        CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into()).unwrap();
    let (_app, mut session, written) = refresh_fixture(
        std::sync::Arc::new(super::RuntimeReadGate::default()),
        std::sync::Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    state_registry::seed(
        &session.state_registry,
        "fixture",
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        vec![],
        None,
    );
    state_registry::reconcile_observed_instance(
        &session.state_registry,
        "fixture",
        "claude-code",
        Some("4242:100"),
    );
    let domain = session.domain.clone();
    let permit = domain.acquire().unwrap();
    let runtime = tokio::runtime::Handle::current();
    let gate_engine = engine.clone();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (continue_tx, continue_rx) = std::sync::mpsc::channel();
    let task = tokio::task::spawn_blocking(move || {
        session.refresh().unwrap();
        session
            .prepare_coordination(
                gate_engine,
                SchedulingAuthority::Legacy,
                0,
                "a".repeat(64),
                vec!["thinking".into()],
                runtime,
            )
            .unwrap();
        observe_runtime_screen(&mut session);
        session.write_key(RuntimeKey::Char('x')).unwrap();
        let _ = ready_tx.send(());
        continue_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        observe_runtime_screen(&mut session);
        assert!(session.write_key(RuntimeKey::Enter).is_err());
        drop(session);
        drop(permit);
    });
    ready_rx.await.unwrap();
    engine
        .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
        .await
        .unwrap();
    continue_tx.send(()).unwrap();
    task.await.unwrap();
    assert_eq!(written.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(engine.execution().held_claims().await.unwrap().is_empty());
    actor.shutdown().await.unwrap();
}

fn change_runtime_background(history: &kaya_core::pty::history::TerminalHistoryStore) {
    let (_, before, grid, resize) =
        crate::coordination_tauri::read_owned_phase_screen(history, "fixture").unwrap();
    let styled = grid.lock().styled_snapshot();
    kaya_core::pty::history::get_history_entry(history, "fixture")
        .unwrap()
        .lock()
        .unwrap()
        .feed(b"\x1b7\x1b[1;1H\x1b[41mresult\x1b[0m\x1b8");
    let (_, after, _, current_resize) =
        crate::coordination_tauri::read_owned_phase_screen(history, "fixture").unwrap();
    assert_eq!(
        before.observation_fingerprint(resize),
        after.observation_fingerprint(current_resize)
    );
    assert_ne!(styled, grid.lock().styled_snapshot());
}

async fn runtime_key_final_native_wait(arrival: u8) {
    use crate::agent_runtime::RuntimeSession;
    use kaya_core::coordination::{
        engine::CoordinationEngine,
        model::SchedulingAuthority,
        proactivity::{PolicyUpdateCommand, ProactivityMode},
    };
    use kaya_core::pty::interaction_watch::InteractionWatcher;
    use std::sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    };
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let (engine, actor) =
        CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into()).unwrap();
    let legacy = matches!(arrival, 4 | 8 | 12 | 16 | 20);
    if !legacy {
        engine
            .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        engine.cutover_complete(1).await.unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        engine
            .enroll_project(
                project.clone(),
                "claude-code",
                project.revision,
                None,
                false,
                vec![],
            )
            .await
            .unwrap();
    }
    let (_app, mut session, written) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    session.history.lock().unwrap().insert(
        "fixture".into(),
        Arc::new(Mutex::new(
            kaya_core::pty::history::TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true))),
        )),
    );
    for (pane, generation) in [("fixture", "4242:100"), ("other-pane", "4343:100")] {
        state_registry::seed(
            &session.state_registry,
            pane,
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        state_registry::reconcile_observed_instance(
            &session.state_registry,
            pane,
            "claude-code",
            Some(generation),
        );
    }
    state_registry::update_registry_cwd(&session.state_registry, "fixture", root.to_str().unwrap());
    let registry = session.state_registry.clone();
    let history = session.history.clone();
    let mut watcher = InteractionWatcher::new(&session.catalog).0;
    for _ in 0..10 {
        poll_runtime_frame(&registry, &history, &mut watcher, "result\n❯ \nfooter");
    }
    let queued_writer = session.writer.clone();
    let domain = session.domain.clone();
    let permit = domain.acquire().unwrap();
    let runtime = tokio::runtime::Handle::current();
    let gate_engine = engine.clone();
    let (waiting_tx, waiting_rx) = tokio::sync::oneshot::channel();
    let (continue_tx, continue_rx) = std::sync::mpsc::channel();
    let os_start = Arc::new(AtomicU64::new(100));
    let sampled_start = os_start.clone();
    let task = tokio::task::spawn_blocking(move || {
        session.refresh().unwrap();
        session
            .prepare_coordination(
                gate_engine,
                if legacy {
                    SchedulingAuthority::Legacy
                } else {
                    SchedulingAuthority::Coordination
                },
                u64::from(!legacy),
                "a".repeat(64),
                vec!["thinking".into()],
                runtime,
            )
            .unwrap();
        let waiting_tx = Mutex::new(Some(waiting_tx));
        let continue_rx = Mutex::new(continue_rx);
        let reads = AtomicUsize::new(0);
        session.read_hooks.as_mut().unwrap().identity = Arc::new(move |pid| {
            // 每次完整native读取含前后两次identity；第4次才处于Gate之后。
            if reads.fetch_add(1, Ordering::SeqCst)
                == if arrival >= 10 && !matches!(arrival, 21 | 23) {
                    7
                } else {
                    3
                }
            {
                // 完整许可检查已返回，第二次native身份读取仍未结束。
                waiting_tx.lock().unwrap().take().unwrap().send(()).unwrap();
                continue_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
            InstanceIdentity {
                pid,
                started_at: sampled_start.load(Ordering::SeqCst),
            }
        });
        observe_runtime_screen(&mut session);
        if arrival >= 21 {
            session.read_styled_screen().unwrap().unwrap();
        }
        if arrival == 25 {
            change_runtime_background(&session.history);
            session.read_screen().unwrap();
        }
        let result = session.write_key(RuntimeKey::Char('x'));
        drop(session);
        drop(permit);
        result
    });
    waiting_rx.await.unwrap();
    let capture = match arrival {
        1 => {
            poll_runtime_frame(
                &registry,
                &history,
                &mut watcher,
                "INDEPENDENT_WORK\nseparate task output",
            );
            None
        }
        2 | 11 => Some(state_registry::begin_safety_observation_capture(
            &registry,
            "other-pane",
        )),
        3 | 10 => {
            engine
                .store()
                .update_proactivity_policy(PolicyUpdateCommand {
                    expected_revision: 0,
                    mode: ProactivityMode::Off,
                    stall_after_ms: 60_000,
                    watchdog_enabled: false,
                    watchdog_cooldown_ms: 60_000,
                })
                .await
                .unwrap();
            None
        }
        4 | 12 => {
            engine
                .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
                .await
                .unwrap();
            engine.cutover_abort(1).await.unwrap();
            None
        }
        13 => {
            os_start.store(200, Ordering::SeqCst);
            None
        }
        14 => {
            kaya_core::pty::history::get_history_entry(&history, "fixture")
                .unwrap()
                .lock()
                .unwrap()
                .feed("\x1b[2J\x1b[Hresult\r\n❯ independent draft\r\nfooter".as_bytes());
            None
        }
        21 | 22 => {
            change_runtime_background(&history);
            None
        }
        15 | 16 => {
            // OSC7只更新内存cwd，不改DB/Busy/原帧；旧GateReceipt本身仍有效。
            assert!(state_registry::update_registry_cwd(
                &registry,
                "fixture",
                "/different-project"
            ));
            None
        }
        19 | 20 => {
            let cwd = registry.lock()["fixture"].cwd.clone().unwrap();
            assert!(!state_registry::update_registry_cwd(
                &registry, "fixture", &cwd
            ));
            None
        }
        _ => None,
    };
    let writer_wait = (5..=8).contains(&arrival) || arrival == 23;
    let writer_guard = writer_wait.then(|| queued_writer.lock());
    continue_tx.send(()).unwrap();
    let late_capture = if writer_wait {
        let until = Instant::now() + Duration::from_secs(2);
        while domain.dispatch_input_epoch().is_some() {
            assert!(
                Instant::now() < until,
                "write job never reached writer wait"
            );
            tokio::task::yield_now().await;
        }
        match arrival {
            5 => {
                engine
                    .store()
                    .update_proactivity_policy(PolicyUpdateCommand {
                        expected_revision: 0,
                        mode: ProactivityMode::Off,
                        stall_after_ms: 60_000,
                        watchdog_enabled: false,
                        watchdog_cooldown_ms: 60_000,
                    })
                    .await
                    .unwrap();
                None
            }
            6 => Some(state_registry::begin_safety_observation_capture(
                &registry,
                "other-pane",
            )),
            7 => {
                domain.quarantine_user_input();
                None
            }
            8 => {
                engine
                    .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
                    .await
                    .unwrap();
                engine.cutover_abort(1).await.unwrap();
                None
            }
            23 => {
                change_runtime_background(&history);
                None
            }
            _ => unreachable!(),
        }
    } else {
        None
    };
    drop(writer_guard);
    let result = task.await.unwrap();
    // 瞬态重画短码(fingerprint / screen_changed / styled)的 arrival
    // (14 / 21 / 22 / 23)在**第一轮零字节拒写**后有界重读重试并恢复
    // (Task 6J fix round 2)→ 与成功路径同结局;非瞬态短码(身份 /
    // 协调 / 授权 / 预算 / 换代)仍一次性拒写。
    let recovers = matches!(arrival, 0 | 14 | 19 | 20 | 21 | 22 | 23 | 24 | 25);
    assert_eq!(
        written.load(Ordering::SeqCst),
        usize::from(recovers),
        "arrival={arrival}, actual key result={result:?}"
    );
    assert_eq!(result.is_ok(), recovers, "arrival={arrival}");
    drop(capture);
    drop(late_capture);
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn runtime_key_final_native_wait_preserves_valid_permission() {
    runtime_key_final_native_wait(0).await;
}

#[tokio::test]
async fn runtime_key_final_native_wait_rechecks_same_pane_busy() {
    runtime_key_final_native_wait(1).await;
}

#[tokio::test]
async fn runtime_key_final_native_wait_rechecks_other_pane_capture() {
    runtime_key_final_native_wait(2).await;
}

#[tokio::test]
async fn runtime_key_final_native_wait_rechecks_current_policy() {
    runtime_key_final_native_wait(3).await;
}

#[tokio::test]
async fn runtime_key_final_native_wait_rechecks_legacy_epoch_after_aba() {
    runtime_key_final_native_wait(4).await;
}

#[tokio::test]
async fn runtime_key_writer_wait_rechecks_current_policy() {
    runtime_key_final_native_wait(5).await;
}

#[tokio::test]
async fn runtime_key_writer_wait_rechecks_other_pane_capture() {
    runtime_key_final_native_wait(6).await;
}

#[tokio::test]
async fn runtime_key_writer_wait_rechecks_input_quarantine() {
    runtime_key_final_native_wait(7).await;
}

#[tokio::test]
async fn runtime_key_writer_wait_rechecks_legacy_epoch_after_aba() {
    runtime_key_final_native_wait(8).await;
}

#[tokio::test]
async fn runtime_key_post_actor_native_wait_rechecks_policy_receipt() {
    runtime_key_final_native_wait(10).await;
}

#[tokio::test]
async fn runtime_key_post_actor_native_wait_rechecks_other_source_ticket() {
    runtime_key_final_native_wait(11).await;
}

#[tokio::test]
async fn runtime_key_post_actor_native_wait_rechecks_legacy_epoch_receipt() {
    runtime_key_final_native_wait(12).await;
}

#[tokio::test]
async fn runtime_key_post_actor_native_wait_rechecks_os_identity() {
    runtime_key_final_native_wait(13).await;
}

/// arrival=14:TUI 在 actor 等待期间整帧重画 → 第一枚按键被「原帧≠当前帧」
/// 零字节拒写;瞬态重画重试刷新 expected 帧后恢复(Task 6J fix round 2)。
#[tokio::test]
async fn runtime_key_post_actor_native_wait_recovers_original_frame_after_refresh() {
    runtime_key_final_native_wait(14).await;
}

/// arrival=21:样式帧在 worker 排队前被改 → 第一轮零字节拒写
/// (styled_frame_changed);瞬态重画重试按**样式**重读后恢复。
#[tokio::test]
async fn runtime_key_styles_changed_before_worker_recovers_after_refresh() {
    runtime_key_final_native_wait(21).await;
}

/// arrival=22:样式帧在 actor 等待期间被改 → 第一轮零字节拒写;
/// 瞬态重画重试按样式重读后恢复。
#[tokio::test]
async fn runtime_key_styles_changed_during_actor_wait_recovers_after_refresh() {
    runtime_key_final_native_wait(22).await;
}

/// arrival=23:样式帧在 writer 等待期间被改 → 第一轮零字节拒写;
/// 瞬态重画重试按样式重读后恢复。
#[tokio::test]
async fn runtime_key_styles_changed_during_writer_wait_recovers_after_refresh() {
    runtime_key_final_native_wait(23).await;
}

#[tokio::test]
async fn runtime_key_styles_unchanged_allow_write() {
    runtime_key_final_native_wait(24).await;
}

#[tokio::test]
async fn runtime_key_styles_old_sample_does_not_constrain_a_later_text_decision() {
    runtime_key_final_native_wait(25).await;
}

#[tokio::test]
async fn runtime_key_post_actor_native_wait_rechecks_current_cwd() {
    runtime_key_final_native_wait(19).await;
    runtime_key_final_native_wait(15).await;
}

#[tokio::test]
async fn runtime_key_post_actor_native_wait_rechecks_legacy_cwd() {
    runtime_key_final_native_wait(20).await;
    runtime_key_final_native_wait(16).await;
}

async fn legacy_runtime_real_picker_pending(arrival: u8) {
    use crate::agent_runtime::RuntimeSession;
    use kaya_core::coordination::{engine::CoordinationEngine, model::SchedulingAuthority};
    use kaya_core::pty::interaction_watch::InteractionWatcher;
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    };
    let directory = tempfile::tempdir().unwrap();
    let (engine, actor) =
        CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into()).unwrap();
    let started_at = Arc::new(AtomicU64::new(100));
    let identity = started_at.clone();
    let (_app, mut session, written) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        Arc::new(move |pid| InstanceIdentity {
            pid,
            started_at: identity.load(Ordering::SeqCst),
        }),
        Instant::now() + Duration::from_secs(10),
    );
    observe_runtime_screen(&mut session);
    state_registry::seed(
        &session.state_registry,
        "fixture",
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        vec![],
        None,
    );
    state_registry::reconcile_observed_instance(
        &session.state_registry,
        "fixture",
        "claude-code",
        Some("4242:100"),
    );
    let registry = session.state_registry.clone();
    let history = session.history.clone();
    let domain = session.domain.clone();
    let permit = domain.acquire().unwrap();
    let runtime = tokio::runtime::Handle::current();
    let gate_engine = engine.clone();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (continue_tx, continue_rx) = std::sync::mpsc::channel();
    let task = tokio::task::spawn_blocking(move || {
        let mut watcher = InteractionWatcher::new(&session.catalog).0;
        for _ in 0..10 {
            poll_runtime_frame(
                &session.state_registry,
                &session.history,
                &mut watcher,
                "result\n❯ \nfooter",
            );
        }
        session.refresh().unwrap();
        session
            .prepare_coordination(
                gate_engine,
                SchedulingAuthority::Legacy,
                0,
                "a".repeat(64),
                vec!["model".into()],
                runtime,
            )
            .unwrap();
        session.declare_native_picker(&["Select model"], &["Esc to cancel"]);
        session.set_native_picker(true);
        observe_runtime_screen(&mut session);
        session
            .write_key(RuntimeKey::Text("/model".into()))
            .unwrap();
        poll_runtime_frame(
            &session.state_registry,
            &session.history,
            &mut watcher,
            "result\n❯ /model\nfooter",
        );
        assert!(
            state_registry::entry_snapshot(&session.state_registry, "fixture")
                .unwrap()
                .has_pending_safety_observations()
        );
        observe_runtime_screen(&mut session);
        session.write_key(RuntimeKey::Enter).unwrap();
        poll_runtime_frame(
            &session.state_registry,
            &session.history,
            &mut watcher,
            "Select model\n❯ Sonnet ✔\n↑/↓ to navigate · Enter to select · Esc to cancel",
        );
        observe_runtime_screen(&mut session);
        ready_tx.send(()).unwrap();
        continue_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let result = session.write_key(RuntimeKey::Enter);
        if arrival == 0 {
            result.as_ref().unwrap();
            poll_runtime_frame(
                &session.state_registry,
                &session.history,
                &mut watcher,
                "result\n❯ \nfooter",
            );
            session.confirm_native_picker_closed("result\n❯ \nfooter");
            assert!(domain.try_dispatch_input_epoch().is_some());
        }
        drop(session);
        drop(permit);
        result
    });
    ready_rx.await.unwrap();
    match arrival {
        1 => {
            engine
                .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
                .await
                .unwrap();
            engine.cutover_abort(1).await.unwrap();
        }
        2 => {
            started_at.store(200, Ordering::SeqCst);
        }
        3 => {
            kaya_core::pty::history::get_history_entry(&history, "fixture").unwrap().lock().unwrap().feed("\x1b[2J\x1b[HSelect model\r\n❯ Haiku\r\n↑/↓ to navigate · Enter to select · Esc to cancel".as_bytes());
        }
        _ => {}
    }
    continue_tx.send(()).unwrap();
    let result = task.await.unwrap();
    assert_eq!(
        result.is_ok(),
        arrival == 0 || arrival == 3,
        "arrival={arrival}: {result:?}"
    );
    assert_eq!(
        written.load(Ordering::SeqCst),
        if arrival == 0 || arrival == 3 { 8 } else { 7 }
    );
    assert!(
        state_registry::entry_snapshot(&registry, "fixture")
            .unwrap()
            .has_pending_safety_observations(),
        "Legacy不得无条件ack自身/独立原帧历史"
    );
    assert!(
        engine.execution().held_claims().await.unwrap().is_empty(),
        "Legacy没有新增Managed Claim"
    );
    actor.shutdown().await.unwrap();
}

/// 回归(fix round 3):读屏**瞬时不可用**(PTY 刚吐出一帧时 dispatcher 正
/// 持着 entry 锁)必须**在同一个绝对期限内重试**。
///
/// 它既不是「画面没变」,也不是「实例已换」:实测真机在提交键写完、TUI
/// 回帧的那一刻会瞬时拿不到网格,旧实现把它当成「这一步没等到画面」,
/// 刚写完的提交键被误判成零进展失败(2026-11-11 真实 kimi-model run)。
///
/// 口径:重试**只在同一步的绝对期限内**,预算耗尽即收敛成
/// 「这一步没等到画面」(fail-closed);每轮开头仍复核实例身份 ——
/// 换代 / 退出不会被当成瞬时不可用放行。
#[test]
fn transient_screen_unavailable_is_retried_inside_the_same_step() {
    use crate::agent_runtime::RuntimeSession;
    use kaya_core::pty::interaction_watch::InteractionWatcher;
    use std::sync::{atomic::Ordering, Arc};
    let (_app, mut session, _) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    observe_runtime_screen(&mut session);
    session.refresh().unwrap();
    let registry = session.state_registry.clone();
    let history = session.history.clone();
    let mut watcher = InteractionWatcher::new(&session.catalog).0;
    // 注入一次瞬时不可用,并让画面随后真的变化(新的一帧)。
    session.transient_screen_failures.store(1, Ordering::SeqCst);
    poll_runtime_frame(
        &registry,
        &history,
        &mut watcher,
        "result\n❯ /model\nfooter",
    );
    let screen = session
        .read_screen_within(Duration::from_secs(1))
        .expect("读屏不得报错");
    assert!(
        screen.is_some(),
        "瞬时不可用必须在同一步内重试,不得当成「画面没变」: {screen:?}"
    );
    assert_eq!(
        session.transient_screen_failures.load(Ordering::SeqCst),
        0,
        "重试后必须真的读到了那一帧"
    );
}

/// 回归(fix round 3):**持续**不可用不得被当成 transient 放行 —— 必须在
/// 同一个绝对期限内收敛(返回「这一步没等到画面」),不得无限重试,也不得
/// 越出字段 / 操作预算。
#[test]
fn persistent_screen_unavailable_stays_bounded() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::{atomic::Ordering, Arc};
    let (_app, mut session, _) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    observe_runtime_screen(&mut session);
    session.refresh().unwrap();
    session
        .transient_screen_failures
        .store(10_000, Ordering::SeqCst);
    let started = Instant::now();
    let screen = session
        .read_screen_within(Duration::from_millis(200))
        .expect("持续不可用不得报错");
    let elapsed = started.elapsed();
    assert!(
        screen.is_none(),
        "持续不可用必须收敛成「这一步没等到画面」(fail-closed): {screen:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "重试必须在同一个绝对期限内收敛,不得越出预算: {elapsed:?}"
    );
}

/// 回归(2026-11-17 独立审查 I1-R):`read_screen_within` 的 `Ok(None)` 有三
/// 个来源 —— 真无变化、身份观察等待耗尽、读屏瞬时不可用等待耗尽。后两者
/// 必须在本会话上留下**瞬时**标记(且每次读取开始清零),否则列表滚动会把
/// 现场不可读当成「真的到列表底」。
#[test]
fn transient_screen_exhaustion_marks_the_none_and_is_reset_per_read() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::{atomic::Ordering, Arc};
    let (_app, mut session, _) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    observe_runtime_screen(&mut session);
    session.refresh().unwrap();
    // 持续读屏不可用 → 有界收敛成 None,且带**瞬时**标记。
    session
        .transient_screen_failures
        .store(10_000, Ordering::SeqCst);
    assert!(session
        .read_screen_within(Duration::from_millis(120))
        .expect("持续不可用不得报错")
        .is_none());
    assert!(
        session.last_read_transient(),
        "瞬时耗尽必须在 None 上留标记"
    );
    // 下一次读取开始即清零:真正「画面没变化」的 None 必须是干净的。
    session.transient_screen_failures.store(0, Ordering::SeqCst);
    // 时限必须容得下一次真实身份观察(~百毫秒);否则「读屏本身」又会瞬时耗尽,
    // 那不是我们想验证的「真没变化」。
    assert!(session
        .read_screen_within(Duration::from_millis(600))
        .expect("读屏不得报错")
        .is_none());
    assert!(
        !session.last_read_transient(),
        "下一次真「没变化」不得带瞬时标记(sticky 污染)"
    );
}

/// 回归(fix round 3 + Task 6J fix round 2):正文落地后 TUI **再画一帧**
/// (`/` 命令菜单)时,逐键写入闸第一轮必须**零写入**地拒掉按旧帧提交
/// 的 Enter —— 不得拿旧帧当新帧放行;随后**瞬态重画的有界重读重试**
/// 把 expected 帧刷新到重画后的当前帧,Enter 在**新鲜帧**上重跑完整
/// 写闸后落地(controller run a6f71233f78c 的根因修复:延迟 tip 重画
/// 不再把合法按键升级成字段 verify_failed)。
///
/// 真机证据(run 1115822d348d):Kimi 的 `/model` 正文落地后,TUI 又画了
/// 一帧命令菜单(`│   → model            Switch LLM model`);那一帧与
/// 写入闸比对的原帧不一致 → Enter 被拒(逐轮零字节)。
#[tokio::test]
async fn runtime_key_recovers_enter_when_tui_repaints_after_the_body_lands() {
    use crate::agent_runtime::RuntimeSession;
    use kaya_core::coordination::{engine::CoordinationEngine, model::SchedulingAuthority};
    use kaya_core::pty::interaction_watch::InteractionWatcher;
    use std::sync::{atomic::Ordering, Arc};
    const IDLE: &str = "result\n❯ \nfooter";
    const BODY: &str = "result\n❯ /model\nfooter";
    // TUI 在正文之后画的「/ 命令菜单」一帧(model 唯一高亮)。
    const MENU: &str = "result\n❯ /model\n│   → model            Switch LLM model\n│     secondary-model  Configure the";
    let directory = tempfile::tempdir().unwrap();
    let (engine, actor) =
        CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into()).unwrap();
    let (_app, mut session, written) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    observe_runtime_screen(&mut session);
    state_registry::seed(
        &session.state_registry,
        "fixture",
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        vec![],
        None,
    );
    state_registry::reconcile_observed_instance(
        &session.state_registry,
        "fixture",
        "claude-code",
        Some("4242:100"),
    );
    let registry = session.state_registry.clone();
    let history = session.history.clone();
    let domain = session.domain.clone();
    let permit = domain.acquire().unwrap();
    let runtime = tokio::runtime::Handle::current();
    let gate_engine = engine.clone();
    // `prepare_coordination` 内部 `runtime.block_on(..)` → 必须在 runtime 之外
    // 调用(与 `legacy_runtime_real_picker_pending` 同款结构)。
    let task = tokio::task::spawn_blocking(move || {
        let mut watcher = InteractionWatcher::new(&session.catalog).0;
        for _ in 0..10 {
            poll_runtime_frame(&registry, &history, &mut watcher, IDLE);
        }
        session.refresh().unwrap();
        session
            .prepare_coordination(
                gate_engine,
                SchedulingAuthority::Legacy,
                0,
                "a".repeat(64),
                vec!["model".into()],
                runtime,
            )
            .unwrap();
        // 正文写入落地,屏上是「正文帧」。
        session
            .write_key(RuntimeKey::Text("/model".into()))
            .unwrap();
        poll_runtime_frame(&registry, &history, &mut watcher, BODY);
        // Driver 取帧(= 正文帧)。
        observe_runtime_screen(&mut session);
        // TUI 又画了一帧命令菜单 —— 原帧已经不是当前帧。
        poll_runtime_frame(&registry, &history, &mut watcher, MENU);
        let before = written.load(Ordering::SeqCst);
        let result = session.write_key(RuntimeKey::Enter);
        let after = written.load(Ordering::SeqCst);
        let reason = session.last_write_gate_reason();
        drop(session);
        drop(permit);
        (result, before, after, reason)
    });
    let (result, before, after, _reason) = task.await.unwrap();
    // 第一轮按旧帧提交的 Enter 被**零字节**拒写;瞬态重画重试在重画后的
    // 当前帧上重跑完整写闸 → Enter 恰好落地一次。恢复是预期行为
    // (Task 6J fix round 2),不是把失败改判成功:每轮被拒的尝试依旧
    // 零字节,写域 / 身份 / 授权 / 帧指纹一道没放宽。
    assert!(
        result.is_ok(),
        "第一拒写后必须瞬态恢复,不得把合法 Enter 升级成字段失败: {result:?}"
    );
    assert_eq!(
        after,
        before + 1,
        "Enter 恰好落地一次(第一轮的拒写是零字节)"
    );
    actor.shutdown().await.unwrap();
}

// ============================================================================
// 前台实例身份采样(fix round 4):「暂不可得」与「真实更换」必须分开
// ============================================================================

/// 脚本化的前台采样:按顺序返回;用完后重复最后一个。
///
/// 「重复最后一个」让「持续未知」这类场景只需写一次样本;调用次数可断言
/// 「有没有真的重试」。
struct ForegroundScript {
    samples: std::sync::Mutex<Vec<Result<super::ForegroundSample, String>>>,
    counter: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// 每次采样的额外耗时(模拟真机上「一次身份采样要上百毫秒」:
    /// 读闸单飞 + `ps -axo` + proc_pidinfo)。
    delay: Duration,
}

impl ForegroundScript {
    fn with_delay(samples: Vec<Result<super::ForegroundSample, String>>, delay: Duration) -> Self {
        assert!(!samples.is_empty(), "脚本必须至少有一个样本");
        Self {
            samples: std::sync::Mutex::new(samples),
            counter: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            delay,
        }
    }

    fn next(&self) -> Result<super::ForegroundSample, String> {
        let index = self
            .counter
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let samples = self.samples.lock().unwrap();
        let index = index.min(samples.len() - 1);
        let sample = samples[index].clone();
        drop(samples);
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        sample
    }

    /// 一次观察的读数:before / after 两份(生产里 = **同一份进程表**解释出的
    /// 两次前台进程组采样)。
    fn next_readings(&self) -> Result<super::ForegroundReadings, String> {
        let before = self.next()?;
        let after = self.next()?;
        Ok(super::ForegroundReadings { before, after })
    }

    fn calls(&self) -> usize {
        self.counter.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// 读到了前台身份与实例进程。
fn fg_sample(agent: &str, pid: i32) -> Result<super::ForegroundSample, String> {
    Ok(super::ForegroundSample {
        agent_id: Some(agent.to_string()),
        instance_pid: Some(pid),
    })
}

/// **这一刻读不到**前台身份 —— 瞬时不可得,不是实例已换。
fn fg_unknown() -> Result<super::ForegroundSample, String> {
    Ok(super::ForegroundSample {
        agent_id: None,
        instance_pid: None,
    })
}

/// 采样器报错(生产上「取不到前台进程组」/「采样期间前台已变化」)。
fn fg_error(message: &str) -> Result<super::ForegroundSample, String> {
    Err(message.to_string())
}

/// 装上脚本化前台采样的会话(身份 = pid + 固定启动时间)。
fn scripted_identity_session(
    samples: Vec<Result<super::ForegroundSample, String>>,
) -> (
    tauri::App<tauri::test::MockRuntime>,
    super::PtyRuntimeSession<tauri::test::MockRuntime>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<ForegroundScript>,
) {
    scripted_identity_session_with_delay(samples, Duration::ZERO)
}

/// 同上,但每次前台采样额外耗时 `delay`(模拟真机上慢的身份采样)。
fn scripted_identity_session_with_delay(
    samples: Vec<Result<super::ForegroundSample, String>>,
    delay: Duration,
) -> (
    tauri::App<tauri::test::MockRuntime>,
    super::PtyRuntimeSession<tauri::test::MockRuntime>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<ForegroundScript>,
) {
    let (_app, mut session, written) = refresh_fixture(
        std::sync::Arc::new(super::RuntimeReadGate::default()),
        std::sync::Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    let script = std::sync::Arc::new(ForegroundScript::with_delay(samples, delay));
    session.read_hooks.as_mut().unwrap().foreground = {
        let script = script.clone();
        std::sync::Arc::new(move || script.next_readings())
    };
    (_app, session, written, script)
}

/// 注册表里放一条**指向本实例**的条目(watcher 对账后的形态)。
fn seed_registry_for_instance(
    session: &super::PtyRuntimeSession<tauri::test::MockRuntime>,
    generation: &str,
) {
    state_registry::seed(
        &session.state_registry,
        "fixture",
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        vec![],
        None,
    );
    state_registry::reconcile_observed_instance(
        &session.state_registry,
        "fixture",
        "claude-code",
        Some(generation),
    );
}

/// 回归(fix round 4):身份**暂不可得**必须在同一个绝对期限内重试到
/// **同一个原实例** —— 不得当成「实例已换」。
///
/// 真机证据(run df33f2e931e4,2026-11-11):写入当下前台身份采样瞬时读不到
/// (读闸被占用 / 前台进程组读不到),旧实现直接报「实例已换」,字段零进展
/// 失败,用户的待生效意图还会被前端整条丢掉。
#[test]
fn transient_identity_unavailability_retries_to_the_same_instance() {
    let (_app, mut session, _written, script) = scripted_identity_session(vec![
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242), // refresh:目标实例 A
        fg_unknown(),                   // 第一次复核:读不到(瞬时)
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242), // 重试后:同一个实例 A
    ]);
    session.refresh().unwrap();
    session
        .check_instance_until(Instant::now() + Duration::from_secs(1))
        .expect("瞬时不可得必须重试到同一个原实例,不得报实例已换");
    assert!(
        script.calls() >= 5,
        "必须真的重试过(不能一次就判死): {}",
        script.calls()
    );
}

/// 回归(fix round 4):**真实更换**必须被拒绝,而且瞬时不可得**不得掩盖**
/// 它 —— 最终错误必须是「实例已换」,不是「暂不可得」。
#[test]
fn real_instance_change_is_rejected_after_a_transient_blip() {
    let (_app, mut session, _written, _script) = scripted_identity_session(vec![
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242), // refresh:目标实例 A
        fg_error("取不到前台进程组"),   // 瞬时不可得
        fg_sample("claude-code", 5151), // 重试后读到**另一个**实例 B
        fg_sample("claude-code", 5151),
    ]);
    session.refresh().unwrap();
    let error = session
        .check_instance_until(Instant::now() + Duration::from_secs(1))
        .expect_err("真实更换必须被拒绝");
    assert_eq!(
        error,
        kaya_core::agents::runtime_config::RUNTIME_ERR_INSTANCE_CHANGED,
        "瞬时不可得不得掩盖真实更换: {error}"
    );
}

/// 回归(fix round 4):「读不到」的**具体原因**必须有固定短码(零正文),
/// 让现场一眼看出卡在哪一步 —— 而不是所有「读不到」都长成同一个码。
#[test]
fn identity_unavailable_reasons_are_fixed_zero_content_short_codes() {
    use crate::agent_runtime::RUNTIME_SESSION_ERR_UNAVAILABLE;
    // 采样器固定原因 → 短码(不是自由文本)。
    for (error, reason) in [
        (
            super::IDENTITY_PGID_UNREADABLE.to_string(),
            super::IDENTITY_PGID_UNREADABLE,
        ),
        (
            super::IDENTITY_FOREGROUND_CHANGED.to_string(),
            super::IDENTITY_FOREGROUND_CHANGED,
        ),
    ] {
        let classified = super::classify_foreground_error(error);
        assert_eq!(
            classified,
            format!("{RUNTIME_SESSION_ERR_UNAVAILABLE}{reason}"),
            "采样器的失败必须映射成固定短码"
        );
        assert_eq!(super::unavailable_reason(&classified), Some(reason));
    }
    // 未知错误 → 通用「读不到」短码(仍不得带自由文本)。
    let generic = super::classify_foreground_error("某个未知的采样失败".into());
    assert_eq!(
        generic,
        format!(
            "{RUNTIME_SESSION_ERR_UNAVAILABLE}{}",
            super::IDENTITY_UNREADABLE
        )
    );
    // 已知闭集之外 → 不产生短码(不得凭空造码)。
    assert_eq!(
        super::unavailable_reason("runtime_session_unavailable:别的码"),
        None
    );
}

/// 回归(fix round 4):A→B→A **不得**复用旧许可 —— 采样期间读到过别的
/// 身份,旧许可就作废;后续样本「又对上」也不得继续。
#[test]
fn instance_change_must_not_be_reused_by_a_later_matching_sample() {
    let (_app, mut session, _written, _script) = scripted_identity_session(vec![
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242), // refresh:目标实例 A
        fg_sample("claude-code", 5151), // 采样期间换到了 B
        fg_sample("claude-code", 4242), // 又读回 A(旧许可不得复活)
        fg_sample("claude-code", 4242),
    ]);
    session.refresh().unwrap();
    let error = session
        .check_instance_until(Instant::now() + Duration::from_secs(1))
        .expect_err("读过别的实例后不得复用旧许可");
    assert_eq!(
        error,
        kaya_core::agents::runtime_config::RUNTIME_ERR_INSTANCE_CHANGED,
        "{error}"
    );
}

/// 回归(fix round 4):**持续**未知必须有界失败 —— 报「暂不可得」
/// (可重试),不得报「实例已换」(那会让前端丢掉用户的待生效意图);
/// 写入闸同样零写入。
#[test]
fn persistent_unknown_identity_stays_bounded_and_retryable() {
    use crate::agent_runtime::RuntimeSession;
    let (_app, mut session, written, _script) = scripted_identity_session(vec![
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242), // refresh:目标实例 A
        fg_unknown(),                   // 之后一直读不到
    ]);
    session.refresh().unwrap();
    let started = Instant::now();
    let error = session
        .check_instance_until(Instant::now() + Duration::from_millis(300))
        .expect_err("持续未知必须有界失败");
    let elapsed = started.elapsed();
    assert!(
        error.starts_with(crate::agent_runtime::RUNTIME_SESSION_ERR_UNAVAILABLE),
        "持续未知必须报暂不可得(可重试),不得报实例已换: {error}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "必须在同一个绝对期限内收敛: {elapsed:?}"
    );
    // 写入闸:同样零写入 + 同样的「暂不可得」口径。
    let error = session
        .write_key(RuntimeKey::Char('x'))
        .expect_err("持续未知时写入闸必须零写入");
    assert!(
        error.starts_with(crate::agent_runtime::RUNTIME_SESSION_ERR_UNAVAILABLE),
        "写入闸必须报暂不可得(可重试),不得报实例已换: {error}"
    );
    assert_eq!(
        written.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "持续未知时必须零写入"
    );
}

// ============================================================================
// fix round 5:写域身份预算(I1)· 退出语义(I2)· decisive 短码(M1)
// ============================================================================

/// 回归(fix round 5, I1):写域**内**的身份复核重试窗口必须绑定**当前剩余
/// 写 deadline** —— 固定 120ms 的窗口在真机(读闸单飞 + `ps -axo` +
/// proc_pidinfo)上会**系统性拒绝**本可成功的写入。
///
/// 真机证据(run c008ae7e85ff,2026-11-11):两次
/// `runtime_write_gate {reason:"identity_unavailable"}`,整窗读不到 →
/// 字段零进展失败;读屏与身份采样在真机上单次就要上百毫秒。
#[test]
fn in_domain_identity_retry_uses_the_remaining_write_deadline() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::atomic::Ordering;
    // 每次前台采样睡 80ms → 一次观察(两次采样)≈160ms:
    // 旧窗口(固定 120ms)会在观察中途越窗 → 整窗读不到 → 零写入;
    // 新窗口(≤400ms)能把同一个实例看完 → 写入放行。
    let (_app, mut session, written, _script) = scripted_identity_session_with_delay(
        vec![fg_sample("claude-code", 4242)],
        Duration::from_millis(80),
    );
    // 域的独占租约:运行时配置写入必须在**持有域**时进行(域内写入闸要
    // 核对持域者与在途计数)。
    let permit = session.domain.acquire().unwrap();
    observe_runtime_screen(&mut session);
    session.refresh().unwrap();
    let result = session.write_key(RuntimeKey::Text("/model".into()));
    drop(permit);
    assert!(
        result.is_ok(),
        "身份采样慢时不得系统性拒绝写入(域内重试必须绑定剩余写 deadline): {result:?}"
    );
    assert_eq!(
        written.load(Ordering::SeqCst),
        "/model".len(),
        "同一个实例必须真的写出去(写入的字节数)"
    );
}

/// 回归(fix round 5, I1;Task 6T 后语义更新):窗口计算本身是纯函数 ——
/// 明确「**绝不超出剩余写 deadline**」「其余至少留 1/3 给 receipt / 续跑许可 /
/// 帧复核 / 写入」两条硬语义(不依赖墙钟)。
///
/// Task 6T:域内窗口从「每次复核各拿 remaining/2、上界 400ms」改成**两次复核
/// 共享**的子预算(剩余的 2/3,上界 1.2s)—— 语义细节见
/// `the_in_domain_identity_sub_budget_is_two_thirds_of_the_remaining_budget`。
#[test]
fn in_domain_identity_window_is_bounded_by_the_remaining_write_deadline() {
    use super::in_domain_identity_window_for;
    for remaining in [
        Duration::ZERO,
        Duration::from_millis(1),
        Duration::from_millis(100),
        Duration::from_millis(600),
        Duration::from_secs(2),
        Duration::from_secs(30),
    ] {
        let window = in_domain_identity_window_for(remaining);
        assert!(
            window <= remaining,
            "身份窗口不得超出剩余写 deadline: {window:?} > {remaining:?}"
        );
        assert!(
            remaining.saturating_sub(window) >= remaining / 3,
            "receipt/续跑许可/帧复核/写入至少要留 1/3: 剩余 {remaining:?} 窗口 {window:?}"
        );
    }
    assert_eq!(
        in_domain_identity_window_for(Duration::ZERO),
        Duration::ZERO
    );
}

/// 回归(fix round 5, I1 护栏):窗口变大**不得**放宽「真实更换」的拒绝 ——
/// 采样期间读到别的实例,仍然是实例已换(零写入)。
#[test]
fn slow_identity_sampling_still_rejects_a_real_instance_change() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::atomic::Ordering;
    // refresh(2 次采样)+ 域外两次复核(各 2 次)= 6 次读到 A;
    // 域内复核读到 B → 真实更换。
    let (_app, mut session, written, _script) = scripted_identity_session_with_delay(
        vec![
            fg_sample("claude-code", 4242),
            fg_sample("claude-code", 4242),
            fg_sample("claude-code", 4242),
            fg_sample("claude-code", 4242),
            fg_sample("claude-code", 4242),
            fg_sample("claude-code", 4242),
            fg_sample("claude-code", 5151),
            fg_sample("claude-code", 5151),
        ],
        Duration::from_millis(80),
    );
    observe_runtime_screen(&mut session);
    let permit = session.domain.acquire().unwrap();
    session.refresh().unwrap();
    let error = session
        .write_key(RuntimeKey::Text("/model".into()))
        .expect_err("真实更换必须被拒绝");
    drop(permit);
    assert_eq!(
        error,
        kaya_core::agents::runtime_config::RUNTIME_ERR_INSTANCE_CHANGED,
        "真实更换不得被重试窗口吞掉: {error}"
    );
    assert_eq!(written.load(Ordering::SeqCst), 0, "真实更换必须零写入");
}

/// 回归(fix round 5, I2):「agent 进程消失但 PTY 仍 alive」时,只有
/// **OS 明确证明原 pid 已死** **且** 注册表仍指向本实例,才允许判
/// `Exited`;其它未知保持 `Busy`(零写入)。
///
/// 项目不变量:「识别不确定 ≠ 退出证据」。
#[test]
fn a_dead_instance_with_os_death_evidence_is_exited() {
    use crate::agent_runtime::{RuntimeSession, RuntimeSessionState};
    let (_app, mut session, _written, _script) = scripted_identity_session(vec![
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242), // refresh:目标实例 A
        fg_unknown(),                   // 之后认不出前台(进程没了)
    ]);
    observe_runtime_screen(&mut session);
    seed_registry_for_instance(&session, "4242:100");
    // OS 明确证明原 pid 已死。
    session.read_hooks.as_mut().unwrap().death = std::sync::Arc::new(|pid| pid == 4242);
    session.refresh().unwrap();
    assert_eq!(
        session.state(),
        RuntimeSessionState::Exited,
        "OS 明确证明原 pid 已死 + 注册表仍指向本实例 → 必须判 Exited"
    );
}

/// 回归(fix round 5, I2 护栏):**没有** OS 死亡证据时,「认不出前台」
/// 只是未知 —— 必须保持 Busy,不得判 Exited(否则会把用户的待生效意图
/// 整条丢掉)。
#[test]
fn an_unproven_death_stays_busy_and_writes_nothing() {
    use crate::agent_runtime::{RuntimeSession, RuntimeSessionState};
    use std::sync::atomic::Ordering;
    let (_app, mut session, written, _script) = scripted_identity_session(vec![
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242), // refresh:目标实例 A
        fg_unknown(),                   // 之后认不出前台(进程没了)
    ]);
    observe_runtime_screen(&mut session);
    seed_registry_for_instance(&session, "4242:100");
    // OS **没有**给出死亡证据(探针说还活着 / 读不到)。
    session.read_hooks.as_mut().unwrap().death = std::sync::Arc::new(|_pid| false);
    let permit = session.domain.acquire().unwrap();
    session.refresh().unwrap();
    assert_eq!(
        session.state(),
        RuntimeSessionState::Busy,
        "没有 OS 死亡证据时,未知 ≠ 退出:必须保持 Busy"
    );
    let error = session
        .write_key(RuntimeKey::Text("/model".into()))
        .expect_err("未知时写入闸必须零写入");
    drop(permit);
    assert!(
        error.starts_with(crate::agent_runtime::RUNTIME_SESSION_ERR_UNAVAILABLE),
        "未知时必须报暂不可得(可重试),不得报实例已换: {error}"
    );
    assert_eq!(written.load(Ordering::SeqCst), 0, "未知时必须零写入");
}

/// 回归(fix round 5, I2 护栏):注册表若已指向**别的**代号,那「原 pid
/// 死了」是**别人的**生死 —— 不得拿来判本实例退出。
#[test]
fn death_evidence_requires_the_registry_to_still_point_at_this_instance() {
    use crate::agent_runtime::{RuntimeSession, RuntimeSessionState};
    let (_app, mut session, _written, _script) = scripted_identity_session(vec![
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242), // refresh:目标实例 A
        fg_unknown(),
    ]);
    observe_runtime_screen(&mut session);
    // 注册表已换代(指向另一个实例)。
    seed_registry_for_instance(&session, "9999:1");
    session.read_hooks.as_mut().unwrap().death = std::sync::Arc::new(|pid| pid == 4242);
    session.refresh().unwrap();
    assert_eq!(
        session.state(),
        RuntimeSessionState::Busy,
        "注册表已换代时不得拿原 pid 的死亡判本实例退出"
    );
}

/// 回归(fix round 5, I2):写入闸的「实例已换」同样要有**明确死亡证据** ——
/// 有证据 → 终局(`agent_runtime_instance_changed`,前端丢弃待生效意图);
/// 无证据 → 仍是可重试的「暂不可得」(前端保留意图)。
#[test]
fn the_write_gate_only_calls_an_instance_dead_on_proven_evidence() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::atomic::Ordering;
    // 有死亡证据 → 终局。
    let (_app, mut session, written, _script) = scripted_identity_session(vec![
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242),
        fg_unknown(),
    ]);
    observe_runtime_screen(&mut session);
    seed_registry_for_instance(&session, "4242:100");
    session.read_hooks.as_mut().unwrap().death = std::sync::Arc::new(|pid| pid == 4242);
    let permit = session.domain.acquire().unwrap();
    session.refresh().unwrap();
    let error = session
        .write_key(RuntimeKey::Text("/model".into()))
        .expect_err("已死实例必须零写入");
    drop(permit);
    assert_eq!(
        error,
        kaya_core::agents::runtime_config::RUNTIME_ERR_INSTANCE_CHANGED,
        "OS 明确证明原 pid 已死 → 写入闸必须报实例已换: {error}"
    );
    assert_eq!(written.load(Ordering::SeqCst), 0, "必须零写入");

    // 无死亡证据 → 可重试。
    let (_app, mut session, written, _script) = scripted_identity_session(vec![
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242),
        fg_unknown(),
    ]);
    observe_runtime_screen(&mut session);
    seed_registry_for_instance(&session, "4242:100");
    session.read_hooks.as_mut().unwrap().death = std::sync::Arc::new(|_pid| false);
    let permit = session.domain.acquire().unwrap();
    session.refresh().unwrap();
    let error = session
        .write_key(RuntimeKey::Text("/model".into()))
        .expect_err("未知时写入闸必须零写入");
    drop(permit);
    assert!(
        error.starts_with(crate::agent_runtime::RUNTIME_SESSION_ERR_UNAVAILABLE),
        "无死亡证据时必须报暂不可得(可重试): {error}"
    );
    assert_eq!(written.load(Ordering::SeqCst), 0, "必须零写入");
}

/// 回归(fix round 5, M1):**decisive**(域内)写入闸短码必须带**具体原因**,
/// 不能只有笼统的 `identity_unavailable` —— 下一次真实 run 要能一眼定位
/// 卡在读闸 / 前台 / 启动时间哪一步。仍然是固定短码、零正文。
#[test]
fn the_decisive_write_gate_reports_the_specific_identity_reason() {
    use crate::agent_runtime::RuntimeSession;
    // 前 6 次采样正常(refresh 2 次 + 域外两次复核各 2 次),之后读不到 →
    // 域内 decisive 复核失败。
    let (_app, mut session, _written, _script) = scripted_identity_session(vec![
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242),
        fg_unknown(),
    ]);
    observe_runtime_screen(&mut session);
    let permit = session.domain.acquire().unwrap();
    session.refresh().unwrap();
    session
        .write_key(RuntimeKey::Text("/model".into()))
        .expect_err("域内身份不可得必须零写入");
    drop(permit);
    assert_eq!(
        session.last_write_gate_reason(),
        Some(super::IDENTITY_AGENT_UNMATCHED),
        "decisive 短码必须带具体原因,不得压成笼统的 identity_unavailable"
    );
}

/// 回归(fix round 5, 第二次修复 —— 真机 run 2cc9c8b33527 定位):协调库在
/// 「发许可 → 末检」之间被提交(watcher 的 status_update 等)→ 旧回执作废。
///
/// 末检**绝不复用**旧回执:此刻**重新裁决**一次许可(纯读、同一权威快照),
/// 并用新回执重跑同一套 registry 侧核对;重新裁决失败 → 零写入。
///
/// 真机证据(run 2cc9c8b33527,2026-11-11):`runtime_write_gate
/// {reason:"receipt_not_current"}`,紧跟在一条 watcher `status_update`
/// 之后 63ms —— 旧实现把「代际被提交」当成「授权被撤销」,字段零进展失败。
#[tokio::test]
async fn a_stale_coordination_receipt_is_re_decided_at_the_final_check() {
    use crate::agent_runtime::RuntimeSession;
    use kaya_core::coordination::{engine::CoordinationEngine, model::SchedulingAuthority};
    use kaya_core::pty::interaction_watch::InteractionWatcher;
    use std::sync::{atomic::Ordering, Arc};
    const IDLE: &str = "result\n❯ \nfooter";
    let directory = tempfile::tempdir().unwrap();
    let (engine, actor) =
        CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into()).unwrap();
    let (_app, mut session, written) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    observe_runtime_screen(&mut session);
    seed_registry_for_instance(&session, "4242:100");
    // 协调库代际:域内阶段持续推进(= 真机上 watcher 的 status_update 在
    // 「发许可 → 末检」之间提交)→ 域内发出的回执必被作废。
    let epoch = kaya_core::coordination::work_store::gate_epoch::GateEpoch::for_control_path(
        &directory.path().join("work.sqlite"),
    )
    .unwrap();
    let samples = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    session.read_hooks.as_mut().unwrap().foreground = {
        let samples = samples.clone();
        let epoch = epoch.clone();
        Arc::new(move || {
            let index = samples.fetch_add(1, Ordering::SeqCst);
            if index >= 4 {
                epoch.bump();
            }
            let sample = super::ForegroundSample {
                agent_id: Some("claude-code".into()),
                instance_pid: Some(4242),
            };
            Ok(super::ForegroundReadings {
                before: sample.clone(),
                after: sample,
            })
        })
    };
    let registry = session.state_registry.clone();
    let history = session.history.clone();
    let domain = session.domain.clone();
    let permit = domain.acquire().unwrap();
    let runtime = tokio::runtime::Handle::current();
    let gate_engine = engine.clone();
    // `prepare_coordination` 内部 `runtime.block_on(..)` → 必须在 runtime 之外调用。
    let task = tokio::task::spawn_blocking(move || {
        let mut watcher = InteractionWatcher::new(&session.catalog).0;
        for _ in 0..10 {
            poll_runtime_frame(&registry, &history, &mut watcher, IDLE);
        }
        session.refresh().unwrap();
        session
            .prepare_coordination(
                gate_engine,
                SchedulingAuthority::Legacy,
                0,
                "a".repeat(64),
                vec!["model".into()],
                runtime,
            )
            .unwrap();
        session.write_key(RuntimeKey::Text("/model".into()))
    });
    let result = task.await.unwrap();
    drop(permit);
    assert!(
        result.is_ok(),
        "回执作废必须在末检重新裁决,不得零进展失败: {result:?}"
    );
    assert_eq!(
        written.load(Ordering::SeqCst),
        "/model".len(),
        "重新裁决通过后必须真的写出去"
    );
    actor.shutdown().await.unwrap();
}

/// 回归(fix round 5, 第二次修复,护栏):回执作废后重新裁决,**不得**放宽
/// 实例侧判据 —— 注册表已换代时仍然零写入。
#[tokio::test]
async fn a_stale_receipt_cannot_be_re_decided_after_the_instance_changed() {
    use crate::agent_runtime::RuntimeSession;
    use kaya_core::coordination::{engine::CoordinationEngine, model::SchedulingAuthority};
    use kaya_core::pty::interaction_watch::InteractionWatcher;
    use std::sync::{atomic::Ordering, Arc};
    const IDLE: &str = "result\n❯ \nfooter";
    let directory = tempfile::tempdir().unwrap();
    let (engine, actor) =
        CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into()).unwrap();
    let (_app, mut session, written) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    observe_runtime_screen(&mut session);
    seed_registry_for_instance(&session, "4242:100");
    let epoch = kaya_core::coordination::work_store::gate_epoch::GateEpoch::for_control_path(
        &directory.path().join("work.sqlite"),
    )
    .unwrap();
    let samples = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    session.read_hooks.as_mut().unwrap().foreground = {
        let samples = samples.clone();
        let epoch = epoch.clone();
        Arc::new(move || {
            let index = samples.fetch_add(1, Ordering::SeqCst);
            if index >= 4 {
                epoch.bump();
            }
            let sample = super::ForegroundSample {
                agent_id: Some("claude-code".into()),
                instance_pid: Some(4242),
            };
            Ok(super::ForegroundReadings {
                before: sample.clone(),
                after: sample,
            })
        })
    };
    let registry = session.state_registry.clone();
    let history = session.history.clone();
    let domain = session.domain.clone();
    let permit = domain.acquire().unwrap();
    let runtime = tokio::runtime::Handle::current();
    let gate_engine = engine.clone();
    let task = tokio::task::spawn_blocking(move || {
        let mut watcher = InteractionWatcher::new(&session.catalog).0;
        for _ in 0..10 {
            poll_runtime_frame(&registry, &history, &mut watcher, IDLE);
        }
        session.refresh().unwrap();
        session
            .prepare_coordination(
                gate_engine,
                SchedulingAuthority::Legacy,
                0,
                "a".repeat(64),
                vec!["model".into()],
                runtime,
            )
            .unwrap();
        // 注册表换代:实例已经不是本会话绑定的那一个。
        if let Some(mut map) = session.state_registry.try_lock() {
            if let Some(entry) = map.get_mut("fixture") {
                entry.observed_instance_generation = Some("9999:1".into());
            }
        }
        session.write_key(RuntimeKey::Text("/model".into()))
    });
    let result = task.await.unwrap();
    drop(permit);
    assert!(
        result.is_err(),
        "注册表已换代时不得因为「重新裁决」而放行: {result:?}"
    );
    assert_eq!(written.load(Ordering::SeqCst), 0, "实例已换代必须零写入");
    actor.shutdown().await.unwrap();
}

/// 回归(Task 6R, N1):末检里的**顺序**必须把「当前原帧 / 样式 / resize /
/// grid / 指纹」放在**最后** —— 许可重裁决(含 DB 读取)排在它之前。
///
/// 旧顺序:frame 复核 → 许可重裁决(DB 读)→ OS 写。中间的 DB 读取把
/// 「已核验的帧」与「真正写下去」之间撑开一个 TUI 重画窗口:Kimi 在这
/// 段时间画出的 `/` 命令菜单会被无视,按键落进已经变了的那一帧。
///
/// 断言(用步骤轨迹证明顺序):
/// * 许可 / 来源核对 / 身份复核**都先于**最终 frame 复核;
/// * frame 复核是**最后一步** —— 之后除真正的 OS 写入外,没有 DB 读取、
///   读屏或授权动作。
#[tokio::test]
async fn the_final_frame_check_is_the_last_evidence_before_the_write() {
    use crate::agent_runtime::RuntimeSession;
    use kaya_core::coordination::{engine::CoordinationEngine, model::SchedulingAuthority};
    use kaya_core::pty::interaction_watch::InteractionWatcher;
    use std::sync::{atomic::Ordering, Arc};
    const IDLE: &str = "result\n❯ \nfooter";
    let directory = tempfile::tempdir().unwrap();
    let (engine, actor) =
        CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into()).unwrap();
    let (_app, mut session, written) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    observe_runtime_screen(&mut session);
    seed_registry_for_instance(&session, "4242:100");
    // 域内阶段推进协调库代际 → 域内发出的回执必被作废 → 末检必须
    // **重新裁决**(这一步含一次 DB 读取,正是要排在 frame 复核之前的)。
    let epoch = kaya_core::coordination::work_store::gate_epoch::GateEpoch::for_control_path(
        &directory.path().join("work.sqlite"),
    )
    .unwrap();
    let samples = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    session.read_hooks.as_mut().unwrap().foreground = {
        let samples = samples.clone();
        let epoch = epoch.clone();
        Arc::new(move || {
            let index = samples.fetch_add(1, Ordering::SeqCst);
            if index >= 4 {
                epoch.bump();
            }
            let sample = super::ForegroundSample {
                agent_id: Some("claude-code".into()),
                instance_pid: Some(4242),
            };
            Ok(super::ForegroundReadings {
                before: sample.clone(),
                after: sample,
            })
        })
    };
    let registry = session.state_registry.clone();
    let history = session.history.clone();
    let domain = session.domain.clone();
    let permit = domain.acquire().unwrap();
    let runtime = tokio::runtime::Handle::current();
    let gate_engine = engine.clone();
    let task = tokio::task::spawn_blocking(move || {
        let mut watcher = InteractionWatcher::new(&session.catalog).0;
        for _ in 0..10 {
            poll_runtime_frame(&registry, &history, &mut watcher, IDLE);
        }
        session.refresh().unwrap();
        session
            .prepare_coordination(
                gate_engine,
                SchedulingAuthority::Legacy,
                0,
                "a".repeat(64),
                vec!["model".into()],
                runtime,
            )
            .unwrap();
        let result = session.write_key(RuntimeKey::Text("/model".into()));
        (result, session.write_gate_steps())
    });
    let (result, steps) = task.await.unwrap();
    drop(permit);
    assert!(
        result.is_ok(),
        "回执作废必须在末检重新裁决,不得零进展失败: {result:?}"
    );
    assert_eq!(
        written.load(Ordering::SeqCst),
        "/model".len(),
        "重新裁决通过后必须真的写出去"
    );
    let index = |code: &str| steps.iter().position(|step| *step == code);
    for code in ["identity", "source_ready", "receipt_re_decided"] {
        let at = index(code);
        let frame_at = index("frame_check");
        assert!(
            at.is_some() && frame_at.is_some() && at < frame_at,
            "{code} 必须排在最终 frame 复核之前(顺序轨迹: {steps:?})"
        );
    }
    assert_eq!(
        steps.last(),
        Some(&"frame_check"),
        "最终 frame 复核必须是写前最后一步(之后除实际写外不得再有 DB/读屏/授权): {steps:?}"
    );
    actor.shutdown().await.unwrap();
}

/// 回归(Task 6R, N1 护栏):协调授权**已被撤销**时,末检的重新裁决必须失败
/// —— 旧回执不得复用,写入必须零字节。
///
/// 撤���的构造:watcher 的**最后观察**过期(>120s)。`runtime_key_source_ready`
/// 不看这个年龄(所以第一道来源核对仍通过),但权威重裁决会看
/// (`identity_entry`)→ 重裁决失败 → `receipt_not_current` → 零写入。
#[tokio::test]
async fn a_revoked_coordination_authorization_cannot_be_re_decided() {
    use crate::agent_runtime::RuntimeSession;
    use kaya_core::coordination::{engine::CoordinationEngine, model::SchedulingAuthority};
    use kaya_core::pty::interaction_watch::InteractionWatcher;
    use std::sync::{atomic::Ordering, Arc};
    const IDLE: &str = "result\n❯ \nfooter";
    let directory = tempfile::tempdir().unwrap();
    let (engine, actor) =
        CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into()).unwrap();
    let (_app, mut session, written) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    observe_runtime_screen(&mut session);
    seed_registry_for_instance(&session, "4242:100");
    let epoch = kaya_core::coordination::work_store::gate_epoch::GateEpoch::for_control_path(
        &directory.path().join("work.sqlite"),
    )
    .unwrap();
    let samples = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let registry_for_hook = session.state_registry.clone();
    session.read_hooks.as_mut().unwrap().foreground = {
        let samples = samples.clone();
        let epoch = epoch.clone();
        let registry = registry_for_hook.clone();
        Arc::new(move || {
            let index = samples.fetch_add(1, Ordering::SeqCst);
            // 第 8 次采样起 = 域内**第二次**身份复核(回执已发出)→ 在此刻
            // 推进代际(让回执作废)并让 watcher 的最后观察过期(撤销)。
            if index >= 4 {
                epoch.bump();
                if let Some(mut map) = registry.try_lock() {
                    if let Some(entry) = map.get_mut("fixture") {
                        entry.last_observation_at =
                            std::time::SystemTime::now() - Duration::from_secs(200);
                    }
                }
            }
            let sample = super::ForegroundSample {
                agent_id: Some("claude-code".into()),
                instance_pid: Some(4242),
            };
            Ok(super::ForegroundReadings {
                before: sample.clone(),
                after: sample,
            })
        })
    };
    let registry = session.state_registry.clone();
    let history = session.history.clone();
    let domain = session.domain.clone();
    let permit = domain.acquire().unwrap();
    let runtime = tokio::runtime::Handle::current();
    let gate_engine = engine.clone();
    let task = tokio::task::spawn_blocking(move || {
        let mut watcher = InteractionWatcher::new(&session.catalog).0;
        for _ in 0..10 {
            poll_runtime_frame(&registry, &history, &mut watcher, IDLE);
        }
        session.refresh().unwrap();
        session
            .prepare_coordination(
                gate_engine,
                SchedulingAuthority::Legacy,
                0,
                "a".repeat(64),
                vec!["model".into()],
                runtime,
            )
            .unwrap();
        let result = session.write_key(RuntimeKey::Text("/model".into()));
        (result, session.last_write_gate_reason())
    });
    let (result, reason) = task.await.unwrap();
    drop(permit);
    assert!(result.is_err(), "授权已撤销时不得放行写入: {result:?}");
    assert_eq!(
        reason,
        Some("receipt_not_current"),
        "重新裁决失败必须记固定短码 receipt_not_current"
    );
    assert_eq!(written.load(Ordering::SeqCst), 0, "授权已撤销必须零写入");
    actor.shutdown().await.unwrap();
}

/// 回归(Task 6R):身份观察**超出窗口**(期限已到 / 读闸排队超时)必须有
/// 自己的固定短码 —— 笼统的「画面暂不可读」在现场看不出是「观察没在
/// 窗口内完成」。仅诊断、零正文;**不改任何预算**。
#[test]
fn an_observation_that_exceeds_its_window_has_its_own_short_code() {
    use crate::agent_runtime::{RUNTIME_SESSION_ERR_GONE, RUNTIME_SESSION_ERR_UNAVAILABLE};
    // 笼统的「读不到」→ 观察超窗短码。
    let generic =
        super::identity_observation_error(format!("{RUNTIME_SESSION_ERR_UNAVAILABLE}画面暂不可读"));
    assert_eq!(
        generic,
        format!(
            "{RUNTIME_SESSION_ERR_UNAVAILABLE}{}",
            super::IDENTITY_OBSERVATION_WINDOW_EXCEEDED
        )
    );
    assert_eq!(
        super::unavailable_reason(&generic),
        Some(super::IDENTITY_OBSERVATION_WINDOW_EXCEEDED),
        "超窗短码必须进闭集(否则写闸/驱动层拿不到具体原因)"
    );
    // 已有具体原因的一律不动。
    for reason in [
        super::IDENTITY_READ_GATE_BUSY,
        super::IDENTITY_UNSTABLE,
        super::IDENTITY_AGENT_UNMATCHED,
        super::IDENTITY_PGID_UNREADABLE,
    ] {
        let classified = format!("{RUNTIME_SESSION_ERR_UNAVAILABLE}{reason}");
        assert_eq!(
            super::identity_observation_error(classified.clone()),
            classified,
            "已有具体原因不得被改写"
        );
    }
    // 不是「读不到」的错误原样返回(例如 pane 真没了)。
    let gone = format!("{RUNTIME_SESSION_ERR_GONE}该 tab 已不存在");
    assert_eq!(super::identity_observation_error(gone.clone()), gone);
}

/// 回归(Task 6B):域外身份复核窗口 = **当前操作剩余预算的 1/2**、上限 1s。
///
/// 约束:剩余不足时**不得超出剩余**;0 → 0;**不得**用固定 1s 取代剩余预算;
/// **不延长** operation / request deadline。
#[test]
fn the_out_of_domain_identity_window_is_half_of_the_remaining_budget() {
    use super::identity_window_for;
    // 剩余 2s(写闸/读屏的完整预算)→ 一半 = 1s(同时是上限)。
    assert_eq!(
        identity_window_for(Duration::from_secs(2)),
        Duration::from_secs(1)
    );
    // 剩余 600ms → 只给一半(另一半留给取域 → 逐键写 → 写后核验)。
    assert_eq!(
        identity_window_for(Duration::from_millis(600)),
        Duration::from_millis(300)
    );
    // 剩余 100ms → 50ms(**不超出剩余**)。
    assert_eq!(
        identity_window_for(Duration::from_millis(100)),
        Duration::from_millis(50)
    );
    // 剩余为 0 → 0(不得凭空给窗口)。
    assert_eq!(identity_window_for(Duration::ZERO), Duration::ZERO);
    // 任何剩余下,窗口都不得超过剩余预算。
    for remaining in [
        Duration::ZERO,
        Duration::from_millis(1),
        Duration::from_millis(999),
        Duration::from_secs(2),
        Duration::from_secs(30),
    ] {
        assert!(
            identity_window_for(remaining) <= remaining,
            "窗口不得超出剩余预算: {remaining:?}"
        );
    }
}

/// 回归(Task 6B):会话级 —— 身份窗口不得超出传入的操作 deadline,且
/// operation / request deadline 本身**不被延长**。
#[test]
fn the_identity_window_never_outlives_the_operation_deadline() {
    let (_app, session, _written, _script) =
        scripted_identity_session(vec![fg_sample("claude-code", 4242)]);
    let operation_before = session.operation_deadline;
    let request_before = session.request_deadline;
    let deadline = Instant::now() + Duration::from_secs(2);
    let window = session.identity_window(deadline);
    assert!(
        window <= deadline,
        "身份窗口不得超出操作 deadline: {window:?} > {deadline:?}"
    );
    assert_eq!(
        session.operation_deadline, operation_before,
        "operation deadline 不得被延长"
    );
    assert_eq!(
        session.request_deadline, request_before,
        "request deadline 不得被延长"
    );
}

/// 回归(Task 6B):一次身份观察**超过旧的固定 400ms**、但低于新窗口时,同一个
/// **原实例**必须能完成 —— 不得系统性拒绝。
///
/// 真机证据(run 79f413117ff7,2026-11-11):decisive 写入闸与驱动层读屏都
/// 报 `identity_observation_window_exceeded` —— 一次观察(两次 `ps -axo`
/// 采样)在这台机器上超过了固定 400ms。
#[test]
fn an_out_of_domain_observation_slower_than_the_old_window_still_completes() {
    // 每次前台采样 250ms → 一次观察(两次采样)≈500ms:
    // 旧的固定 400ms 窗口 → 观察越窗 → 域外复核失败;
    // 新窗口(剩余/2,上限 1s)→ 观察完成 → 同一个原实例通过。
    let (_app, mut session, _written, _script) = scripted_identity_session_with_delay(
        vec![fg_sample("claude-code", 4242)],
        Duration::from_millis(250),
    );
    session.refresh().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    // 生产调用点就是这个形状:域外复核 = identity_window(deadline) 之后复核。
    let window = session.identity_window(deadline);
    session
        .check_instance_until(window)
        .expect("一次观察超过旧 400ms 窗口时,同一原实例必须能完成");
}

/// 回归(2026-11-17):身份复核窗口必须从**绝对 operation deadline** 取,
/// 不能沿用被本步读屏 / 协调闸吃剩的分步预算(2s)。
///
/// 真机证据(run b5c7f9667b30 / 14514df4d9c2,A 侧 8 个 agent pane):
/// `identity_transient_unavailable` 与 `identity_observation_window_exceeded`
/// **同一毫秒成对出现** → 窗口在检查开始时就已经是 0(不是采样慢);C(2 pane)
/// 与同一 pane 稍后的 thinking 都能成功。分步预算的剩余不应决定身份复核能否
/// 开始。
#[test]
fn identity_recheck_windows_are_derived_from_the_operation_deadline() {
    let source = include_str!("../agent_runtime_config_tauri.rs");
    assert!(
        !source.contains("check_instance_until(self.identity_window(deadline))"),
        "身份复核不得以 step deadline 为窗口基准(会把窗口压成 0);统一用 identity_recheck_window()"
    );
    assert!(
        source.contains("fn identity_recheck_window("),
        "必须存在统一的身份复核窗口入口(operation deadline 基准)"
    );
}

/// 窗口策略:operation 预算充足时给到 1s 上限;operation 预算很短时不越界;
/// request deadline 不被延长。
#[test]
fn identity_recheck_window_tracks_the_operation_deadline_and_stays_bounded() {
    let (_app, mut session, _written, _script) =
        scripted_identity_session_with_delay(vec![fg_sample("claude-code", 4242)], Duration::ZERO);
    let request_before = session.request_deadline;
    session.operation_deadline = Instant::now() + Duration::from_secs(10);
    let window = session.identity_recheck_window();
    assert!(
        window >= Instant::now() + Duration::from_millis(900),
        "operation 预算充足时必须给足一次观察: {window:?}"
    );
    assert!(window <= session.operation_deadline);
    session.operation_deadline = Instant::now() + Duration::from_millis(200);
    let short = session.identity_recheck_window();
    assert!(
        short <= session.operation_deadline,
        "不得越出 operation deadline"
    );
    assert_eq!(
        session.request_deadline, request_before,
        "request deadline 不得被延长"
    );
}

/// 端到端形态:分步预算已经耗尽(旧调用点会得到 ~0 窗口)时,一次 120ms 的
/// 身份观察仍必须在**绝对 operation 预算**内完成。
#[test]
fn identity_recheck_completes_after_the_step_budget_is_consumed() {
    let (_app, mut session, _written, _script) = scripted_identity_session_with_delay(
        vec![fg_sample("claude-code", 4242); 8],
        Duration::from_millis(60),
    );
    session.refresh().unwrap();
    session.operation_deadline = Instant::now() + Duration::from_secs(10);
    // 旧调用点的形状:step 预算被读屏 / 协调吃光 → 窗口几乎为 0。
    let starved = session.identity_window(Instant::now());
    assert!(
        starved <= Instant::now() + Duration::from_millis(5),
        "step deadline 已过时窗口必然为 0: {starved:?}"
    );
    session
        .check_instance_until(session.identity_recheck_window())
        .expect("一次 ~120ms 的身份观察必须在 operation 预算内完成");
}

/// 回归(Task 6S):一次 observation **只读一次进程表**,但仍采**两次**前台组。
///
/// 旧实现:一次 observation 跑两遍 `sample_foreground_process`,每遍 fork 一次
/// 全量 `ps -axo` —— 真机上「两次完整进程表读取」正是
/// `identity_observation_window_exceeded` 的直接来源(run 79f413117ff7 /
/// 9c06f2f62725)。
#[test]
fn one_observation_reads_the_process_table_once_and_samples_the_foreground_twice() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let catalog = load_catalog();
    let reads = Arc::new(AtomicUsize::new(0));
    let samples = Arc::new(AtomicUsize::new(0));
    let readings = super::foreground_readings(
        || {
            samples.fetch_add(1, Ordering::SeqCst);
            Some(4242)
        },
        || {
            reads.fetch_add(1, Ordering::SeqCst);
            vec![ProcRow {
                pid: 4242,
                ppid: 1,
                tokens: vec!["claude".into()],
                shim_tokens: Vec::new(),
                script_segments: Vec::new(),
                native_command: None,
            }]
        },
        &catalog,
        false,
        Some(1),
    )
    .expect("前台组可读");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        1,
        "一次 observation 只能读一次进程表"
    );
    assert_eq!(
        samples.load(Ordering::SeqCst),
        2,
        "前台进程组仍要采两次(before/after)"
    );
    assert_eq!(readings.before.instance_pid, Some(4242));
    assert_eq!(readings.after.instance_pid, Some(4242));
    // 观察层:一次 observation 只调一次采样器(= 一次进程表读取)。
    let calls = Arc::new(AtomicUsize::new(0));
    let observation = super::complete_foreground_identity(
        Instant::now() + Duration::from_secs(1),
        || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(readings.clone())
        },
        |pid| InstanceIdentity {
            pid,
            started_at: 100,
        },
    )
    .expect("观察必须成功");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "一次 observation 只调一次采样器"
    );
    assert!(observation.settled, "同一实例的两份读数必须 settled");
}

/// 回归(Task 6S):after 的前台进程组指向**进程表里不存在**的进程(它在表
/// 读取之后才启动)→ 那份读数**读不到**,整次观察 Unknown/暂不可得;
/// **绝不复用** before 的旧身份。
#[test]
fn an_after_pgid_missing_from_the_snapshot_stays_unknown() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let catalog = load_catalog();
    let pgids = Arc::new(AtomicUsize::new(0));
    let readings = super::foreground_readings(
        || {
            let index = pgids.fetch_add(1, Ordering::SeqCst);
            Some(if index == 0 { 4242 } else { 9999 })
        },
        || {
            vec![ProcRow {
                pid: 4242,
                ppid: 1,
                tokens: vec!["claude".into()],
                shim_tokens: Vec::new(),
                script_segments: Vec::new(),
                native_command: None,
            }]
        },
        &catalog,
        false,
        Some(1),
    )
    .expect("两份读数都要解析得出来");
    assert_eq!(readings.before.agent_id.as_deref(), Some("claude-code"));
    // after 指向表外进程 → 认不出前台是谁(绝不退回 before 的身份)。
    assert_eq!(
        readings.after.agent_id, None,
        "after 指向进程表里不存在的进程 → 必须读不到"
    );
    let observation = super::complete_foreground_identity(
        Instant::now() + Duration::from_secs(1),
        || Ok(readings.clone()),
        |pid| InstanceIdentity {
            pid,
            started_at: 100,
        },
    )
    .expect("观察本身不报错");
    assert!(
        !observation.settled,
        "after 侧读不到 → before 的旧身份不得被放行"
    );
    assert_eq!(
        observation.unavailable,
        Some(super::IDENTITY_AGENT_UNMATCHED)
    );
}

/// 回归(Task 6S):一次观察里 before/after 命中**不同实例** → 必须判
/// 「实例已换」(Changed),旧许可作废(零写入)。
#[test]
fn a_to_b_inside_one_observation_is_a_real_instance_change() {
    let (_app, mut session, _written, _script) = scripted_identity_session(vec![
        fg_sample("claude-code", 4242),
        fg_sample("claude-code", 4242), // refresh: before / after = A
        fg_sample("claude-code", 4242), // 复核: before = A
        fg_sample("claude-code", 5151), // 复核: after  = B(另一个实例)
    ]);
    session.refresh().unwrap();
    let error = session
        .check_instance_until(Instant::now() + Duration::from_secs(1))
        .expect_err("before/after 命中不同实例必须判实例已换");
    assert_eq!(
        error,
        kaya_core::agents::runtime_config::RUNTIME_ERR_INSTANCE_CHANGED,
        "{error}"
    );
}

/// 装一个「按调用序号延迟」的前台钩子:前 `fast_calls` 次不延迟
/// (refresh + 域外两次复核),之后**每次观察**延迟 `delay`
/// (一次观察 = 两次前台组采样 → 观察成本 = 2 × delay)。
fn install_delayed_identity_hook(
    session: &mut super::PtyRuntimeSession<tauri::test::MockRuntime>,
    fast_calls: usize,
    delay: Duration,
) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    session.read_hooks.as_mut().unwrap().foreground = {
        let calls = calls.clone();
        std::sync::Arc::new(move || {
            let index = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if index >= fast_calls {
                std::thread::sleep(delay);
                std::thread::sleep(delay);
            }
            let sample = super::ForegroundSample {
                agent_id: Some("claude-code".into()),
                instance_pid: Some(4242),
            };
            Ok(super::ForegroundReadings {
                before: sample.clone(),
                after: sample,
            })
        })
    };
    calls
}

/// 回归(Task 6T):写域内**共享**的身份子预算 = 剩余写 deadline 的 **2/3**、
/// 上限 1.2s、剩余不足时不超过剩余。
///
/// 两次身份复核**共用**这一个期限 —— 各自 remaining/2 会让两次各吃一半,
/// 合计吃光整个写预算(receipt / 续跑许可 / 帧复核 / 真正的写入就没了)。
#[test]
fn the_in_domain_identity_sub_budget_is_two_thirds_of_the_remaining_budget() {
    use super::in_domain_identity_window_for;
    // 剩余 2s(写闸完整预算)→ 2/3 = 1.33s → 上限 1.2s。
    assert_eq!(
        in_domain_identity_window_for(Duration::from_secs(2)),
        Duration::from_millis(1200)
    );
    // 剩余 1.5s → 1s。
    assert_eq!(
        in_domain_identity_window_for(Duration::from_millis(1500)),
        Duration::from_secs(1)
    );
    // 剩余 900ms → 600ms。
    assert_eq!(
        in_domain_identity_window_for(Duration::from_millis(900)),
        Duration::from_millis(600)
    );
    // 剩余 300ms → 200ms(2/3),**不得超出剩余**。
    assert_eq!(
        in_domain_identity_window_for(Duration::from_millis(300)),
        Duration::from_millis(200)
    );
    // 剩余为 0 → 0(不得凭空给预算)。
    assert_eq!(
        in_domain_identity_window_for(Duration::ZERO),
        Duration::ZERO
    );
    // 任意剩余:子预算 ≤ 剩余(写 deadline 绝不被延长),且 ≤ 上限 1.2s;
    // 其余至少留 1/3 给 receipt / 续跑许可 / 帧复核 / 写入。
    for remaining in [
        Duration::ZERO,
        Duration::from_millis(1),
        Duration::from_millis(150),
        Duration::from_millis(999),
        Duration::from_secs(2),
        Duration::from_secs(30),
    ] {
        let budget = in_domain_identity_window_for(remaining);
        assert!(
            budget <= remaining,
            "子预算不得超出剩余: {budget:?} > {remaining:?}"
        );
        assert!(
            budget <= Duration::from_millis(1200),
            "子预算不得超过上��: {budget:?}"
        );
        assert!(
            remaining.saturating_sub(budget) >= remaining / 3,
            "receipt/续跑许可/帧复核/写入至少要留 1/3: 剩余 {remaining:?} 子预算 {budget:?}"
        );
    }
}

/// 回归(Task 6T):一次**超过旧 400ms 窗口**的身份观察,能在**共享预算**内
/// 完成(两次复核合计仍在共享预算内)→ 写入必须放行。
///
/// 旧实现:两次复核各自 remaining/2(上界 400ms)→ 单次观察 500ms 直接越窗
/// → 零写入(系统性拒绝)。
#[test]
fn a_slow_observation_completes_inside_the_shared_identity_budget() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::atomic::Ordering;
    let (_app, mut session, written) = refresh_fixture(
        std::sync::Arc::new(super::RuntimeReadGate::default()),
        std::sync::Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    observe_runtime_screen(&mut session);
    // refresh + 域外两次复核不延迟;域内两次复核每次观察 500ms。
    install_delayed_identity_hook(&mut session, 3, Duration::from_millis(220));
    let permit = session.domain.acquire().unwrap();
    session.refresh().unwrap();
    let started = Instant::now();
    let result = session.write_key(RuntimeKey::Text("/model".into()));
    let elapsed = started.elapsed();
    drop(permit);
    assert!(
        result.is_ok(),
        "慢观察必须能在共享身份预算内完成: {result:?}"
    );
    assert_eq!(
        written.load(Ordering::SeqCst),
        "/model".len(),
        "必须真的写出去"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "写 deadline(2s)不得被延长: {elapsed:?}"
    );
}

/// 回归(Task 6T):第一次身份复核吃掉共享预算的大部分后,**第二次只能拿剩下
/// 的残额** —— 残额不够时第二次必须失败(零写入),而不是各自再吃一份
/// remaining/2。
///
/// 旧实现:第一次观察 900ms > 旧的 400ms 窗口 → 第一次就失败(步骤轨迹里
/// 只有一次身份复核)→ 与新语义(第二次因残额不足而失败)可区分。
#[test]
fn the_second_identity_check_only_gets_what_is_left_of_the_shared_budget() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::atomic::Ordering;
    let (_app, mut session, written) = refresh_fixture(
        std::sync::Arc::new(super::RuntimeReadGate::default()),
        std::sync::Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    observe_runtime_screen(&mut session);
    // 域内第一次观察 700ms(仍在共享预算 1.2s 内)→ 第二次只剩 500ms。
    install_delayed_identity_hook(&mut session, 3, Duration::from_millis(350));
    let permit = session.domain.acquire().unwrap();
    session.refresh().unwrap();
    let started = Instant::now();
    let result = session.write_key(RuntimeKey::Text("/model".into()));
    let elapsed = started.elapsed();
    drop(permit);
    assert!(
        result.is_err(),
        "共享预算残额不够时第二次必须失败: {result:?}"
    );
    assert!(
        error_is_retryable(&result),
        "预算耗尽是可重试的暂不可得,不得报实例已换: {result:?}"
    );
    assert_eq!(written.load(Ordering::SeqCst), 0, "预算耗尽必须零写入");
    let steps = session.write_gate_steps();
    assert_eq!(
        steps.iter().filter(|step| **step == "identity").count(),
        2,
        "第二次身份复核必须真的跑过(共享预算残额不够): {steps:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "写 deadline(2s)不得被延长: {elapsed:?}"
    );
}

/// 回归(独立复审 2026-11-17 / 台账 259):**2s 写窗口不得在写前身份复核
/// 之前就被固定**。
///
/// 旧实现:`deadline = operation_until(RUNTIME_WRITE_TIMEOUT)` 在两次
/// `check_instance_until` **之前**求值,两次复核各可吃到近 1s 的窗口 ——
/// 真正开始写时 2s 预算已被吃光,`write_until_guarded` 在**一个字节都
/// 没写**的情况下直接落 `WriteError::Timeout` → `poisoned` /
/// `config_write_started`(前端随后要求独立 Ctrl+C / 重连才能恢复)。
///
/// 顺序锁定走**真实写路径的 step 轨迹**(`write_gate_steps`,cfg(test)
/// 记录器,零正文固定短码),不再用 `include_str!` 源码文本下标 —— 格式化
/// 或改名会让旧 tripwire 失效(台账 259)。写仍须真实成功,且窗口起算
/// (`write_deadline`)必须晚于「身份复核 → 协调闸 → 身份复核」,早于域内
/// 的帧读 / 身份 / 末检。
#[test]
fn write_window_starts_after_identity_rechecks() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::atomic::Ordering;
    let (_app, mut session, written) = refresh_fixture(
        std::sync::Arc::new(super::RuntimeReadGate::default()),
        std::sync::Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    observe_runtime_screen(&mut session);
    let permit = session.domain.acquire().unwrap();
    session.refresh().unwrap();
    let result = session.write_key(RuntimeKey::Text("/model".into()));
    drop(permit);
    assert!(result.is_ok(), "写必须真实成功: {result:?}");
    assert_eq!(
        written.load(Ordering::SeqCst),
        "/model".len(),
        "必须真的写出去"
    );
    let steps = session.write_gate_steps();
    let index = |code: &str| steps.iter().position(|step| *step == code);
    let first_identity = index("identity_recheck").expect("第一次写前身份复核必须在轨迹里");
    let coordination = index("coordination").expect("协调闸必须在轨迹里");
    let second_identity = steps
        .iter()
        .rposition(|step| *step == "identity_recheck")
        .expect("第二次写前身份复核必须在轨迹里");
    let deadline_at = index("write_deadline").expect("写窗口起算必须在轨迹里");
    assert!(
        first_identity < coordination,
        "第一次身份复核必须早于协调闸: {steps:?}"
    );
    assert!(
        coordination < second_identity,
        "协调闸必须早于第二次身份复核: {steps:?}"
    );
    assert!(
        second_identity < deadline_at,
        "写窗口必须在两次身份复核与协调闸之后才起算: {steps:?}"
    );
    // 窗口起算之后才进入写域(帧读 / 域内身份 / 末检)。
    let first_in_domain = index("identity").expect("域内步骤必须在轨迹里");
    assert!(
        deadline_at < first_in_domain,
        "写窗口起算必须早于域内帧读 / 末检: {steps:?}"
    );
}

// ─── Task 6J fix round 2:瞬态 TUI 重画的有界重读重试 ────────────────────
// controller run a6f71233f78c 的根因:claude 的 TUI 在交互后延迟弹出
// tip / warmup 通知(现场 46 字节重画),恰好落在写闸「preflight →
// 末检」的 DB / 身份窗口里 —— 旧实现把这道**零字节拒写**直接升级成
// 字段 verify_failed(native outcome=failed)。修复:write_key 只对
// **瞬态重画短码**有界重试(1 + 2),每一轮在新鲜帧上重跑完整写闸。

/// 瞬态写闸短码闭集:只有「TUI 又画了一帧」(fingerprint / screen /
/// styled)、「帧锁瞬时争用 / 帧句柄瞬时不可得」(`frame_unavailable`)
/// 与「writer store 锁瞬时争用、这一刻判不出 writer 身份」
/// (`writer_store_contended`,Task 6R)可重读重试;身份 / 协调 / 授权 /
/// 预算 / 写域 / 输入代际 / 网格更换(PTY 换代)/ resize / **确证的
/// `writer_mismatch`** 等一律 fail-closed 不重试。frame_unavailable
/// 里「pane 真没了」的分支由重试轮之间的帧重读变成确定性错误传播
/// (重读自带身份复核),不会把消失重试成成功;writer_store_contended
/// 重试轮由域内身份复核 + 同一 ptr 比较重新裁决,真实换代仍被拦截。
#[test]
fn transient_repaint_gate_codes_are_retryable_only() {
    for code in [
        "fingerprint_changed",
        "screen_changed_since_read",
        "styled_frame_changed",
        // Task 6P fix round 2(controller run 84f3bc85db0a 实证):全矩阵
        // 负载下 watcher 帧快照持有 grid 锁,逐键写闸的一次性 try_lock
        // 撞锁 → frame_unavailable → 正确但过于脆弱的零字节拒写。锁
        // 争用是瞬态资源竞争(与重画同类):重读一帧(阻塞取锁)后重跑
        // 完整写闸即可,比较语义一个没放宽。
        "frame_unavailable",
        // Task 6R(controller run 205aeb32e8b9 实证):writer store 全局锁
        // 被瞬时占用 → 末检「判不出」≠「已更换」。重试轮重跑完整写闸后
        // 由同一 ptr 比较裁决;确证不同仍落 writer_mismatch 终局。
        "writer_store_contended",
        // 2026-11-17 run b7d8dd2ba305:协调写闸的**明确 preflight 零写**
        // 拒绝(`source_not_ready`)—— 回执 / 安全观察尚未就绪,重读一帧
        // 后在同一期限内重跑完整写闸即可。
        "source_not_ready",
    ] {
        assert!(
            super::is_transient_repaint_gate(Some(code)),
            "{code} 必须可重试"
        );
    }
    for code in [
        None,
        Some("identity_changed"),
        Some("instance_changed"),
        Some("coordination_gate_denied"),
        Some("permission_gate_denied"),
        Some("grid_replaced"),
        Some("resize_changed"),
        Some("writer_mismatch"),
        Some("poisoned"),
        Some("deadline_exceeded"),
        Some("receipt_not_current"),
        Some("continuation_not_current"),
        // 非零写 / 未知结局的短码绝不能借瞬态重试重发。
        Some("write_timeout"),
        Some("write_stale"),
        Some("write_failed"),
        Some("pty_gone"),
        // 持久不匹配(实例 / 代号 / cwd / pane)绝不复用瞬态重试。
        Some("source_mismatch"),
    ] {
        assert!(!super::is_transient_repaint_gate(code), "{code:?} 不得重试");
    }
}

/// 写尝试结局的分类:只有写闸自己的固定码算「零字节拒写」;
/// Timeout / Stale / 实际 IO 失败(其它 `Failed`)一律不算。
#[test]
fn zero_byte_gate_rejection_excludes_timeout_stale_and_io() {
    use kaya_core::pty::pane_writer::WriteError;
    assert!(super::zero_byte_gate_rejection(&Err(WriteError::Failed(
        super::RUNTIME_ERR_VERIFY_FAILED.to_string()
    ))));
    assert!(super::zero_byte_gate_rejection(&Err(WriteError::Failed(
        format!("{}identity_busy", super::RUNTIME_SESSION_ERR_UNAVAILABLE)
    ))));
    assert!(!super::zero_byte_gate_rejection(&Err(WriteError::Timeout)));
    assert!(!super::zero_byte_gate_rejection(&Err(WriteError::Stale)));
    assert!(!super::zero_byte_gate_rejection(&Err(WriteError::Failed(
        "write failed: io".into()
    ))));
    assert!(!super::zero_byte_gate_rejection(&Err(WriteError::Failed(
        super::RUNTIME_ERR_INSTANCE_CHANGED.to_string()
    ))));
}

/// 回归(run b7d8dd2ba305 的语义):协调写闸的 preflight 零写拒绝
/// (`source_not_ready`)必须在**同一写尝试**里有界恢复 —— 重读一帧后
/// 在完整写闸上重跑,按键恰好落地一次;不是 Driver 层重发。
#[test]
fn write_key_recovers_from_zero_write_source_not_ready() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::atomic::Ordering;
    let (_app, mut session, written) = refresh_fixture(
        std::sync::Arc::new(super::RuntimeReadGate::default()),
        std::sync::Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    let permit = session.domain.acquire().unwrap();
    session.refresh().unwrap();
    observe_runtime_screen(&mut session);
    session.forced_write_gate_once = Some("source_not_ready");
    let result = session.write_key(RuntimeKey::Text("/model".into()));
    drop(permit);
    assert!(
        result.is_ok(),
        "preflight 零写拒绝必须有界恢复,不得冤杀合法按键: {result:?}"
    );
    assert_eq!(
        written.load(Ordering::SeqCst),
        "/model".len(),
        "重试后按键恰好落地一次(第一轮是零字节)"
    );
}

/// 反面闸:即使末轮短码看起来是瞬态的(`source_not_ready`),真实的
/// `WriteError::Timeout` / 实际 IO 失败也**绝不重试**(重试会真的写出)。
#[test]
fn write_key_never_retries_timeout_or_io_failure_even_with_a_transient_reason() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::atomic::Ordering;
    for forced in ["write_timeout", "write_failed"] {
        let (_app, mut session, written) = refresh_fixture(
            std::sync::Arc::new(super::RuntimeReadGate::default()),
            std::sync::Arc::new(|pid| InstanceIdentity {
                pid,
                started_at: 100,
            }),
            Instant::now() + Duration::from_secs(10),
        );
        let permit = session.domain.acquire().unwrap();
        session.refresh().unwrap();
        observe_runtime_screen(&mut session);
        session.forced_write_gate_once = Some(forced);
        let result = session.write_key(RuntimeKey::Text("/model".into()));
        drop(permit);
        assert!(result.is_err(), "{forced} 必须失败: {result:?}");
        assert_eq!(
            written.load(Ordering::SeqCst),
            0,
            "{forced} 绝不重试(若被重试,第二轮会真的写出)"
        );
    }
}

/// 回归(PR #197):首轮瞬态零写拒绝留下的 retry_safe / reason 不得让第二轮
/// 早退继续进入第三轮。每轮都必须只按本轮的明确零写证据裁决。
#[test]
fn write_key_does_not_reuse_transient_retry_state_after_an_early_return() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::atomic::Ordering;
    let (_app, mut session, written) = refresh_fixture(
        std::sync::Arc::new(super::RuntimeReadGate::default()),
        std::sync::Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    let permit = session.domain.acquire().unwrap();
    session.refresh().unwrap();
    observe_runtime_screen(&mut session);
    session.forced_write_gate_once = Some("source_not_ready");
    session
        .write_key_once(RuntimeKey::Text("x".into()))
        .expect_err("首轮是测试注入的瞬态零写拒绝");
    assert!(session.last_write_retry_safe);

    let before = crate::verify_trace::write_gate_calls();
    session.poisoned = true;
    let result = session.write_key(RuntimeKey::Text("x".into()));
    drop(permit);

    assert!(result.is_err());
    assert_eq!(written.load(Ordering::SeqCst), 0, "所有轮次都必须零写入");
    assert_eq!(
        session.last_write_gate_reason(),
        None,
        "早退轮不得残留首轮的瞬态原因"
    );
    assert_eq!(
        crate::verify_trace::write_gate_calls() - before,
        1,
        "第二轮早退必须立即返回,不得凭首轮状态进入第三轮"
    );
}

/// 回归(run a6f71233f78c 帧形态):TUI 在「读帧 → 写键」之间自发重画
/// 一帧 → 第一尝试的 preflight 按旧帧比对**零字节**拒写;有界重读重试
/// 把 expected 帧刷新到重画后的当前帧,按键在**新鲜帧**上重跑完整写闸
/// 后恰好落地一次。
#[test]
fn write_key_recovers_from_transient_repaint_with_fresh_frame() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::atomic::Ordering;
    let (_app, mut session, written) = refresh_fixture(
        std::sync::Arc::new(super::RuntimeReadGate::default()),
        std::sync::Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    let permit = session.domain.acquire().unwrap();
    session.refresh().unwrap();
    observe_runtime_screen(&mut session);
    // TUI 自发重画一帧(正文多了 "/model"):expected 帧(IDLE)已旧。
    kaya_core::pty::history::get_history_entry(&session.history, "fixture")
        .unwrap()
        .lock()
        .unwrap()
        .feed("result\r\n❯ /model\r\nfooter\x1b[3;3H".as_bytes());
    let result = session.write_key(RuntimeKey::Text("/model".into()));
    drop(permit);
    assert!(
        result.is_ok(),
        "瞬态重画必须有界恢复,不得把合法按键升级成字段失败: {result:?}"
    );
    assert_eq!(
        written.load(Ordering::SeqCst),
        "/model".len(),
        "重试后按键恰好落地一次(第一轮的拒写是零字节)"
    );
}

/// 重试的**有界**纪律:TUI 持续重画(身份钩子在**每次尝试的写前身份
/// 复核**里喂一帧新画面 → 每个 preflight 都看到「屏幕又变了」)时,
/// 初始 1 次 + 2 次重试全部**零字节**拒写后必须收敛成失败 —— 绝不
/// 无限重试,也不放宽任何一道闸。
#[test]
fn write_key_retry_bound_exhausts_on_persistent_repaint() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::atomic::Ordering;
    let (_app, mut session, written) = refresh_fixture(
        std::sync::Arc::new(super::RuntimeReadGate::default()),
        std::sync::Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    let permit = session.domain.acquire().unwrap();
    session.refresh().unwrap();
    observe_runtime_screen(&mut session);
    // 换成「每次身份采样喂一帧新画面」的钩子:每个尝试的写前身份复核
    // (preflight 之前,同线程)都会让屏幕再变一次 → 每个 preflight 的
    // 「屏幕 == expected 帧」都失败。重读(refresh)不采样身份,所以
    // expected 帧总是落后于当前帧 —— 确定性持续重画。
    let entry = kaya_core::pty::history::get_history_entry(&session.history, "fixture").unwrap();
    let feeds = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hook_entry = entry.clone();
    let hook_feeds = feeds.clone();
    let mut hooks = session.read_hooks.clone().unwrap();
    hooks.identity = std::sync::Arc::new(move |pid| {
        let n = hook_feeds.fetch_add(1, Ordering::SeqCst);
        hook_entry
            .lock()
            .unwrap()
            .feed(format!("result\r\n❯ repaint-{n}\r\nfooter\x1b[3;3H").as_bytes());
        InstanceIdentity {
            pid,
            started_at: 100,
        }
    });
    session.read_hooks = Some(hooks);
    let result = session.write_key(RuntimeKey::Text("x".into()));
    drop(permit);
    assert!(
        result.is_err(),
        "持续重画必须在有界重试耗尽后失败: {result:?}"
    );
    assert_eq!(
        written.load(Ordering::SeqCst),
        0,
        "持续重画下每一轮(含重试)都必须零字节"
    );
    // 初始 1 + 2 次重试 = 3 次尝试:每轮的 head 至少采样身份两次(两个
    // check_instance_until)→ ≥6 次喂帧;1 次尝试只有 ≥2。据此断言
    // 重试确实发生了且有界(槽按轮重置,末轮的拒写短码恰一次补记)。
    assert!(
        feeds.load(Ordering::SeqCst) >= 5,
        "至少 3 次尝试(每轮 head 两次身份采样喂帧): {}",
        feeds.load(Ordering::SeqCst)
    );
    assert_eq!(
        session.write_gate_diagnostics_emitted(),
        1,
        "槽按轮重置:末轮的域内拒写恰一次补记"
    );
}

/// 错误是否属于「暂不可得」(可重试)形态。
fn error_is_retryable(result: &Result<(), String>) -> bool {
    result.as_ref().err().is_some_and(|error| {
        error.starts_with(crate::agent_runtime::RUNTIME_SESSION_ERR_UNAVAILABLE)
    })
}

// ─── Task 6R:writer store 锁瞬时争用 ≠ writer 已换 ─────────────────────
//
// controller run 205aeb32e8b9 的根因:kimi-thinking 的写尝试里,域内
// 身份双复核全部通过、窗口内零 session create/close、PTY 输出延续
// (writer 真实未换),唯独末检 `matches_current_writer` 的全局 store
// 一次性 try_lock 在全矩阵负载下撞锁 → 旧实现把「判不出」直接判成
// `writer_mismatch`(终局)→ 字段 verify_failed → 清理 Escape 没能
// 关掉 `/effort` 菜单(21:20:47 现场帧仍为 `> /effort`)→ kimi 恒定
// 非 idle → kimi-permission 等待超时。修复与 frame_unavailable 同型:
// 三态判定区分「确实不同」(writer_mismatch,终局不改判)与「锁瞬时
// 争用」(writer_store_contended,有界重读重试,重试轮由域内身份复核 +
// 同一 ptr 比较重新裁决)。

/// 回归(run 205aeb32e8b9 撞锁形态):末检 writer 判定的第一次采样撞上
/// store 锁瞬时争用(`Contended`)→ 第一轮零字节拒写,有界重读重试在
/// 完整写闸重跑后由同一 ptr 比较放行 → 按键恰好落地一次。
#[test]
fn write_key_recovers_from_writer_store_lock_contention() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::atomic::Ordering;
    let (_app, mut session, written) = refresh_fixture(
        std::sync::Arc::new(super::RuntimeReadGate::default()),
        std::sync::Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    let permit = session.domain.acquire().unwrap();
    session.refresh().unwrap();
    observe_runtime_screen(&mut session);
    // 第一次末检采样「撞锁」(Contended),其后回落到生产判定 —— writer
    // 与 domain 都是 fixture 原装的,真实比较必然 Current。
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    session.writer_check_hook = Some({
        let calls = calls.clone();
        std::sync::Arc::new(
            move |writers: &kaya_core::pty::TerminalWriterStore,
                  pane: &str,
                  domain: &std::sync::Arc<kaya_core::pty::PaneWriteDomain>,
                  writer: &kaya_core::pty::session::SharedWriter|
                  -> kaya_core::pty::CurrentWriterState {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    kaya_core::pty::CurrentWriterState::Contended
                } else {
                    writers.current_writer_state(pane, domain, writer)
                }
            },
        )
    });
    let result = session.write_key(RuntimeKey::Text("/model".into()));
    drop(permit);
    assert!(
        result.is_ok(),
        "锁瞬时争用是「这一刻判不出」,必须有界恢复,不得冤杀合法按键: {result:?}"
    );
    assert_eq!(
        written.load(Ordering::SeqCst),
        "/model".len(),
        "重试后按键恰好落地一次(第一轮的拒写是零字节)"
    );
    assert!(
        calls.load(Ordering::SeqCst) >= 2,
        "锁争用必须触发至少一轮重读重试(第一次 Contended,其后放行): {}",
        calls.load(Ordering::SeqCst)
    );
}

/// 反面闸(不得借 6R 放宽):ptr 比较**确证** writer 已换(Different)
/// → `writer_mismatch` 依旧终局:不重试(writer store 判定只被调用一次)、
/// 零字节、末轮短码仍是 `writer_mismatch`。真实换代 fail-closed 绝不改判。
#[test]
fn confirmed_writer_replacement_stays_terminal_and_not_retried() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::atomic::Ordering;
    let (_app, mut session, written) = refresh_fixture(
        std::sync::Arc::new(super::RuntimeReadGate::default()),
        std::sync::Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    let permit = session.domain.acquire().unwrap();
    session.refresh().unwrap();
    observe_runtime_screen(&mut session);
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    session.writer_check_hook = Some({
        let calls = calls.clone();
        std::sync::Arc::new(
            move |_writers: &kaya_core::pty::TerminalWriterStore,
                  _pane: &str,
                  _domain: &std::sync::Arc<kaya_core::pty::PaneWriteDomain>,
                  _writer: &kaya_core::pty::session::SharedWriter|
                  -> kaya_core::pty::CurrentWriterState {
                calls.fetch_add(1, Ordering::SeqCst);
                kaya_core::pty::CurrentWriterState::Different
            },
        )
    });
    let result = session.write_key(RuntimeKey::Text("/model".into()));
    drop(permit);
    assert!(result.is_err(), "确证 writer 已换必须终局失败: {result:?}");
    assert_eq!(written.load(Ordering::SeqCst), 0, "终局拒写必须零字节");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "writer_mismatch 不得重试:store 判定只应被调用一次"
    );
    assert_eq!(
        session.last_write_gate_reason,
        Some("writer_mismatch"),
        "确证不同的末轮短码必须是 writer_mismatch(不得被 contended 覆盖)"
    );
}

/// 反面闸(6R 有界性):writer store 锁**持续**争用(每次末检采样都
/// Contended)→ 初始 1 次 + 2 次重试全部零字节拒写后必须收敛成失败,
/// 绝不无限重试、也不放宽任何一道闸。
#[test]
fn writer_store_contention_retry_bound_exhausts() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::atomic::Ordering;
    let (_app, mut session, written) = refresh_fixture(
        std::sync::Arc::new(super::RuntimeReadGate::default()),
        std::sync::Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    let permit = session.domain.acquire().unwrap();
    session.refresh().unwrap();
    observe_runtime_screen(&mut session);
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    session.writer_check_hook = Some({
        let calls = calls.clone();
        std::sync::Arc::new(
            move |_writers: &kaya_core::pty::TerminalWriterStore,
                  _pane: &str,
                  _domain: &std::sync::Arc<kaya_core::pty::PaneWriteDomain>,
                  _writer: &kaya_core::pty::session::SharedWriter|
                  -> kaya_core::pty::CurrentWriterState {
                calls.fetch_add(1, Ordering::SeqCst);
                kaya_core::pty::CurrentWriterState::Contended
            },
        )
    });
    let result = session.write_key(RuntimeKey::Text("/model".into()));
    drop(permit);
    assert!(
        result.is_err(),
        "持续锁争用必须在有界重试耗尽后失败: {result:?}"
    );
    assert_eq!(
        written.load(Ordering::SeqCst),
        0,
        "持续锁争用下每一轮(含重试)都必须零字节"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "初始 1 次 + 2 次重试 = 3 次末检采样,有界不无限: {}",
        calls.load(Ordering::SeqCst)
    );
    assert_eq!(
        session.last_write_gate_reason,
        Some("writer_store_contended"),
        "耗尽后的末轮短码必须是 writer_store_contended"
    );
}

/// 回归(M1):写入闸的诊断**不得**在 pane writer 锁(in-flight 点)内落盘。///
/// 诊断是同步文件写(`app_log::io::append_line_blocking`);在写域里做这件
/// 事会把写域的临界区拖长(别的 pane 的输入在排队)。落盘必须发生在
/// **写尝试之后** —— 短码一个不丢、顺序不乱、feature-off 零行为。
#[tokio::test]
async fn write_gate_diagnostics_are_not_written_inside_the_pane_writer_lock() {
    use crate::agent_runtime::RuntimeSession;
    use kaya_core::coordination::{engine::CoordinationEngine, model::SchedulingAuthority};
    use kaya_core::pty::interaction_watch::InteractionWatcher;
    use std::sync::{atomic::Ordering, Arc};
    const IDLE: &str = "result\n❯ \nfooter";
    const BODY: &str = "result\n❯ /model\nfooter";
    // TUI 在取帧之后又画了一帧 → 写入闸在**域内**拒绝(域内短码)。
    const MENU: &str = "result\n❯ /model\n│   → model            Switch LLM model";
    let directory = tempfile::tempdir().unwrap();
    let (engine, actor) =
        CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into()).unwrap();
    let (_app, mut session, written) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    observe_runtime_screen(&mut session);
    state_registry::seed(
        &session.state_registry,
        "fixture",
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        vec![],
        None,
    );
    state_registry::reconcile_observed_instance(
        &session.state_registry,
        "fixture",
        "claude-code",
        Some("4242:100"),
    );
    let registry = session.state_registry.clone();
    let history = session.history.clone();
    let domain = session.domain.clone();
    let permit = domain.acquire().unwrap();
    let runtime = tokio::runtime::Handle::current();
    let gate_engine = engine.clone();
    let task = tokio::task::spawn_blocking(move || {
        let mut watcher = InteractionWatcher::new(&session.catalog).0;
        for _ in 0..10 {
            poll_runtime_frame(&registry, &history, &mut watcher, IDLE);
        }
        session.refresh().unwrap();
        session
            .prepare_coordination(
                gate_engine,
                SchedulingAuthority::Legacy,
                0,
                "a".repeat(64),
                vec!["model".into()],
                runtime,
            )
            .unwrap();
        session.declare_native_picker(&["Select model"], &["Esc to cancel"]);
        session.set_native_picker(true);
        observe_runtime_screen(&mut session);
        session
            .write_key(RuntimeKey::Text("/model".into()))
            .unwrap();
        poll_runtime_frame(&registry, &history, &mut watcher, BODY);
        observe_runtime_screen(&mut session);
        // TUI 又画了一帧 —— 原帧已经不是当前帧(域内拒绝)。
        poll_runtime_frame(&registry, &history, &mut watcher, MENU);
        let before = written.load(Ordering::SeqCst);
        let result = session.write_key(RuntimeKey::Enter);
        let after = written.load(Ordering::SeqCst);
        let reason = session.last_write_gate_reason();
        let in_domain = session.write_gate_logs_in_domain();
        let emitted = session.write_gate_diagnostics_emitted();
        drop(session);
        drop(permit);
        (result, before, after, reason, in_domain, emitted)
    });
    let (result, before, after, _reason, in_domain, _emitted) = task.await.unwrap();
    // 第一轮尝试被「原帧≠当前帧」在写域内**零字节**拒写;瞬态重画的
    // **有界重读重试**(Task 6J fix round 2)随后把 expected 帧刷新到
    // 重画后的当前帧,这枚 Enter 在**新鲜帧**上重跑完整写闸后落地 —
    // 恢复是预期行为,不是把失败改判成功(每轮被拒的尝试依旧零字节)。
    assert!(
        result.is_ok(),
        "第一拒写后必须瞬态恢复,不得把合法 Enter 升级成字段失败: {result:?}"
    );
    assert_eq!(
        after,
        before + 1,
        "Enter 恰好落地一次(第一轮的拒写是零字节)"
    );
    // 必须是**域内**拒写发生(否则本用例没触到写域,断言会空过);
    // 诊断纪律对每一轮尝试(含重试)都成立 —— 快照发生在每轮的
    // preflight 起点:若有人在域内违规落盘,上一轮的计数会漏进本轮
    // 快照(槽按轮重置,违规不会被重置掩盖)。
    assert_eq!(in_domain, 0, "写入闸诊断不得在 pane writer 锁内落盘");
    // 「拒写短码在写尝试之后补记」由有界重试用例断言
    // (write_key_retry_bound_exhausts_on_persistent_repaint:末轮拒写的
    // 恰一次补记);恢复路径下末轮成功,槽按轮重置后计数归零。
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_runtime_real_poll_picker_pending_allows_its_authorized_keys() {
    legacy_runtime_real_picker_pending(0).await;
}

#[tokio::test]
async fn legacy_runtime_real_poll_picker_pending_rejects_new_authority_epoch() {
    legacy_runtime_real_picker_pending(1).await;
}

#[tokio::test]
async fn legacy_runtime_real_poll_picker_pending_rejects_replaced_identity() {
    legacy_runtime_real_picker_pending(2).await;
}

/// arrival=3:picker 在提交前**整帧重画**(另一组模型行)→ 第一枚 Enter
/// 被写闸按「原帧≠当前帧」在写域内**零字节**拒写;瞬态重画的**有界重读
/// 重试**(Task 6J fix round 2)把 expected 帧刷新到重画后的当前帧,Enter
/// 在新鲜帧上重跑完整写闸后落地(result Ok、总字节与成功路径一致)——
/// 恢复是预期行为:每轮被拒的尝试依旧零字节,非瞬态短码(1/2)仍不重试。
#[tokio::test]
async fn legacy_runtime_real_picker_pending_recovers_changed_frame_after_refresh() {
    legacy_runtime_real_picker_pending(3).await;
}

#[tokio::test]
async fn legacy_runtime_old_epoch_cannot_resume_after_cutover_returns_to_legacy() {
    use crate::agent_runtime::RuntimeSession;
    use kaya_core::coordination::{engine::CoordinationEngine, model::SchedulingAuthority};
    let directory = tempfile::tempdir().unwrap();
    let (engine, actor) =
        CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into()).unwrap();
    let (_app, mut session, written) = refresh_fixture(
        std::sync::Arc::new(super::RuntimeReadGate::default()),
        std::sync::Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    state_registry::seed(
        &session.state_registry,
        "fixture",
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        vec![],
        None,
    );
    state_registry::reconcile_observed_instance(
        &session.state_registry,
        "fixture",
        "claude-code",
        Some("4242:100"),
    );
    let domain = session.domain.clone();
    let permit = domain.acquire().unwrap();
    let runtime = tokio::runtime::Handle::current();
    let gate_engine = engine.clone();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (continue_tx, continue_rx) = std::sync::mpsc::channel();
    let task = tokio::task::spawn_blocking(move || {
        session.refresh().unwrap();
        session
            .prepare_coordination(
                gate_engine,
                SchedulingAuthority::Legacy,
                0,
                "a".repeat(64),
                vec!["thinking".into()],
                runtime,
            )
            .unwrap();
        observe_runtime_screen(&mut session);
        session.write_key(RuntimeKey::Char('x')).unwrap();
        let _ = ready_tx.send(());
        continue_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        observe_runtime_screen(&mut session);
        assert!(session.write_key(RuntimeKey::Enter).is_err());
        drop(session);
        drop(permit);
    });
    ready_rx.await.unwrap();
    engine
        .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
        .await
        .unwrap();
    engine.cutover_abort(1).await.unwrap();
    continue_tx.send(()).unwrap();
    task.await.unwrap();
    assert_eq!(written.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(engine.execution().held_claims().await.unwrap().is_empty());
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn coordination_native_picker_busy_keeps_only_its_live_owned_input_phase() {
    use crate::agent_runtime::RuntimeSession;
    use kaya_core::coordination::{
        engine::CoordinationEngine, execution::ClaimExecutionState, model::SchedulingAuthority,
    };
    use kaya_core::pty::status_sink::{AgentStatusSink, TuiInteractionPayload};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    fn observe(
        registry: &state_registry::AgentStateRegistry,
        history: &kaya_core::pty::history::TerminalHistoryStore,
        kind: &'static str,
    ) {
        let captured_at = Instant::now();
        let (_, raw, _, resize) =
            crate::coordination_tauri::read_owned_phase_screen(history, "fixture").unwrap();
        state_registry::record_observation_frame(
            registry,
            "fixture",
            "claude-code",
            Some("4242:100"),
            Some(captured_at),
            Some(raw.observation_fingerprint(resize)),
        );
        state_registry::RegistrySink::new(registry.clone()).emit(&TuiInteractionPayload {
            kind,
            tab_id: "fixture".into(),
            agent_id: "claude-code".into(),
            excerpt: String::new(),
            options: vec![],
            status: None,
        });
    }
    for (before_first, keep_phase, real_busy, allowed) in [
        (false, true, 0, true),
        (true, true, 0, false),
        (false, false, 0, false),
        (false, true, 1, false),
        (false, true, 2, false),
        (false, true, 3, false),
        (false, true, 4, false),
        (false, true, 5, false),
        (false, true, 6, false),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        engine
            .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        engine.cutover_complete(1).await.unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        engine
            .enroll_project(
                project.clone(),
                "claude-code",
                project.revision,
                None,
                false,
                vec![],
            )
            .await
            .unwrap();
        let (_app, mut session, written) = refresh_fixture(
            Arc::new(super::RuntimeReadGate::default()),
            Arc::new(|pid| InstanceIdentity {
                pid,
                started_at: 100,
            }),
            Instant::now() + Duration::from_secs(10),
        );
        session
            .catalog
            .agents
            .iter_mut()
            .find(|agent| agent.id == "claude-code")
            .unwrap()
            .busy_patterns
            .push("INDEPENDENT_WORK".into());
        let mut history =
            kaya_core::pty::history::TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        history.feed("result\r\n❯ \r\nfooter".as_bytes());
        session
            .history
            .lock()
            .unwrap()
            .insert("fixture".into(), Arc::new(std::sync::Mutex::new(history)));
        state_registry::seed(
            &session.state_registry,
            "fixture",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        state_registry::reconcile_observed_instance(
            &session.state_registry,
            "fixture",
            "claude-code",
            Some("4242:100"),
        );
        state_registry::update_registry_cwd(
            &session.state_registry,
            "fixture",
            root.to_str().unwrap(),
        );
        let domain = session.domain.clone();
        let permit = domain.acquire().unwrap();
        let runtime = tokio::runtime::Handle::current();
        let gate_engine = engine.clone();
        let lease = tokio::task::spawn_blocking(move || {
            session.refresh().unwrap();
            session.prepare_coordination(gate_engine.clone(),SchedulingAuthority::Coordination,1,"a".repeat(64),vec!["thinking".into()],runtime.clone()).unwrap();
            let lease = session.coordination.as_ref().unwrap().lease.clone().unwrap();
            session.declare_native_picker(&["Select model"], &["Esc to cancel"]);
            session.set_native_picker(true);
            if before_first { observe(&session.state_registry, &session.history, "busy"); }
            observe_runtime_screen(&mut session);
            let first = session.write_key(RuntimeKey::Char('x'));
            if before_first {
                assert!(first.is_err()); assert_eq!(written.load(Ordering::SeqCst),0);
            } else {
                first.unwrap();
                if !keep_phase { session.coordination.as_mut().unwrap()._owned_phase.take(); }
                let entry = kaya_core::pty::history::get_history_entry(&session.history,"fixture").unwrap();
                entry.lock().unwrap().feed(match real_busy { 1 | 6 => b"\x1b[2J\x1b[HINDEPENDENT_WORK".as_slice(), 2 => b"\x1b[2J\x1b[Hunrelated task output without a busy indicator".as_slice(), 3 => b"\x1b[2J\x1b[HSelect model\r\nunrelated output".as_slice(),
                    4 => b"\x1b[2J\x1b[HSelect model\r\nunrelated output\r\nEsc to cancel".as_slice(),
                    5 => "\x1b[2J\x1b[HSelect model optimization is running\r\n❯ Sonnet\r\nEsc to cancel".as_bytes(),
                    _ => "\x1b[2J\x1b[HSelect model\r\n❯ Sonnet ✔\r\nEsc to cancel".as_bytes() });
                observe(&session.state_registry, &session.history, "waiting");
                if real_busy == 6 {
                    // 真Busy原帧已进入history，恢复合法picker不能替旧原帧补发自身输入证明。
                    entry.lock().unwrap().feed("\x1b[2J\x1b[HSelect model\r\n❯ Sonnet ✔\r\nEsc to cancel".as_bytes());
                    observe(&session.state_registry, &session.history, "idle");
                }
                runtime.block_on(gate_engine.sync_observed_registry(&session.state_registry)).unwrap();
                observe_runtime_screen(&mut session);
                assert_eq!(session.write_key(RuntimeKey::Enter).is_ok(),allowed);
                assert_eq!(written.load(Ordering::SeqCst),if allowed {2} else {1});
            }
            let claim = runtime.block_on(gate_engine.execution().claim(lease.effect.claim_id.as_deref().unwrap())).unwrap().unwrap();
            assert_eq!(claim.execution_state,if allowed {ClaimExecutionState::Reserved} else {ClaimExecutionState::Unknown});
            drop(session); drop(permit); lease
        }).await.unwrap();
        assert!(engine
            .execution()
            .claim(lease.effect.claim_id.as_deref().unwrap())
            .await
            .unwrap()
            .unwrap()
            .is_held());
        actor.shutdown().await.unwrap();
    }
}

// 使用真实poll产生的边沿，不为持续Busy/Waiting补造UI事件。
fn poll_runtime_frame(
    registry: &AgentStateRegistry,
    history: &kaya_core::pty::history::TerminalHistoryStore,
    watcher: &mut kaya_core::pty::interaction_watch::InteractionWatcher,
    screen: &str,
) -> Vec<kaya_core::pty::interaction_watch::InteractionEvent> {
    poll_runtime_frame_with_projects(registry, history, watcher, screen, None)
}

// coordination生产watcher与原生关闭核验共用同一ProjectRegistry采样scope。
fn poll_runtime_frame_with_projects(
    registry: &AgentStateRegistry,
    history: &kaya_core::pty::history::TerminalHistoryStore,
    watcher: &mut kaya_core::pty::interaction_watch::InteractionWatcher,
    screen: &str,
    projects: Option<&kaya_core::coordination::project::ProjectRegistry>,
) -> Vec<kaya_core::pty::interaction_watch::InteractionEvent> {
    use kaya_core::pty::interaction_watch::{InteractionEvent, TabObservation};
    use kaya_core::pty::status_sink::{AgentStatusSink, TuiInteractionPayload};
    let entry = kaya_core::pty::history::get_history_entry(history, "fixture").unwrap();
    let cursor = match screen {
        "result\n❯ \nfooter" => "\x1b[2;3H",
        "result\n❯ x\nfooter" => "\x1b[2;4H",
        _ => "",
    };
    entry
        .lock()
        .unwrap()
        .feed(format!("\x1b[2J\x1b[H{}{cursor}", screen.replace('\n', "\r\n")).as_bytes());
    let capture = match projects {
        Some(projects) => state_registry::begin_safety_observation_capture_with_projects(
            registry, "fixture", projects,
        ),
        None => state_registry::begin_safety_observation_capture(registry, "fixture"),
    };
    let (screen, raw, _, resize, captured_at) =
        crate::coordination_tauri::read_owned_phase_captured_screen(history, "fixture").unwrap();
    let observations = [TabObservation::from_frame(
        "fixture".into(),
        Some("claude-code".into()),
        // 2026-11-24 review 修复:合成帧必须带真实光标(上面 feed 已按
        // 屏幕形态定位光标)——Idle 事件/证明要求光标落在输入区,光标
        // (0,0) 的帧永远判 Unknown,真实 poll 边沿(Idle→Busy)出不来。
        kaya_core::pty::screen_frame::ScreenFrame::for_test_with_cursor(
            kaya_core::pty::interaction_watch::runtime_screen_tail(&screen, 15),
            resize,
            raw.cursor_row,
            raw.cursor_col,
        ),
        Some("4242:100".into()),
        None,
    )];
    let sink = state_registry::RegistrySink::new(registry.clone());
    let events = watcher.poll(&observations);
    capture.publish(
        &observations[0],
        Some(captured_at),
        Some(raw.observation_fingerprint(resize)),
        watcher,
    );
    if let Some(projects) = projects {
        let entry = state_registry::entry_snapshot(registry, "fixture").unwrap();
        let expected_scope = projects.capture_observed_scope(entry.cwd.as_deref());
        for sample in entry.cancellation_history.observations() {
            assert_eq!(
                sample.scope, expected_scope,
                "真实poll的公开历史须保留同源项目范围"
            );
        }
    }
    for event in &events {
        let (kind, tab_id, agent_id, excerpt, status) = match event {
            InteractionEvent::Waiting {
                tab_id,
                agent_id,
                excerpt,
            } => (
                "waiting",
                tab_id.clone(),
                agent_id.clone(),
                excerpt.clone(),
                None,
            ),
            InteractionEvent::Idle {
                tab_id,
                agent_id,
                excerpt,
            } => (
                "idle",
                tab_id.clone(),
                agent_id.clone(),
                excerpt.clone(),
                None,
            ),
            InteractionEvent::Busy {
                tab_id,
                agent_id,
                excerpt,
            } => (
                "busy",
                tab_id.clone(),
                agent_id.clone(),
                excerpt.clone(),
                None,
            ),
            InteractionEvent::Resolved { tab_id } => (
                "resolved",
                tab_id.clone(),
                String::new(),
                String::new(),
                None,
            ),
            InteractionEvent::AgentAppeared { tab_id, agent_id } => (
                "agent_appeared",
                tab_id.clone(),
                agent_id.clone(),
                String::new(),
                None,
            ),
            InteractionEvent::AgentExited { tab_id, agent_id } => (
                "agent_exited",
                tab_id.clone(),
                agent_id.clone(),
                String::new(),
                None,
            ),
            InteractionEvent::StatusUpdate {
                tab_id,
                agent_id,
                status,
            } => (
                "status_update",
                tab_id.clone(),
                agent_id.clone(),
                String::new(),
                Some(status.clone()),
            ),
        };
        let options = if kind == "waiting" {
            watcher.menu_options(&agent_id, &observations[0].frame)
        } else {
            vec![]
        };
        sink.emit(&TuiInteractionPayload {
            kind,
            tab_id,
            agent_id,
            excerpt,
            options,
            status,
        });
    }
    sink.on_polled_observations(&observations, watcher);
    state_registry::replace_runtime_idle_proofs(
        registry,
        observations
            .iter()
            .filter_map(|observation| {
                watcher
                    .runtime_idle_proof(observation)
                    .map(|proof| (observation.tab_id.clone(), proof))
            })
            .collect(),
    );
    events
}

async fn runtime_poll_preserves_each_original_frame(
    waiting: bool,
    independent: bool,
    late_close_poll: bool,
    unknown_after_resolution: bool,
) {
    use crate::agent_runtime::RuntimeSession;
    use kaya_core::coordination::{
        engine::CoordinationEngine, execution::ClaimExecutionState, model::SchedulingAuthority,
    };
    use kaya_core::pty::interaction_watch::{InteractionEvent, InteractionWatcher};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    const IDLE: &str = "result\n❯ \nfooter";
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let (engine, actor) =
        CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into()).unwrap();
    engine
        .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
        .await
        .unwrap();
    engine.cutover_complete(1).await.unwrap();
    let project = engine.ensure_project(&root).await.unwrap();
    engine
        .enroll_project(
            project.clone(),
            "claude-code",
            project.revision,
            None,
            false,
            vec![],
        )
        .await
        .unwrap();
    let (_app, mut session, written) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    session
        .catalog
        .agents
        .iter_mut()
        .find(|agent| agent.id == "claude-code")
        .unwrap()
        .busy_patterns
        .push("INDEPENDENT_WORK".into());
    let mut watcher = InteractionWatcher::new(&session.catalog).0;
    session.history.lock().unwrap().insert(
        "fixture".into(),
        Arc::new(std::sync::Mutex::new(
            kaya_core::pty::history::TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true))),
        )),
    );
    state_registry::seed(
        &session.state_registry,
        "fixture",
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        vec![],
        None,
    );
    state_registry::reconcile_observed_instance(
        &session.state_registry,
        "fixture",
        "claude-code",
        Some("4242:100"),
    );
    state_registry::update_registry_cwd(&session.state_registry, "fixture", root.to_str().unwrap());
    let domain = session.domain.clone();
    let permit = domain.acquire().unwrap();
    let runtime = tokio::runtime::Handle::current();
    let gate_engine = engine.clone();
    let expected_scope = engine.projects().capture_observed_scope(root.to_str());
    assert_eq!(
        expected_scope.project_id.as_deref(),
        Some(project.project_id.as_str())
    );
    assert!(expected_scope.canonical_root.is_some());
    let lease = tokio::task::spawn_blocking(move || {
        for _ in 0..10 { poll_runtime_frame_with_projects(&session.state_registry, &session.history, &mut watcher, IDLE, Some(gate_engine.projects())); }
        session.refresh().unwrap();
        session.prepare_coordination(gate_engine.clone(), SchedulingAuthority::Coordination, 1, "a".repeat(64), vec!["thinking".into()], runtime.clone()).unwrap();
        let lease = session.coordination.as_ref().unwrap().lease.clone().unwrap();
        session.declare_native_picker(&["Select model"], &["Esc to cancel"]);
        session.set_native_picker(true);
        observe_runtime_screen(&mut session);
        session.write_key(RuntimeKey::Char('x')).unwrap();
        let picker = if waiting { "Select model\n❯ Sonnet ✔\n↑/↓ to navigate · Enter to select · ←/→ to switch · Esc to cancel" } else { "Select model\n❯ Sonnet ✔\nEsc to cancel" };
        if unknown_after_resolution {
            // 本次输入的精确回显先走真实Idle→Busy，随后Waiting→Resolved
            // 就只发Resolved，不能依靠第二条Busy边沿掩盖未知原帧。
            let opening = poll_runtime_frame_with_projects(&session.state_registry, &session.history, &mut watcher, "result\n❯ x\nfooter", Some(gate_engine.projects()));
            assert!(opening.iter().any(|event| matches!(event, InteractionEvent::Busy { .. })));
            let (_, raw, _, _) = crate::coordination_tauri::read_owned_phase_screen(&session.history, "fixture").unwrap();
            assert!(session.native_input_evidence.lock().echo.as_ref().unwrap().matches(&raw));
            runtime.block_on(gate_engine.sync_observed_registry(&session.state_registry)).unwrap();
        }
        let own_events = poll_runtime_frame_with_projects(&session.state_registry, &session.history, &mut watcher, picker, Some(gate_engine.projects()));
        assert!(own_events.iter().any(|event| if waiting { matches!(event, InteractionEvent::Waiting { .. }) } else { matches!(event, InteractionEvent::Busy { .. }) }));
        assert_eq!(state_registry::entry_snapshot(&session.state_registry, "fixture").unwrap().cancellation_history.observations().last().map(|sample|sample.scope.clone()), Some(expected_scope.clone()), "真实poll历史必须保留采样时已核验项目范围");
        runtime.block_on(gate_engine.sync_observed_registry(&session.state_registry)).unwrap();
        let own = runtime.block_on(gate_engine.execution().claim(lease.effect.claim_id.as_deref().unwrap())).unwrap().unwrap();
        assert_eq!(own.execution_state, ClaimExecutionState::Reserved);
        assert!(state_registry::entry_snapshot(&session.state_registry, "fixture").unwrap().cancellation_history.observations().is_empty(), "自身picker首帧已正常消费");
        if independent {
            let foreign = if unknown_after_resolution { "unrelated output without a busy indicator".into() } else if waiting { format!("INDEPENDENT_WORK\n{picker}") } else { "INDEPENDENT_WORK\nseparate task is running".into() };
            let hidden = poll_runtime_frame_with_projects(&session.state_registry, &session.history, &mut watcher, &foreign, Some(gate_engine.projects()));
            assert!(!hidden.iter().any(|event| matches!(event, InteractionEvent::Waiting { .. } | InteractionEvent::Busy { .. })), "真实poll对同等待指纹/持续忙碌不重发边沿: {hidden:?}");
            poll_runtime_frame_with_projects(&session.state_registry, &session.history, &mut watcher, picker, Some(gate_engine.projects()));
        }
        runtime.block_on(gate_engine.sync_observed_registry(&session.state_registry)).unwrap();
        observe_runtime_screen(&mut session);
        let submitted = session.write_key(RuntimeKey::Enter);
        assert_eq!(submitted.is_ok(), !independent, "waiting={waiting}, independent={independent}: {submitted:?}");
        assert_eq!(written.load(Ordering::SeqCst), if independent { 1 } else { 2 }, "独立原帧之后不得再写Enter");
        if independent {
            let claim = runtime.block_on(gate_engine.execution().claim(lease.effect.claim_id.as_deref().unwrap())).unwrap().unwrap();
            assert_eq!(claim.execution_state, ClaimExecutionState::Unknown);
            assert!(claim.is_held());
        } else {
            // 正常控件关闭仍可收口，不能把关闭后空闲帧变成幽灵占用。
            if late_close_poll {
                kaya_core::pty::history::get_history_entry(&session.history, "fixture").unwrap().lock().unwrap().feed(format!("\x1b[2J\x1b[H{}\x1b[2;3H", IDLE.replace('\n', "\r\n")).as_bytes());
            } else {
                for _ in 0..10 { poll_runtime_frame_with_projects(&session.state_registry, &session.history, &mut watcher, IDLE, Some(gate_engine.projects())); }
            }
            session.confirm_native_picker_closed(IDLE);
            session.settle_coordination(true).unwrap();
            assert!(state_registry::entry_snapshot(&session.state_registry, "fixture").unwrap().cancellation_history.observations().is_empty(), "原生关闭核验必须在释放前消费其精确原帧历史");
            assert!(domain.dispatch_input_epoch().is_some(), "已核验关闭的picker应解除输入屏障");
            if late_close_poll {
                for _ in 0..10 { poll_runtime_frame_with_projects(&session.state_registry, &session.history, &mut watcher, IDLE, Some(gate_engine.projects())); }
            }
            assert!(state_registry::entry_snapshot(&session.state_registry, "fixture").unwrap().cancellation_history.observations().is_empty(), "同scope关闭帧的迟到poll不得生成额外Busy历史");
            // 原生专用关闭核验独立收口；Resolved留下的Running占位仍可拒后续Gate，
            // 但不能据此虚构另一个Observed执行占用。
            let synced = runtime.block_on(gate_engine.sync_observed_registry(&session.state_registry));
            assert!(matches!(synced, Ok(()) | Err(kaya_core::coordination::work_store::CoordinationError::UnknownInstance)), "{synced:?}");
        }
        drop(session);
        if independent { assert!(domain.dispatch_input_epoch().is_none(), "未知收口仍须隔离后续排队输入"); }
        drop(permit);
        lease
    }).await.unwrap();
    let claim = engine
        .execution()
        .claim(lease.effect.claim_id.as_deref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.is_held(), independent);
    assert_eq!(
        engine.execution().held_claims().await.unwrap().len(),
        usize::from(independent),
        "正常picker关闭不得留下额外Observed Claim"
    );
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn coordination_runtime_poll_same_waiting_fingerprint_keeps_independent_work_held() {
    runtime_poll_preserves_each_original_frame(true, false, false, false).await;
    runtime_poll_preserves_each_original_frame(true, true, false, false).await;
}

#[tokio::test]
async fn coordination_runtime_poll_continuous_busy_keeps_independent_work_held() {
    runtime_poll_preserves_each_original_frame(false, false, false, false).await;
    runtime_poll_preserves_each_original_frame(false, true, false, false).await;
}

#[tokio::test]
async fn coordination_runtime_close_before_first_idle_poll_leaves_no_observed_ghost() {
    runtime_poll_preserves_each_original_frame(false, false, true, false).await;
    runtime_poll_preserves_each_original_frame(true, false, true, false).await;
}

#[tokio::test]
async fn coordination_runtime_poll_waiting_resolution_unknown_output_stays_held() {
    runtime_poll_preserves_each_original_frame(true, true, false, true).await;
}

#[test]
fn kimi_native_top_hint_picker_frames_have_positive_input_phase_evidence() {
    let (model, effort) = crate::agent_runtime::kimi_picker_screens_for_input_phase();
    for (screen, title) in [
        (model, "Select a model"),
        (effort, "Select thinking effort"),
    ] {
        assert!(
            super::owned_native_picker_frame("kimi-code", &screen, None, &[title], &["Esc cancel"]),
            "{screen}"
        );
        if title == "Select a model" {
            let with_search = screen.replace("Select a model", "Select a model  (type to search)");
            assert!(super::owned_native_picker_frame(
                "kimi-code",
                &with_search,
                None,
                &[title],
                &["Esc cancel"]
            ));
        }
        let no_footer = screen
            .lines()
            .filter(|line| !line.contains("Esc cancel"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!super::owned_native_picker_frame(
            "kimi-code",
            &no_footer,
            None,
            &[title],
            &["Esc cancel"]
        ));
        let no_separator = screen
            .lines()
            .filter(|line| !line.trim().chars().all(|c| c == '─'))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!super::owned_native_picker_frame(
            "kimi-code",
            &no_separator,
            None,
            &[title],
            &["Esc cancel"]
        ));
        let unrelated = format!(
            "{title}\nEsc cancel\nunrelated task output\n{}",
            "─".repeat(40)
        );
        assert!(!super::owned_native_picker_frame(
            "kimi-code",
            &unrelated,
            None,
            &[title],
            &["Esc cancel"]
        ));
    }
}

fn native_opencode_picker_ansi() -> String {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../agent_runtime/fixtures/opencode_models_picker.json"
    ))
    .unwrap();
    let mut ansi = String::from("\x1b[0m\x1b[2J");
    // Paint recorded background cells first, then the recorded visible text.
    for span in fixture["spans"].as_array().unwrap() {
        let row = span[0].as_u64().unwrap();
        let start = span[1].as_u64().unwrap();
        let end = span[2].as_u64().unwrap();
        let bg = span[3].as_u64().unwrap();
        ansi.push_str(&format!(
            "\x1b[{};{}H\x1b[48;5;{bg}m{}",
            row + 1,
            start + 1,
            " ".repeat((end - start) as usize)
        ));
    }
    // Repaint text with the recorded background at each cell.
    for (row, line) in fixture["text"].as_str().unwrap().lines().enumerate() {
        for (col, ch) in line.chars().enumerate() {
            let bg = fixture["spans"].as_array().unwrap().iter().find(|span| {
                span[0].as_u64() == Some(row as u64)
                    && span[1].as_u64().unwrap() <= col as u64
                    && span[2].as_u64().unwrap() > col as u64
            });
            let color = bg.map_or("\x1b[49m".to_owned(), |span| {
                format!("\x1b[48;5;{}m", span[3].as_u64().unwrap())
            });
            ansi.push_str(&format!("\x1b[{};{}H{color}{ch}", row + 1, col + 1));
        }
    }
    ansi.push_str("\x1b[0m\x1b[1;1H");
    ansi
}

#[test]
fn native_picker_kimi_permission_retains_agent_specific_proof() {
    let frame = "Select permission mode\n❯ Always Ask\n  Ask When Needed\n  Never Ask\n↑↓ navigate · Enter select · Esc cancel";
    assert!(super::owned_native_picker_frame(
        "kimi-code",
        frame,
        None,
        &["Select permission mode"],
        &["Esc cancel"],
    ));
    assert!(!super::owned_native_picker_frame(
        "claude-code",
        frame,
        None,
        &["Select permission mode"],
        &["Esc cancel"],
    ));
}

#[test]
fn native_picker_codex_proof_requires_agent_numbered_focus_and_native_anchors() {
    let title = "Update Model Permissions";
    let footer = "enter select · esc back";
    let frame =
        format!("{title}\n› 1. Ask for approval (current)  Workspace\n  4. Read Only\n{footer}");
    let accepts = |agent, text: &str| {
        super::owned_native_picker_frame(agent, text, None, &[title], &[footer])
    };
    assert!(accepts("codex", &frame));
    for agent in ["claude-code", "kimi-code", "opencode", "unknown"] {
        assert!(!accepts(agent, &frame));
        assert!(!accepts(agent, &frame.replace('›', "❯")));
    }
    for invalid in [
        frame.replace(title, "Update Model Permissions is discussed here"),
        frame.replace(footer, "esc back"),
        frame.replace("› 1.", "›"),
        frame.replace("› 1.", "❯ 1."),
        frame.replace("Ask for approval", "Ask for approvals"),
        frame.replace("  4.", "› 4."),
        frame.replace("  4.", "  1."),
    ] {
        assert!(
            !accepts("codex", &invalid),
            "accepted invalid native picker"
        );
    }
}

#[test]
fn native_picker_opencode_proof_requires_same_frame_modal_structure() {
    use kaya_core::pty::screen::{ScreenBackground, ScreenGrid};
    let mut grid = ScreenGrid::new(50, 160);
    grid.feed(native_opencode_picker_ansi().as_bytes());
    let sample = grid.styled_snapshot();
    let accepts = |agent, sample: Option<&kaya_core::pty::screen::StyledRuntimeScreen>| {
        super::owned_native_picker_frame(agent, "", sample, &["Select model"], &["ctrl+f"])
    };
    assert!(accepts("opencode", Some(&sample)));
    assert!(!accepts("opencode", None));
    assert!(!accepts("codex", Some(&sample)));
    for mutation in 0..9 {
        let mut invalid = sample.clone();
        match mutation {
            0 => invalid.text = invalid.text.replace("Select model", "Select models"),
            1 => invalid.text = invalid.text.replace("Favorite ctrl+f", "Favorite ctrl+x"),
            2 => invalid.spans.retain(|span| span.row != 30),
            3 => {
                for span in &mut invalid.spans {
                    if span.background == ScreenBackground::Indexed(216) {
                        span.background = ScreenBackground::Indexed(233);
                    }
                }
            }
            4..=6 => {
                let row = [14, 16, 38][mutation - 4];
                for span in &mut invalid.spans {
                    if span.background == ScreenBackground::Indexed(216) {
                        span.row = row;
                    }
                }
            }
            7 => {
                let mut focus = *invalid
                    .spans
                    .iter()
                    .find(|span| span.background == ScreenBackground::Indexed(216))
                    .unwrap();
                focus.row = 36;
                invalid.spans.push(focus);
            }
            8 => {
                invalid.text = invalid
                    .text
                    .replace("● isolated mock (live-a)", "                        ")
            }
            _ => unreachable!(),
        }
        assert!(!accepts("opencode", Some(&invalid)), "mutation={mutation}");
    }
}

#[test]
fn native_picker_opencode_accepts_default_variant_follow_up() {
    use kaya_core::pty::screen::{ScreenBackground, ScreenGrid, ScreenStyleSpan};
    let mut grid = ScreenGrid::new(50, 160);
    grid.feed(native_opencode_picker_ansi().as_bytes());
    let mut sample = grid.styled_snapshot();
    let mut lines = vec![String::new(); 24];
    lines[14] = format!(
        "{:50}    Select variant                                   esc    ",
        ""
    );
    lines[16] = format!("{:50}    Search", "");
    lines[18] = format!("{:50}    Default", "");
    for (row, level) in [
        (19, "high"),
        (20, "low"),
        (21, "max"),
        (22, "medium"),
        (23, "xhigh"),
    ] {
        lines[row] = format!("{:50}    {level}", "");
    }
    sample.text = lines.join("\n");
    sample
        .spans
        .retain(|span| (14..=23).contains(&span.row) && span.row != 18);
    sample.spans.extend([
        ScreenStyleSpan {
            row: 18,
            start_col: 50,
            end_col: 51,
            background: ScreenBackground::Indexed(233),
        },
        ScreenStyleSpan {
            row: 18,
            start_col: 51,
            end_col: 109,
            background: ScreenBackground::Indexed(216),
        },
        ScreenStyleSpan {
            row: 18,
            start_col: 109,
            end_col: 110,
            background: ScreenBackground::Indexed(233),
        },
    ]);
    for (titles, footers) in [
        (vec!["Select variant"], vec![]),
        (vec!["Select model", "Select variant"], vec!["ctrl+f"]),
    ] {
        assert!(super::owned_native_picker_frame(
            "opencode",
            "",
            Some(&sample),
            &titles,
            &footers
        ));
    }
    assert!(!super::owned_native_picker_frame(
        "opencode",
        "",
        None,
        &["Select variant"],
        &[]
    ));
    let mut wrong_focus = sample.clone();
    wrong_focus.text = wrong_focus.text.replace("Default", "high");
    assert!(!super::owned_native_picker_frame(
        "opencode",
        "",
        Some(&wrong_focus),
        &["Select variant"],
        &[]
    ));
}

async fn native_picker_session_lifecycle(agent: &'static str, title: &'static str, frame: String) {
    use crate::agent_runtime::RuntimeSession;
    use kaya_core::coordination::{engine::CoordinationEngine, model::SchedulingAuthority};
    use kaya_core::pty::status_sink::{AgentStatusSink, TuiInteractionPayload};
    use std::sync::{atomic::Ordering, Arc};
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let (engine, actor) =
        CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into()).unwrap();
    engine
        .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
        .await
        .unwrap();
    engine.cutover_complete(1).await.unwrap();
    let project = engine.ensure_project(&root).await.unwrap();
    engine
        .enroll_project(
            project.clone(),
            agent,
            project.revision,
            None,
            false,
            vec![],
        )
        .await
        .unwrap();
    let (_app, mut session, written) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    session.expected_agent_id = agent.into();
    session.explicit_user_action = true;
    session.continuation_check = None;
    session.read_hooks.as_mut().unwrap().foreground = Arc::new(move || {
        let sample = super::ForegroundSample {
            agent_id: Some(agent.into()),
            instance_pid: Some(4242),
        };
        Ok(super::ForegroundReadings {
            before: sample.clone(),
            after: sample,
        })
    });
    let mut entry = kaya_core::pty::history::TerminalHistoryEntry::new(Arc::new(
        std::sync::atomic::AtomicBool::new(true),
    ));
    let idle = if agent == "codex" {
        "result\n› Ask Codex to do anything"
    } else {
        "result\n╹▀▀▀▀▀▀\nctrl+p commands"
    };
    entry.set_size(50, 160);
    entry.feed(idle.replace('\n', "\r\n").as_bytes());
    session
        .history
        .lock()
        .unwrap()
        .insert("fixture".into(), Arc::new(std::sync::Mutex::new(entry)));
    state_registry::seed(
        &session.state_registry,
        "fixture",
        agent,
        AgentRunState::Idle,
        String::new(),
        vec![],
        None,
    );
    state_registry::reconcile_observed_instance(
        &session.state_registry,
        "fixture",
        agent,
        Some("4242:100"),
    );
    state_registry::update_registry_cwd(&session.state_registry, "fixture", root.to_str().unwrap());
    let domain = session.domain.clone();
    let permit = domain.acquire().unwrap();
    let runtime = tokio::runtime::Handle::current();
    let gate_engine = engine.clone();
    tokio::task::spawn_blocking(move || {
        session.refresh().unwrap();
        session
            .prepare_coordination(
                gate_engine.clone(),
                SchedulingAuthority::Coordination,
                1,
                "a".repeat(64),
                vec!["model".into()],
                runtime.clone(),
            )
            .unwrap();
        let footer = if agent == "opencode" {
            "ctrl+f"
        } else {
            "enter select · esc back"
        };
        session.declare_native_picker(&[title], &[footer]);
        session.set_native_picker(true);
        observe_runtime_screen(&mut session);
        session.write_key(RuntimeKey::Char('x')).unwrap();
        let entry =
            kaya_core::pty::history::get_history_entry(&session.history, "fixture").unwrap();
        entry.lock().unwrap().feed(frame.as_bytes());
        let captured_at = Instant::now();
        let (_, raw, _, resize) =
            crate::coordination_tauri::read_owned_phase_screen(&session.history, "fixture")
                .unwrap();
        state_registry::record_observation_frame(
            &session.state_registry,
            "fixture",
            agent,
            Some("4242:100"),
            Some(captured_at),
            Some(raw.observation_fingerprint(resize)),
        );
        state_registry::RegistrySink::new(session.state_registry.clone()).emit(
            &TuiInteractionPayload {
                kind: "waiting",
                tab_id: "fixture".into(),
                agent_id: agent.into(),
                excerpt: String::new(),
                options: vec![],
                status: None,
            },
        );
        runtime
            .block_on(gate_engine.sync_observed_registry(&session.state_registry))
            .unwrap();
        session.read_styled_screen().unwrap().unwrap();
        session
            .write_key(RuntimeKey::Enter)
            .expect("owned native picker must allow selection");
        session
            .write_key(RuntimeKey::Escape)
            .expect("owned native picker must allow cleanup");
        assert_eq!(written.load(Ordering::SeqCst), 3);
        entry
            .lock()
            .unwrap()
            .feed(format!("\x1b[0m\x1b[2J\x1b[H{}", idle.replace('\n', "\r\n")).as_bytes());
        session.confirm_native_picker_closed(idle);
        session.settle_coordination(true).unwrap();
        assert!(
            domain.dispatch_input_epoch().is_some(),
            "verified closure must release input barrier"
        );
        assert!(runtime
            .block_on(gate_engine.execution().held_claims())
            .unwrap()
            .is_empty());
        drop(permit);
    })
    .await
    .unwrap();
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_picker_codex_permissions_session_lifecycle() {
    native_picker_session_lifecycle("codex", "Update Model Permissions",
        "\x1b[2J\x1b[HUpdate Model Permissions\r\n› 1. Ask for approval (current)  Read and edit workspace files\r\n  2. Approve for me  Only ask for unsafe actions\r\n  3. Full Access  Use with caution\r\n  4. Read Only  Read workspace files\r\nenter select · esc back".into()).await;
}

#[tokio::test]
async fn native_picker_codex_models_session_lifecycle() {
    native_picker_session_lifecycle("codex", "Select Model and Effort",
        "\x1b[2J\x1b[HSelect Model and Effort\r\n  1. isolated mock (live-a)\r\n› 2. isolated mock (live-b) (current)\r\nenter select · esc back".into()).await;
}

#[tokio::test]
async fn native_picker_opencode_session_lifecycle() {
    native_picker_session_lifecycle("opencode", "Select model", native_opencode_picker_ansi())
        .await;
}

/// 生产会话的**读路径**:实例在读之前被换掉 ⇒ 读必须失败
/// (`agent_runtime_instance_changed`),不得拿**新实例**的画面当证据。
///
/// 这是生产上「同 agent 换实例」的**实时闸**:会话每次读画面都重新采样
/// 当前前台身份(`check_instance_until`),代号一变就拒绝。驱动层的
/// `Driver::check_identity` 比较的是执行前捕获的**常量**代号,只是第二道
/// 防御 —— 本用例锁的是**前一道**。
#[test]
fn production_read_path_refuses_a_frame_from_a_replaced_instance() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    // 身份钩子:同一 pid、**启动时间**变 —— 就是「同 agent 换实例」。
    let swapped = Arc::new(AtomicBool::new(false));
    let identity = Arc::new({
        let swapped = swapped.clone();
        move |pid| InstanceIdentity {
            pid,
            started_at: if swapped.load(Ordering::SeqCst) {
                200
            } else {
                100
            },
        }
    });
    let (_app, mut session, _written) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        identity,
        Instant::now() + Duration::from_secs(5),
    );
    let _lease = session.domain.acquire().unwrap();
    session.refresh().expect("初始采样");
    observe_runtime_screen(&mut session);
    // 实例被顶替(前台 pid 不变、启动时间变)⇒ 之后的读必须被拒。
    swapped.store(true, Ordering::SeqCst);
    let err = session
        .read_screen_within(Duration::from_secs(1))
        .expect_err("换代后的读必须失败");
    assert_eq!(err, "agent_runtime_instance_changed", "{err}");
}

#[test]
fn runtime_config_commands_resolve_production_managed_states_over_real_ipc() {
    fn request(cmd: &str) -> tauri::webview::InvokeRequest {
        tauri::webview::InvokeRequest {
            cmd: cmd.into(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            url: if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
            .parse()
            .unwrap(),
            body: tauri::ipc::InvokeBody::Json(serde_json::json!({
                "tabId": "missing",
                "agentId": "kimi-code",
                "changes": {},
                "expectedGeneration": null
            })),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.into(),
        }
    }

    let _home_lock = crate::HOME_LOCK.lock();
    let _home = RuntimeStatusTestHome::new();
    let app = tauri::test::mock_builder()
        .manage(crate::pty_tauri::PtyState::default())
        .manage(state_registry::new_agent_state_registry())
        .manage(std::sync::Arc::new(
            crate::interaction_watch_tauri::AgentStatusSinkRegistry::new(),
        ))
        .manage(std::sync::Arc::new(super::RuntimeExecutions::new()))
        .invoke_handler(tauri::generate_handler![
            super::agent_runtime_config_apply,
            super::agent_runtime_config_apply_user
        ])
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .unwrap();
    let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .unwrap();

    for command in [
        "agent_runtime_config_apply",
        "agent_runtime_config_apply_user",
    ] {
        let result = tauri::test::get_ipc_response(&webview, request(command));
        assert_eq!(
            result.err().unwrap(),
            serde_json::json!("agent_runtime_invalid_value:patch"),
            "{command} must resolve every managed state before business validation"
        );
    }
}

fn runtime_thinking_provider(
    id: &str,
    base_url: &str,
    model_id: &str,
    efforts: &[&str],
) -> crate::model_library::ModelProvider {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "name": "mock",
        "openai": {"base_url": base_url, "wire": "chat", "enabled": true},
        "models": [{
            "id": model_id,
            "slug": model_id,
            "thinking": true,
            "thinking_efforts": efforts,
        }]
    }))
    .unwrap()
}

fn runtime_thinking_bindings(
    provider_id: &str,
    model_id: &str,
) -> std::collections::BTreeMap<String, crate::model_library::Binding> {
    let store = serde_json::json!({
        "bindings": {
            "opencode": {
                "provider_id": provider_id,
                "model_id": model_id,
                "via_gateway": true,
            }
        }
    });
    crate::model_library::bindings_detail_of(store.as_object().unwrap())
}

#[test]
fn runtime_thinking_efforts_uses_projection_catalog_lookup_and_order() {
    let providers = vec![runtime_thinking_provider(
        "p_aaaaaaaa",
        "https://api.kimi.com/coding/v1",
        "kimi-for-coding",
        &[],
    )];
    let efforts = super::resolve_runtime_thinking_efforts(
        &providers,
        &Default::default(),
        Some("kaya/kimi-for-coding"),
        "opencode",
        Some("mock (kimi-for-coding)"),
    )
    .unwrap();
    assert_eq!(
        efforts,
        Some(vec!["high".into(), "low".into(), "max".into()])
    );
}

#[test]
fn runtime_thinking_efforts_filters_the_opencode_closed_set() {
    let providers = vec![runtime_thinking_provider(
        "p_aaaaaaaa",
        "http://127.0.0.1:19737/v1",
        "live-a",
        &["ultra", "xhigh"],
    )];
    let efforts = super::resolve_runtime_thinking_efforts(
        &providers,
        &Default::default(),
        Some("kaya/live-a"),
        "opencode",
        Some("mock (live-a)"),
    )
    .unwrap();
    assert_eq!(efforts, Some(vec!["xhigh".into()]));
}

#[test]
fn runtime_thinking_efforts_rejects_mismatch_and_resolves_unique_unbound_model() {
    let providers = vec![runtime_thinking_provider(
        "p_aaaaaaaa",
        "http://127.0.0.1:19737/v1",
        "live-a",
        &["low"],
    )];
    let mismatch = super::resolve_runtime_thinking_efforts(
        &providers,
        &Default::default(),
        Some("kaya/live-a"),
        "opencode",
        Some("mock (live-b)"),
    );
    assert_eq!(mismatch, Err("agent_runtime_unsupported".into()));
    let missing = super::resolve_runtime_thinking_efforts(
        &providers,
        &Default::default(),
        None,
        "opencode",
        Some("mock (live-a)"),
    );
    assert_eq!(missing, Ok(Some(vec!["low".into()])));
}

#[test]
fn runtime_thinking_efforts_falls_back_to_the_current_binding() {
    let providers = vec![runtime_thinking_provider(
        "p_aaaaaaaa",
        "http://127.0.0.1:19737/v1",
        "live-a",
        &["low"],
    )];
    let bindings = runtime_thinking_bindings("p_aaaaaaaa", "live-a");
    let efforts = super::resolve_runtime_thinking_efforts(
        &providers,
        &bindings,
        None,
        "opencode",
        Some("mock (live-a)"),
    )
    .unwrap();
    assert_eq!(efforts, Some(vec!["low".into()]));
}

#[test]
fn runtime_thinking_efforts_resolves_observed_model_across_requests() {
    let providers = vec![
        runtime_thinking_provider(
            "p_aaaaaaaa",
            "http://127.0.0.1:19737/v1",
            "live-a",
            &["low"],
        ),
        runtime_thinking_provider(
            "p_bbbbbbbb",
            "http://127.0.0.1:19737/v1",
            "live-b",
            &["xhigh"],
        ),
    ];
    let bindings = runtime_thinking_bindings("p_aaaaaaaa", "live-a");
    let efforts = super::resolve_runtime_thinking_efforts(
        &providers,
        &bindings,
        None,
        "opencode",
        Some("mock (live-b)"),
    )
    .unwrap();
    assert_eq!(efforts, Some(vec!["xhigh".into()]));
}

// ─── Task 2:verify trace 逐字段结局事件(设计 §6.2) ─────────────────────────

#[test]
fn apply_field_events_carry_field_target_and_fixed_result() {
    let patch = patch_of(Some("kaya/live-a"), Some("xhigh"), Some("read only"));
    let outcome = RuntimeConfigOutcome {
        applied: vec![RuntimeConfigField::Model, RuntimeConfigField::Thinking],
        failed: vec![RuntimeFieldFailure {
            field: RuntimeConfigField::Permission,
            code: "agent_runtime_not_idle".to_string(),
            evidence: None,
        }],
        status: AgentUiStatus::default(),
    };
    let events = super::apply_field_event_payloads("tab-1", "kimi-code", &patch, &outcome);
    assert_eq!(events.len(), 3, "one event per requested field");
    assert_eq!(events[0]["event"], "runtime_apply_field");
    assert_eq!(events[0]["field"], "model");
    assert_eq!(events[0]["target"], "kaya/live-a");
    assert_eq!(events[0]["result"], "applied");
    assert!(events[0].get("error").is_none());
    assert_eq!(events[1]["field"], "thinking");
    assert_eq!(events[1]["target"], "xhigh");
    assert_eq!(events[1]["result"], "applied");
    assert_eq!(events[2]["field"], "permission");
    assert_eq!(events[2]["target"], "read only");
    assert_eq!(events[2]["result"], "failed");
    assert_eq!(events[2]["error"], "agent_runtime_not_idle");
    for event in &events {
        assert_eq!(event["tab_id"], "tab-1");
        assert_eq!(event["agent_id"], "kimi-code");
    }
}

#[test]
fn apply_field_events_all_failed_when_nothing_applied() {
    let patch = patch_of(None, Some("low"), None);
    let outcome = RuntimeConfigOutcome {
        applied: Vec::new(),
        failed: vec![RuntimeFieldFailure {
            field: RuntimeConfigField::Thinking,
            code: "agent_runtime_unsupported".to_string(),
            evidence: None,
        }],
        status: AgentUiStatus::default(),
    };
    let events = super::apply_field_event_payloads("tab-2", "codex", &patch, &outcome);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["field"], "thinking");
    assert_eq!(events[0]["result"], "failed");
    assert_eq!(events[0]["error"], "agent_runtime_unsupported");
}

// ─── Task 6I:只读原生探测命令的闭集校验(窄边界,不是自由 IPC) ─────────────

/// 探测只服务 codex 的 thinking / permission 两个字段:接受闭集内请求。
#[test]
fn native_field_probe_accepts_codex_thinking_and_permission() {
    assert_eq!(
        super::validate_native_field_probe("codex", "thinking"),
        Ok(RuntimeConfigField::Thinking)
    );
    assert_eq!(
        super::validate_native_field_probe("codex", "permission"),
        Ok(RuntimeConfigField::Permission)
    );
}

/// Task 6J + 6K:探测闭集 —— claude-code 的 **model / thinking /
/// permission**(Claude 状态栏没有模型段,model 只读 picker 证据是前向
/// 基线与 fresh C 的唯一当轮真实来源;thinking 走 `/effort` slider 只读
/// 探测;permission 是已核验状态栏的零按键只读投影);codex 的既有闭集
/// 不变。
#[test]
fn native_field_probe_accepts_claude_fields() {
    assert_eq!(
        super::validate_native_field_probe("claude-code", "model"),
        Ok(RuntimeConfigField::Model)
    );
    assert_eq!(
        super::validate_native_field_probe("claude-code", "thinking"),
        Ok(RuntimeConfigField::Thinking)
    );
    assert_eq!(
        super::validate_native_field_probe("claude-code", "permission"),
        Ok(RuntimeConfigField::Permission)
    );
    assert_eq!(
        super::validate_native_field_probe("claude-code", "bogus"),
        Err("agent_runtime_invalid_value".to_string())
    );
    // 其它 agent 的 model 仍拒绝(codex / kimi 的 model 在状态栏上);
    // opencode 的 model 探测是 Task 6L 新开的闭集项(状态栏兜底证据)。
    assert_eq!(
        super::validate_native_field_probe("kimi-code", "model"),
        Err("agent_runtime_unsupported".to_string())
    );
    assert_eq!(
        super::validate_native_field_probe("opencode", "model"),
        Ok(RuntimeConfigField::Model)
    );
    assert_eq!(
        super::validate_native_field_probe("opencode", "thinking"),
        Err("agent_runtime_invalid_value".to_string())
    );
}

/// 其它 agent / 其它字段(含 model —— 它在状态栏上,不开探测)→ 固定码拒绝。
#[test]
fn native_field_probe_rejects_non_codex_and_unknown_fields() {
    assert_eq!(
        super::validate_native_field_probe("kimi-code", "thinking"),
        Err("agent_runtime_unsupported".to_string())
    );
    assert_eq!(
        super::validate_native_field_probe("codex", "model"),
        Err("agent_runtime_invalid_value".to_string())
    );
    assert_eq!(
        super::validate_native_field_probe("codex", "bogus"),
        Err("agent_runtime_invalid_value".to_string())
    );
}

// ─── Task 6I fix round 4:探测命令的结构化 DTO ─────────────────────────────
//
// controller run 9d5c9ee2e623 的教训:预期探测失败以 `Err(String)` 拒绝
// 跨 IPC/WebDriver 边界,拒绝值形态在边界上丢失,outward 只剩
// read_only_failed。契约:预期失败走 Ok 通道的固定
// `{ value, error }` DTO(恰一非空);feature-off 与调用方闭集违规仍是
// Err 拒绝(拒绝语义不变)。

/// DTO 映射(纯函数):Ok → value 臂;Err(固定码)→ error 臂。
#[test]
fn native_field_probe_outcome_maps_ok_and_err_arms() {
    let ok = super::probe_outcome(Ok("medium".to_string()));
    assert_eq!(ok.value.as_deref(), Some("medium"));
    assert_eq!(ok.error, None);
    let unknown = super::probe_outcome(Ok("unknown".to_string()));
    assert_eq!(unknown.value.as_deref(), Some("unknown"));
    assert_eq!(unknown.error, None);
    let err = super::probe_outcome(Err("agent_runtime_verify_failed".to_string()));
    assert_eq!(err.value, None);
    assert_eq!(err.error.as_deref(), Some("agent_runtime_verify_failed"));
}

/// 线形锁:序列化后恰好 `{ value, error }` 两键(不改名、不多键、不嵌套),
/// 两臂恰一非空 —— 前端桥按这张形状逐字段校验。
#[test]
fn native_field_probe_outcome_serializes_structured_shape() {
    let value = serde_json::to_value(super::probe_outcome(Ok("xhigh".to_string()))).unwrap();
    assert_eq!(value, serde_json::json!({"value": "xhigh", "error": null}));
    let error =
        serde_json::to_value(super::probe_outcome(Err("agent_runtime_busy".to_string()))).unwrap();
    assert_eq!(
        error,
        serde_json::json!({"value": null, "error": "agent_runtime_busy"})
    );
}

// ─── Task 6N fix round 4:探测后「同源 runtime idle proof 重签」只读查询 ─────
//
// controller run eddaf8fb8c4c 字节级时间线:permission 探测(41.0–43.5)
// 全程落在 watcher 轮询间隙,IdleStore 入列是 **40.788 探测前**的旧条目;
// round 3 的 settle 首轮查询读到旧入列立即放行 → 43.655 dispatch 时注册表
// 证明已被 42.8 轮 poll 按「稳定性重置」清除(runtime_idle_proof = None)
// → `agent_runtime_not_idle` 拒写 → 队列等一条永不来的 store 边沿 →
// 240s 超时。根因:IdleStore 入列是**迁移事件**驱动、无采样时刻,而
// dispatch 帧闸消费的是**注册表证明**(每轮 poll 静默重签)——两者不同源。
// 修复:只读暴露注册表证明的**结构元数据**(present + 全局单调签发序号
// sample_seq + 采样年龄),验收链在探测后等「序号晚于探测前锚点」的新
// 证明 —— 与 `watcher_reports_idle` 完全同源(同一个 proof 对象),
// 零帧正文、零 capability、feature-off 固定码拒绝。

/// agent 闭集:codex(Task 6N 探测后保存前 settle)+ claude-code(Task 6P
/// fix round 5 fresh C 的 model/thinking 探测 not_idle 有界重试);其它
/// agent(含 kimi-code / opencode)一律固定码拒绝,不扩展。
#[test]
fn idle_proof_query_accepts_only_codex_and_claude() {
    assert_eq!(super::validate_idle_proof_query("codex"), Ok(()));
    assert_eq!(super::validate_idle_proof_query("claude-code"), Ok(()));
    for other in ["kimi-code", "opencode", "", "CODEX", "Claude-code"] {
        assert_eq!(
            super::validate_idle_proof_query(other),
            Err("agent_runtime_unsupported".to_string()),
            "{other} 必须固定码拒绝"
        );
    }
}

/// 注册表条目 → DTO 映射(纯函数):present 要求与 dispatch
/// `runtime_idle_evidence_matches` 同源的前置条件(注册表状态 Idle +
/// agent 一致 + 证明在场);seq/年龄只暴露结构元数据。
#[test]
fn idle_proof_status_maps_registry_snapshot() {
    use kaya_core::pty::interaction_watch::{InteractionWatcher, TabObservation};
    // codex 0.166.0 真实空闲尾帧形态(与 kaya-core interaction_watch
    // 测试同一份夹具):占位输入行 + 状态行,idle 锚命中。
    const CODEX_IDLE_REAL: &str = "› list the files in this directory\n\n\n⚠ Model metadata for `gpt-5-codex` not found. Defaulting to fallback metadata; this can degrade performance and cause\n  issues.\n\n✔ You approved codex to run sleep 3 this time\n\n◦ Running sleep 3\n\n• Done. The sleep command finished.\n \n \n› Ask Codex to do anything\n \n  gpt-5-codex default · /private/tmp/codex-probe";
    // 空注册表 → 不在场。
    let empty = super::idle_proof_status(None, "codex");
    assert!(!empty.present);
    assert_eq!(empty.sample_seq, None);
    assert_eq!(empty.sampled_at_elapsed_ms, None);

    // 真实 watcher 稳定签发证明 + seed(Idle) + replace_runtime_idle_proofs
    // —— 与生产 poll 循环同一条安装路径。
    let mut watcher = InteractionWatcher::new(&load_catalog()).0;
    // 光标放在占位输入行 `› Ask Codex to do anything`(row 13):
    // 2026-11-24 起 Idle 事件/证明要求输入区为空的光标证据。
    let obs = TabObservation::from_frame(
        "t1".into(),
        Some("codex".into()),
        kaya_core::pty::screen_frame::ScreenFrame::for_test_with_cursor(CODEX_IDLE_REAL, 0, 13, 2),
        Some("123:456".into()),
        None,
    );
    for _ in 0..10 {
        watcher.poll(std::slice::from_ref(&obs));
    }
    let proof = watcher
        .runtime_idle_proof(&obs)
        .expect("stable Idle has proof");
    let seq = proof.sample_seq();
    let registry: AgentStateRegistry = state_registry::new_agent_state_registry();
    state_registry::seed(
        &registry,
        "t1",
        "codex",
        AgentRunState::Idle,
        String::new(),
        Vec::new(),
        None,
    );
    state_registry::replace_runtime_idle_proofs(
        &registry,
        [("t1".into(), proof)].into_iter().collect(),
    );
    let entry = state_registry::entry_snapshot(&registry, "t1");

    let status = super::idle_proof_status(entry.as_ref(), "codex");
    assert!(status.present);
    assert_eq!(status.sample_seq, Some(seq));
    assert!(status.sampled_at_elapsed_ms.is_some());

    // agent 不一致(调用方闭集与注册表条目不符)→ 不在场(同 dispatch
    // 的 entry.agent_id == agent 前置)。
    let wrong_agent = super::idle_proof_status(entry.as_ref(), "kimi-code");
    assert!(!wrong_agent.present);
    assert_eq!(wrong_agent.sample_seq, None);

    // Busy 迁移清除证明(生产 apply_payload 语义)→ 不在场。
    let busy_registry: AgentStateRegistry = state_registry::new_agent_state_registry();
    state_registry::seed(
        &busy_registry,
        "t1",
        "codex",
        AgentRunState::Busy,
        String::new(),
        Vec::new(),
        None,
    );
    let busy_entry = state_registry::entry_snapshot(&busy_registry, "t1");
    assert!(!super::idle_proof_status(busy_entry.as_ref(), "codex").present);
}

/// DTO 线形锁:序列化后恰好 `{ present, sample_seq, sampled_at_elapsed_ms }`
/// 三键,零帧正文、零实例代号、零 excerpt。
#[test]
fn idle_proof_status_serializes_structural_shape_only() {
    let present = super::RuntimeIdleProofStatus {
        present: true,
        sample_seq: Some(7),
        sampled_at_elapsed_ms: Some(1200),
    };
    let value = serde_json::to_value(&present).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "present": true,
            "sample_seq": 7,
            "sampled_at_elapsed_ms": 1200,
        })
    );
    let absent = serde_json::to_value(super::RuntimeIdleProofStatus {
        present: false,
        sample_seq: None,
        sampled_at_elapsed_ms: None,
    })
    .unwrap();
    assert_eq!(
        absent,
        serde_json::json!({
            "present": false,
            "sample_seq": null,
            "sampled_at_elapsed_ms": null,
        })
    );
}

/// 命令壳:测试构建未启用 isolated-test feature → 恒固定码拒绝
/// (feature-off 语义的生产等价路径;真实 run 的桌面构建启用该 feature,
/// 由 dev-verify-webdriver tripwire 与验收链端到端覆盖)。
#[tokio::test]
async fn idle_proof_now_feature_off_rejects() {
    use tauri::Manager;
    let app = tauri::test::mock_app();
    app.manage(state_registry::new_agent_state_registry());
    let err = super::agent_runtime_idle_proof_now(
        app.state::<AgentStateRegistry>(),
        "t1".into(),
        "codex".into(),
    )
    .await
    .expect_err("feature-off 必须固定码拒绝");
    assert_eq!(err, "agent_runtime_unsupported");
}

fn l279_session_with_grid(
    agent_id: &str,
    bytes: &[u8],
) -> (
    tauri::App<tauri::test::MockRuntime>,
    super::PtyRuntimeSession<tauri::test::MockRuntime>,
    std::sync::Arc<std::sync::Mutex<kaya_core::pty::history::TerminalHistoryEntry>>,
) {
    use std::sync::{atomic::AtomicBool, Arc};
    let (app, mut session, _) = refresh_fixture(
        Arc::new(super::RuntimeReadGate::default()),
        Arc::new(|pid| InstanceIdentity {
            pid,
            started_at: 100,
        }),
        Instant::now() + Duration::from_secs(10),
    );
    session.observed_agent_id = agent_id.into();
    let mut entry =
        kaya_core::pty::history::TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
    entry.set_size(24, 80);
    entry.feed(bytes);
    let entry = Arc::new(std::sync::Mutex::new(entry));
    session
        .history
        .lock()
        .unwrap()
        .insert("fixture".into(), entry.clone());
    (app, session, entry)
}

/// **L279 回归**:OpenCode 走样式帧路径(`StyledRuntimeScreen.text`,保留连续
/// 空行)调用 `confirm_native_picker_closed(&styled.text)` 时,即使 ≥3 个连续
/// 空行导致 `styled.text != snapshot().text`,仍必须命中真实 `ScreenFrame`
/// (缓存与实时回读两路均能解除原生 picker 隔离)。
#[test]
fn opencode_styled_confirm_native_picker_closed_uses_real_frame_with_blank_runs() {
    use crate::agent_runtime::RuntimeSession;
    let (_app, mut session, _entry) = l279_session_with_grid(
        "opencode",
        b"\x1b[2J\x1b[Hresult\r\n\r\n\r\n\r\n\r\n\xe2\x95\xb9\xe2\x96\x80\xe2\x96\x80\xe2\x96\x80\xe2\x96\x80\xe2\x96\x80\xe2\x96\x80\r\nctrl+p commands",
    );
    let _permit = session.domain.acquire().unwrap();

    let styled = session
        .read_styled_screen()
        .expect("styled read succeeds")
        .expect("opencode session supports styled screen");
    assert_ne!(
        styled.text, session.last_screen,
        "连续空行必须导致 styled.text 与折叠后的 snapshot().text 不一致"
    );
    assert!(
        session
            .last_frame
            .as_ref()
            .is_some_and(|frame| frame.rows == 24 && frame.cols == 80 && frame.text == styled.text),
        "样式读必须同步缓存真实网格尺寸的 ScreenFrame"
    );

    // 1) 缓存路径(刚从 read_styled_screen / read_styled_screen_within 拿到帧):
    session.set_native_picker(true);
    assert!(session.domain.try_dispatch_input_epoch().is_none());
    session.confirm_native_picker_closed(&styled.text);
    assert!(
        session.domain.try_dispatch_input_epoch().is_some(),
        "缓存真实帧必须能确认 OpenCode picker 已关闭"
    );

    // 2) 回读兜底路径(无缓存时从实时网格读出 sample.frame.text == styled.text):
    session.last_frame = None;
    session.last_screen.clear();
    session.last_styled_screen = None;
    session.last_screen_was_styled = false;
    session.set_native_picker(true);
    assert!(session.domain.try_dispatch_input_epoch().is_none());
    session.confirm_native_picker_closed(&styled.text);
    assert!(
        session.domain.try_dispatch_input_epoch().is_some(),
        "回读路径匹配 sample.frame.text 时也必须确认关闭并解除隔离"
    );
}

/// **L279 fail-closed 回归**:`confirm_native_picker_closed` 绝不合成
/// `rows=cols=0` 的文本帧充当空闲证明 —— 当传入文本与实时网格不匹配、
/// 或网格读瞬时不可用时,必须保持 `native_picker` 隔离不放行。
#[test]
fn confirm_native_picker_closed_fails_closed_when_real_frame_mismatches_or_unavailable() {
    use crate::agent_runtime::RuntimeSession;
    use std::sync::atomic::Ordering;
    let (_app, mut session, entry) = l279_session_with_grid(
        "claude-code",
        b"\x1b[2J\x1b[HDo you want to proceed?\r\n1. Yes\r\n2. No",
    );
    let _permit = session.domain.acquire().unwrap();
    assert!(
        session.domain.try_dispatch_input_epoch().is_some(),
        "持域初始态应可派发,确保后续 None 断言来自 native_picker"
    );

    // 1) 传入看似 idle 的字符串但实时网格不匹配 → 不得解除隔离:
    session.set_native_picker(true);
    session.confirm_native_picker_closed("result\n❯ \nfooter");
    assert!(
        session.domain.try_dispatch_input_epoch().is_none(),
        "与实时网格不匹配的文本不得合成空闲证明"
    );

    // 2) 实时网格已切到 idle,但读屏瞬时不可用 → 同样 fail-closed:
    entry
        .lock()
        .unwrap()
        .feed(b"\x1b[2J\x1b[Hresult\r\n\xe2\x9d\xaf \r\nfooter\x1b[2;3H");
    session.transient_screen_failures.store(1, Ordering::SeqCst);
    session.confirm_native_picker_closed("result\n❯ \nfooter");
    assert!(
        session.domain.try_dispatch_input_epoch().is_none(),
        "真实网格不可读时不得退回合成帧解除隔离"
    );

    // 3) 恢复可读且匹配真实网格后,才可正常解除隔离:
    session.confirm_native_picker_closed("result\n❯ \nfooter");
    assert!(
        session.domain.try_dispatch_input_epoch().is_some(),
        "匹配真实网格空闲帧后必须解除隔离"
    );
}
