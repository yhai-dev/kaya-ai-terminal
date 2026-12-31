//! 版本无关 adapter 契约；CLI 版本只作历史诊断，不决定归一化或接收。
use super::schema::*;
use serde_json::Value;

pub const ADAPTER_SCHEMA_V2: u32 = 2;
pub const EVENT_CONTRACT_REVISION: u32 = 1;

/// 仅历史证据与诊断展示；不参与 enable / repair / normalize / collect。
pub fn known_good_versions(agent_id: &str) -> &'static [&'static str] {
    match AgentId::parse(agent_id) {
        Some(AgentId::ClaudeCode) => &["2.1.318"],
        Some(AgentId::Codex) => &["0.166.0"],
        Some(AgentId::OpenCode) => &["1.19.5"],
        Some(AgentId::KimiCode) => &["2.4.1"],
        None => &[],
    }
}

pub fn descriptor(agent_id: &str) -> Result<AdapterDescriptor, ObservationError> {
    let agent_id = AgentId::parse(agent_id).ok_or(ObservationError::UnsupportedAdapter)?;
    Ok(AdapterDescriptor {
        agent_id,
        transport: if agent_id == AgentId::OpenCode {
            ObservationTransport::EventPlugin
        } else {
            ObservationTransport::CommandHook
        },
        config_schema_version: ADAPTER_SCHEMA_V2,
        event_contract_version: EVENT_CONTRACT_REVISION,
        supported_platform: ObservationPlatform::MacOs,
    })
}

pub(crate) fn capabilities_for(agent: AgentId) -> ObservationCapabilities {
    ObservationCapabilities {
        experimental: true,
        turn_identity: matches!(agent, AgentId::Codex | AgentId::KimiCode),
        permission_resolution: matches!(agent, AgentId::KimiCode | AgentId::OpenCode),
        input_requests: agent == AgentId::OpenCode,
        interruption: matches!(agent, AgentId::Codex | AgentId::KimiCode),
        explicit_turn_end: false,
        background_snapshot: false,
        heartbeat: agent == AgentId::KimiCode,
        native_ordering: false,
        activity_ttl_ms: 30_000,
    }
}

pub fn capabilities(agent_id: &str) -> Result<ObservationCapabilities, ObservationError> {
    AgentId::parse(agent_id)
        .map(capabilities_for)
        .ok_or(ObservationError::UnsupportedAdapter)
}

/// 事件到能力类别的固定映射；名称与安装展示的能力集合一致。
/// `TurnEnded` 是 adapter 明确报告的回合正常结束，单独记 `TurnEnd`，
/// 不能与 `TurnFailed` 共用桶，否则明确成功会被当成失败证据。
pub fn capability_for(kind: ObservationEventKind) -> ObservationCapability {
    use ObservationEventKind::*;
    match kind {
        SessionStarted | SessionEnded | PromptSubmitted | TurnStarted | ActivityRunning
        | ActivityIdle | ActivityRetrying => ObservationCapability::Start,
        ToolStarted | ToolEnded | ToolFailed => ObservationCapability::Tools,
        PermissionRequested => ObservationCapability::PermissionRequest,
        PermissionResolved => ObservationCapability::PermissionResolution,
        InputRequested | InputResolved => ObservationCapability::InputRequest,
        TurnInterrupted => ObservationCapability::Interruption,
        TurnEnded => ObservationCapability::TurnEnd,
        TurnFailed => ObservationCapability::TurnFailure,
        StopCandidate => ObservationCapability::StopCandidate,
        BackgroundStarted | BackgroundEnded => ObservationCapability::Background,
        Heartbeat => ObservationCapability::Heartbeat,
    }
}

/// descriptor 是否声明支持某能力类别：与 `validate_event_for` 共用同一白名单，
/// 避免证据表与接收闸门漂移。
pub fn capability_supported(agent: AgentId, capability: ObservationCapability) -> bool {
    use ObservationEventKind::*;
    [
        SessionStarted,
        SessionEnded,
        PromptSubmitted,
        TurnStarted,
        ToolStarted,
        ToolEnded,
        ToolFailed,
        PermissionRequested,
        PermissionResolved,
        InputRequested,
        InputResolved,
        StopCandidate,
        TurnEnded,
        TurnInterrupted,
        TurnFailed,
        BackgroundStarted,
        BackgroundEnded,
        ActivityRunning,
        ActivityIdle,
        ActivityRetrying,
        Heartbeat,
    ]
    .into_iter()
    .any(|kind| capability_for(kind) == capability && kind_allowed(agent, kind))
}

/// 格式受限的原生引用只用于内存配对；不能将自由文本/路径当作 ID。
pub fn validate_native_id(value: &str) -> Result<(), ObservationError> {
    if value.is_empty()
        || value.len() > MAX_NATIVE_ID_BYTES
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
        || ["sk-", "sk_", "Bearer", "eyJ"]
            .iter()
            .any(|p| value.starts_with(p))
    {
        return Err(ObservationError::InvalidIdentifier);
    }
    Ok(())
}
fn identifier(payload: &Value, names: &[&str]) -> Result<Option<String>, ObservationError> {
    for name in names {
        if let Some(value) = payload.get(*name) {
            if value.is_null() {
                continue;
            }
            let text = value.as_str().ok_or(ObservationError::InvalidIdentifier)?;
            validate_native_id(text)?;
            return Ok(Some(text.to_owned()));
        }
    }
    Ok(None)
}

fn kimi_turn_identifier(payload: &Value) -> Result<Option<String>, ObservationError> {
    for name in ["turn_id", "prompt_id"] {
        let Some(value) = payload.get(name).filter(|value| !value.is_null()) else {
            continue;
        };
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Number(number) => number
                .as_u64()
                .map(|number| number.to_string())
                .ok_or(ObservationError::InvalidIdentifier)?,
            _ => return Err(ObservationError::InvalidIdentifier),
        };
        validate_native_id(&text)?;
        return Ok(Some(text));
    }
    Ok(None)
}

pub fn normalize(
    agent_id: &str,
    adapter_schema: u32,
    payload: &Value,
) -> Result<ObservationEvent, ObservationError> {
    let descriptor = descriptor(agent_id)?;
    if adapter_schema != descriptor.config_schema_version {
        // 与 validate_event 一致：已知 agent、未知 adapter 协议属于非法 payload。
        return Err(ObservationError::InvalidPayload);
    }
    let caps = capabilities(agent_id)?;
    if !payload.is_object() {
        return Err(ObservationError::InvalidPayload);
    }
    if serde_json::to_vec(payload)
        .map_err(|_| ObservationError::InvalidPayload)?
        .len()
        > MAX_RAW_INPUT_BYTES
    {
        return Err(ObservationError::InputTooLarge);
    }
    let agent = AgentId::parse(agent_id).ok_or(ObservationError::UnsupportedAdapter)?;
    use ObservationEventKind::*;
    let (kind, ids) = if agent == AgentId::OpenCode {
        let event = payload
            .get("type")
            .and_then(Value::as_str)
            .ok_or(ObservationError::InvalidPayload)?;
        let properties = payload
            .get("properties")
            .ok_or(ObservationError::InvalidPayload)?;
        let kind = match event {
            "session.status" => match properties.pointer("/status/type").and_then(Value::as_str) {
                Some("busy") => ActivityRunning,
                Some("idle") => ActivityIdle,
                Some("retry") => ActivityRetrying,
                _ => return Err(ObservationError::InvalidPayload),
            },
            "session.idle" => ActivityIdle,
            "session.error" => TurnFailed,
            "permission.asked" => PermissionRequested,
            "permission.replied" => PermissionResolved,
            "question.asked" => InputRequested,
            "question.replied" | "question.rejected" => InputResolved,
            _ => return Err(ObservationError::InvalidPayload),
        };
        (kind, properties)
    } else {
        let name = payload
            .get("hook_event_name")
            .and_then(Value::as_str)
            .ok_or(ObservationError::InvalidPayload)?;
        let kind = match name {
            "SessionStart" => SessionStarted,
            "SessionEnd" => SessionEnded,
            "UserPromptSubmit" => PromptSubmitted,
            "TurnStarted" if agent == AgentId::KimiCode => TurnStarted,
            "PreToolUse" => ToolStarted,
            "PostToolUse" => ToolEnded,
            "PostToolUseFailure" if agent != AgentId::Codex => ToolFailed,
            "PermissionRequest" => PermissionRequested,
            "PermissionResult" if agent == AgentId::KimiCode => PermissionResolved,
            "Stop" => StopCandidate,
            "StopFailure" if agent != AgentId::Codex => TurnFailed,
            "Interrupt" if caps.interruption => TurnInterrupted,
            "SubagentStart" => BackgroundStarted,
            "SubagentStop" => BackgroundEnded,
            "TaskStarted" if agent == AgentId::KimiCode => BackgroundStarted,
            "SessionHeartbeat" if caps.heartbeat => Heartbeat,
            _ => return Err(ObservationError::InvalidPayload),
        };
        (kind, payload)
    };
    let has_marker = |name: &str| ids.get(name).is_some_and(|value| !value.is_null());
    // SubagentStart/Stop 的 agent_id 指被报告的后台任务，不能误判报告者是 child。
    // agent_type 也可来自主会话的 --agent，不能用它排除主会话。
    let child_session = agent == AgentId::ClaudeCode
        && (has_marker("parent_session_id")
            || (!matches!(kind, BackgroundStarted | BackgroundEnded)
                && (has_marker("agent_id") || has_marker("task_id"))));
    let session_start_reason = if agent == AgentId::ClaudeCode
        && kind == SessionStarted
        && !child_session
        && !has_marker("request_id")
        && identifier(ids, &["session_id", "sessionID"])?.is_some()
    {
        match ids.get("source").and_then(Value::as_str) {
            Some("startup") => Some(SessionStartReason::Startup),
            Some("resume") => Some(SessionStartReason::Resume),
            Some("clear") => Some(SessionStartReason::Clear),
            Some("compact") => Some(SessionStartReason::Compact),
            Some("fork") => Some(SessionStartReason::Fork),
            _ => None,
        }
    } else {
        None
    };
    let event = ObservationEvent {
        schema_version: OBSERVATION_EVENT_SCHEMA_VERSION,
        agent,
        adapter_schema,
        contract_revision: descriptor.event_contract_version,
        kind,
        session_start_reason,
        child_session,
        native_session_id: identifier(ids, &["session_id", "sessionID"])?,
        native_turn_id: if agent == AgentId::KimiCode {
            kimi_turn_identifier(ids)?
        } else {
            identifier(ids, &["turn_id", "prompt_id"])?
        },
        native_request_id: identifier(
            ids,
            if agent == AgentId::OpenCode {
                &["requestID", "id"]
            } else if agent == AgentId::KimiCode {
                &["request_id", "id"]
            } else {
                &["request_id"]
            },
        )?,
        native_task_id: identifier(ids, &["task_id", "agent_id"])?,
        native_sequence: None,
    };
    validate_event(agent_id, &event)?;
    Ok(event)
}

/// 每 agent 的接收白名单；`capability_supported` 复用同一张表。
fn kind_allowed(agent: AgentId, kind: ObservationEventKind) -> bool {
    use ObservationEventKind::*;
    match agent {
        AgentId::ClaudeCode => matches!(
            kind,
            SessionStarted
                | SessionEnded
                | PromptSubmitted
                | ToolStarted
                | ToolEnded
                | ToolFailed
                | PermissionRequested
                | StopCandidate
                | TurnFailed
                | BackgroundStarted
                | BackgroundEnded
        ),
        AgentId::Codex => matches!(
            kind,
            SessionStarted
                | SessionEnded
                | PromptSubmitted
                | ToolStarted
                | ToolEnded
                | PermissionRequested
                | StopCandidate
                | TurnInterrupted
                | BackgroundStarted
                | BackgroundEnded
        ),
        AgentId::KimiCode => matches!(
            kind,
            SessionStarted
                | SessionEnded
                | PromptSubmitted
                | TurnStarted
                | ToolStarted
                | ToolEnded
                | ToolFailed
                | PermissionRequested
                | PermissionResolved
                | StopCandidate
                | TurnInterrupted
                | TurnFailed
                | BackgroundStarted
                | BackgroundEnded
                | Heartbeat
        ),
        AgentId::OpenCode => matches!(
            kind,
            ActivityRunning
                | ActivityIdle
                | ActivityRetrying
                | PermissionRequested
                | PermissionResolved
                | InputRequested
                | InputResolved
                | TurnFailed
        ),
    }
}

/// Collector 重验 normalized wire，不信任可直接连接 IPC 的同用户发送者。
pub fn validate_event(agent_id: &str, event: &ObservationEvent) -> Result<(), ObservationError> {
    validate_event_for(&descriptor(agent_id)?, event)
}

/// 接收分流结果：契约 / 协议维度不一致，或契约相符但字段非法。
///
/// 契约问题（agent / schema_version / adapter_schema / contract_revision /
/// descriptor 白名单）不是单能力失败，绝不能被记成 capability 降级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventRejection {
    Contract,
    Field(ObservationError),
}

/// 在登记绑定 / scope 之前分流；`validate_event_for` 复用同一实现。
pub fn classify_event_for(
    descriptor: &AdapterDescriptor,
    event: &ObservationEvent,
) -> Result<(), EventRejection> {
    let caps = capabilities_for(descriptor.agent_id);
    if descriptor.agent_id != event.agent
        || event.schema_version != OBSERVATION_EVENT_SCHEMA_VERSION
        || event.adapter_schema != descriptor.config_schema_version
        || event.contract_revision != descriptor.event_contract_version
        || !kind_allowed(event.agent, event.kind)
    {
        return Err(EventRejection::Contract);
    }
    if event.session_start_reason.is_some()
        && (event.agent != AgentId::ClaudeCode
            || event.kind != ObservationEventKind::SessionStarted
            || event.native_session_id.is_none()
            || event.native_task_id.is_some()
            || event.native_request_id.is_some()
            || event.child_session)
        || event.child_session && event.agent != AgentId::ClaudeCode
    {
        return Err(EventRejection::Field(ObservationError::InvalidPayload));
    }
    if event.native_sequence.is_some() && !caps.native_ordering {
        return Err(EventRejection::Field(ObservationError::InvalidPayload));
    }
    for id in [
        &event.native_session_id,
        &event.native_turn_id,
        &event.native_request_id,
        &event.native_task_id,
    ]
    .into_iter()
    .flatten()
    {
        validate_native_id(id).map_err(EventRejection::Field)?;
    }
    if serde_json::to_vec(event)
        .map_err(|_| EventRejection::Field(ObservationError::InvalidPayload))?
        .len()
        > MAX_EVENT_BYTES
    {
        return Err(EventRejection::Field(ObservationError::EventTooLarge));
    }
    Ok(())
}

/// 以 agent 字符串分流；未知 agent 属于契约问题。
pub fn classify_event(agent_id: &str, event: &ObservationEvent) -> Result<(), EventRejection> {
    match descriptor(agent_id) {
        Ok(descriptor) => classify_event_for(&descriptor, event),
        Err(_) => Err(EventRejection::Contract),
    }
}

/// 使用已登记的 descriptor 校验；registry 不再按 agent 字符串二次推导契约。
pub(crate) fn validate_event_for(
    descriptor: &AdapterDescriptor,
    event: &ObservationEvent,
) -> Result<(), ObservationError> {
    classify_event_for(descriptor, event).map_err(|rejection| match rejection {
        EventRejection::Contract => ObservationError::InvalidPayload,
        EventRejection::Field(error) => error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn contract_not_cli_version_gates_normalization() {
        let event = normalize(
            "codex",
            ADAPTER_SCHEMA_V2,
            &json!({"hook_event_name":"Stop","prompt":"SECRET"}),
        )
        .unwrap();
        assert_eq!(event.kind, ObservationEventKind::StopCandidate);
        assert_eq!(event.adapter_schema, ADAPTER_SCHEMA_V2);
        assert_eq!(event.contract_revision, EVENT_CONTRACT_REVISION);
        assert!(!serde_json::to_string(&event).unwrap().contains("SECRET"));
        assert_eq!(capabilities("codex").unwrap().activity_ttl_ms, 30_000);
        assert_eq!(known_good_versions("codex"), &["0.166.0"]);
        // 版本轴(Task 6):事件 wire 上没有 CLI 版本;契约合规即可分流,
        // 已登记版本列表不参与事件接受。未登记版本的安装 / repair 由
        // observation_install 的 9.9.9 矩阵覆盖。
        let wire = serde_json::to_value(&event).unwrap();
        assert!(wire.get("agent_version").is_none());
        assert!(wire.get("cli_version").is_none());
        assert!(classify_event("codex", &event).is_ok());
    }
    #[test]
    fn every_event_kind_maps_to_a_stable_capability_bucket() {
        use ObservationEventKind::*;
        // 无通配分支：新增事件种类必须同步本表，避免能力桶静默漂移。
        let expected = |kind: ObservationEventKind| match kind {
            SessionStarted | SessionEnded | PromptSubmitted | TurnStarted | ActivityRunning
            | ActivityIdle | ActivityRetrying => ObservationCapability::Start,
            ToolStarted | ToolEnded | ToolFailed => ObservationCapability::Tools,
            PermissionRequested => ObservationCapability::PermissionRequest,
            PermissionResolved => ObservationCapability::PermissionResolution,
            InputRequested | InputResolved => ObservationCapability::InputRequest,
            TurnInterrupted => ObservationCapability::Interruption,
            TurnEnded => ObservationCapability::TurnEnd,
            TurnFailed => ObservationCapability::TurnFailure,
            StopCandidate => ObservationCapability::StopCandidate,
            BackgroundStarted | BackgroundEnded => ObservationCapability::Background,
            Heartbeat => ObservationCapability::Heartbeat,
        };
        for kind in [
            SessionStarted,
            SessionEnded,
            PromptSubmitted,
            TurnStarted,
            ToolStarted,
            ToolEnded,
            ToolFailed,
            PermissionRequested,
            PermissionResolved,
            InputRequested,
            InputResolved,
            StopCandidate,
            TurnEnded,
            TurnInterrupted,
            TurnFailed,
            BackgroundStarted,
            BackgroundEnded,
            ActivityRunning,
            ActivityIdle,
            ActivityRetrying,
            Heartbeat,
        ] {
            assert_eq!(capability_for(kind), expected(kind), "{kind:?}");
        }
        assert_eq!(ObservationCapability::ALL.len(), 11);
        assert_ne!(
            capability_for(TurnEnded),
            capability_for(TurnFailed),
            "明确成功绝不与失败共用证据"
        );
    }

    #[test]
    fn contract_and_field_rejections_are_classified_before_binding() {
        let descriptor = descriptor("kimi-code").unwrap();
        let field: ObservationEvent = serde_json::from_value(json!({
            "schema_version": OBSERVATION_EVENT_SCHEMA_VERSION,
            "agent": "kimi-code",
            "adapter_schema": ADAPTER_SCHEMA_V2,
            "contract_revision": EVENT_CONTRACT_REVISION,
            "kind": "permission_resolved",
            "native_request_id": "/Users/secret"
        }))
        .unwrap();
        assert_eq!(
            classify_event_for(&descriptor, &field),
            Err(EventRejection::Field(ObservationError::InvalidIdentifier))
        );
        let mut mismatch = normalize(
            "kimi-code",
            ADAPTER_SCHEMA_V2,
            &json!({"hook_event_name":"TurnStarted","session_id":"s","turn_id":"t"}),
        )
        .unwrap();
        mismatch.adapter_schema = ADAPTER_SCHEMA_V2 + 1;
        assert_eq!(
            classify_event_for(&descriptor, &mismatch),
            Err(EventRejection::Contract)
        );
        // 既有 validate 行为逐字不变。
        assert_eq!(
            validate_event_for(&descriptor, &mismatch),
            Err(ObservationError::InvalidPayload)
        );
        let mut unsupported_kind = mismatch.clone();
        unsupported_kind.adapter_schema = ADAPTER_SCHEMA_V2;
        unsupported_kind.kind = ObservationEventKind::TurnEnded;
        assert_eq!(
            classify_event_for(&descriptor, &unsupported_kind),
            Err(EventRejection::Contract),
            "descriptor 不支持的 kind 属于契约维度"
        );
        assert_eq!(
            classify_event("kimi-code", &unsupported_kind),
            Err(EventRejection::Contract)
        );
        assert_eq!(
            classify_event("not-an-agent", &unsupported_kind),
            Err(EventRejection::Contract)
        );
        assert_eq!(
            classify_event("kimi-code", &field),
            Err(EventRejection::Field(ObservationError::InvalidIdentifier))
        );
    }

    #[test]
    fn descriptor_support_is_derived_from_the_event_allowlist() {
        use ObservationCapability::*;
        let supported = |agent: &str, capability| {
            capability_supported(AgentId::parse(agent).unwrap(), capability)
        };
        for agent in ["claude-code", "codex", "opencode", "kimi-code"] {
            assert!(supported(agent, Start), "{agent}");
            assert!(supported(agent, PermissionRequest), "{agent}");
            assert!(!supported(agent, TurnEnd), "{agent}");
        }
        for agent in ["claude-code", "codex", "kimi-code"] {
            assert!(supported(agent, Tools), "{agent}");
        }
        assert!(
            !supported("opencode", Tools),
            "OpenCode adapter 未归一化工具事件"
        );
        assert!(supported("kimi-code", PermissionResolution));
        assert!(supported("opencode", PermissionResolution));
        assert!(!supported("claude-code", PermissionResolution));
        assert!(supported("opencode", InputRequest));
        assert!(!supported("kimi-code", InputRequest));
        assert!(supported("codex", Interruption));
        assert!(supported("kimi-code", Interruption));
        assert!(!supported("claude-code", Interruption));
        assert!(supported("claude-code", TurnFailure));
        assert!(!supported("codex", TurnFailure));
        assert!(supported("claude-code", StopCandidate));
        assert!(!supported("opencode", StopCandidate));
        assert!(supported("claude-code", Background));
        assert!(!supported("opencode", Background));
        assert!(supported("kimi-code", Heartbeat));
        assert!(!supported("claude-code", Heartbeat));
    }
    #[test]
    fn v1_adapter_version_shape_is_rejected_by_deserialization() {
        let v1 = json!({
            "schema_version": 1,
            "agent": "codex",
            "adapter_version": "0.166.0",
            "kind": "stop_candidate"
        });
        assert!(serde_json::from_value::<ObservationEvent>(v1).is_err());
        let minimal = json!({
            "schema_version": OBSERVATION_EVENT_SCHEMA_VERSION,
            "agent": "codex",
            "adapter_schema": ADAPTER_SCHEMA_V2,
            "contract_revision": EVENT_CONTRACT_REVISION,
            "kind": "stop_candidate"
        });
        assert!(serde_json::from_value::<ObservationEvent>(minimal).is_ok());
    }
    #[test]
    fn only_documented_claude_primary_session_boundaries_cross_the_wire() {
        for source in ["startup", "clear", "resume", "compact", "fork"] {
            let primary=normalize("claude-code", ADAPTER_SCHEMA_V2,&json!({"hook_event_name":"SessionStart","session_id":"primary","source":source,"agent_type":"custom-main"})).unwrap();
            assert_eq!(
                serde_json::to_value(primary).unwrap()["session_start_reason"],
                source
            );
        }
        for payload in [
            json!({"hook_event_name":"SessionStart","session_id":"child","source":"clear","agent_id":"child-1"}),
            json!({"hook_event_name":"SessionStart","session_id":"child","source":"clear","parent_session_id":"primary"}),
            json!({"hook_event_name":"SessionStart","session_id":"child","source":"SECRET arbitrary reason"}),
            json!({"hook_event_name":"Stop","session_id":"primary","source":"clear"}),
        ] {
            let event = normalize("claude-code", ADAPTER_SCHEMA_V2, &payload).unwrap();
            assert!(serde_json::to_value(event)
                .unwrap()
                .get("session_start_reason")
                .is_none());
        }
        let event = normalize(
            "codex",
            ADAPTER_SCHEMA_V2,
            &json!({"hook_event_name":"SessionStart","session_id":"primary","source":"clear"}),
        )
        .unwrap();
        assert!(serde_json::to_value(event)
            .unwrap()
            .get("session_start_reason")
            .is_none());
    }
    #[test]
    fn normalized_session_metadata_is_optional_and_cannot_invent_a_primary_boundary() {
        let minimal_event = json!({"schema_version":2,"agent":"claude-code","adapter_schema":2,"contract_revision":1,"kind":"session_started","native_session_id":"main"});
        let mut event: ObservationEvent = serde_json::from_value(minimal_event).unwrap();
        assert!(event.session_start_reason.is_none());
        assert!(!event.child_session);
        event.session_start_reason = Some(SessionStartReason::Clear);
        event.child_session = true;
        assert!(validate_event("claude-code", &event).is_err());
        event.child_session = false;
        event.kind = ObservationEventKind::StopCandidate;
        assert!(validate_event("claude-code", &event).is_err());
        event.kind = ObservationEventKind::SessionStarted;
        event.native_session_id = None;
        assert!(validate_event("claude-code", &event).is_err());
        let background = normalize(
            "claude-code",
            ADAPTER_SCHEMA_V2,
            &json!({"hook_event_name":"SubagentStart","session_id":"main","agent_id":"child"}),
        )
        .unwrap();
        assert!(!background.child_session);
        assert_eq!(background.native_task_id.as_deref(), Some("child"));
    }
    #[test]
    fn kimi_numeric_turns_and_permission_ids_match_the_real_hook_payload() {
        for (name, kind) in [
            ("TurnStarted", ObservationEventKind::TurnStarted),
            ("Interrupt", ObservationEventKind::TurnInterrupted),
        ] {
            let event = normalize(
                "kimi-code",
                ADAPTER_SCHEMA_V2,
                &json!({"hook_event_name":name,"session_id":"session-1","turn_id":42}),
            )
            .unwrap();
            assert_eq!(event.kind, kind);
            assert_eq!(event.native_turn_id.as_deref(), Some("42"));
        }
        for name in ["PermissionRequest", "PermissionResult"] {
            let event = normalize("kimi-code", ADAPTER_SCHEMA_V2,
                &json!({"hook_event_name":name,"session_id":"session-1","turn_id":42,"id":"permission-1"}),
            )
            .unwrap();
            assert_eq!(event.native_request_id.as_deref(), Some("permission-1"));
        }
        for turn_id in [json!(-1), json!(1.5), json!(true), json!({})] {
            assert!(normalize(
                "kimi-code",
                ADAPTER_SCHEMA_V2,
                &json!({"hook_event_name":"Interrupt","turn_id":turn_id}),
            )
            .is_err());
        }
    }
    #[test]
    fn kimi_documented_tool_events_remain_tool_scoped() {
        let event=normalize("kimi-code", ADAPTER_SCHEMA_V2,&json!({"hook_event_name":"PostToolUseFailure","session_id":"session-1","tool_input":{"api_key":"SECRET"}})).unwrap();
        assert_eq!(event.kind, ObservationEventKind::ToolFailed);
        assert!(!serde_json::to_string(&event).unwrap().contains("SECRET"));
    }
    #[test]
    fn normalized_client_cannot_invent_agent_capabilities() {
        let mut event = normalize(
            "claude-code",
            ADAPTER_SCHEMA_V2,
            &json!({"hook_event_name":"Stop"}),
        )
        .unwrap();
        event.kind = ObservationEventKind::TurnInterrupted;
        assert!(validate_event("claude-code", &event).is_err());
        event.kind = ObservationEventKind::TurnEnded;
        assert!(validate_event("claude-code", &event).is_err());
        assert!(normalize(
            "codex",
            ADAPTER_SCHEMA_V2,
            &json!({"hook_event_name":"Stop","prompt":"x".repeat(MAX_RAW_INPUT_BYTES)})
        )
        .is_err());
    }
    #[test]
    fn stop_is_candidate_and_unknown_fields_never_cross_the_protocol() {
        for agent in ["claude-code", "codex", "kimi-code"] {
            let event=normalize(agent,ADAPTER_SCHEMA_V2,&json!({"hook_event_name":"Stop","session_id":"session-1","turn_id":"turn-1","prompt":"TOP SECRET","tool_input":{"password":"SECRET"},"error":"password=SECRET"})).unwrap();
            assert_eq!(event.kind, ObservationEventKind::StopCandidate);
            let wire = serde_json::to_string(&event).unwrap();
            assert!(!wire.contains("SECRET"));
            assert!(event.native_sequence.is_none());
        }
    }
    #[test]
    fn unknown_contract_and_identifiers_are_rejected() {
        assert_eq!(
            normalize(
                "codex",
                ADAPTER_SCHEMA_V2 + 1,
                &json!({"hook_event_name":"Stop"})
            ),
            Err(ObservationError::InvalidPayload)
        );
        assert_eq!(
            normalize("codex", 1, &json!({"hook_event_name":"Stop"})),
            Err(ObservationError::InvalidPayload)
        );
        assert_eq!(
            normalize(
                "unknown-agent",
                ADAPTER_SCHEMA_V2,
                &json!({"hook_event_name":"Stop"})
            ),
            Err(ObservationError::UnsupportedAdapter)
        );
        assert!(normalize(
            "codex",
            ADAPTER_SCHEMA_V2,
            &json!({"hook_event_name":"Stop","session_id":"/Users/secret"})
        )
        .is_err());
        assert!(normalize(
            "codex",
            ADAPTER_SCHEMA_V2,
            &json!({"hook_event_name":"Stop","turn_id":"sk-secret"})
        )
        .is_err());
        let mut event = normalize(
            "codex",
            ADAPTER_SCHEMA_V2,
            &json!({"hook_event_name":"Stop"}),
        )
        .unwrap();
        event.schema_version = OBSERVATION_SCHEMA_VERSION;
        assert!(validate_event("codex", &event).is_err());
        event.schema_version = OBSERVATION_EVENT_SCHEMA_VERSION;
        event.adapter_schema = 1;
        assert!(validate_event("codex", &event).is_err());
        event.adapter_schema = ADAPTER_SCHEMA_V2;
        event.contract_revision = 0;
        assert!(validate_event("codex", &event).is_err());
        event.contract_revision = EVENT_CONTRACT_REVISION;
        assert!(validate_event("codex", &event).is_ok());
        assert!(capabilities("opencode").unwrap().experimental);
    }
    #[test]
    fn opencode_nested_status_does_not_confuse_idle_with_success() {
        let event=normalize("opencode", ADAPTER_SCHEMA_V2,&json!({"type":"session.status","properties":{"sessionID":"session-1","status":{"type":"idle"},"message":"SECRET"}})).unwrap();
        assert_eq!(event.kind, ObservationEventKind::ActivityIdle);
        assert_eq!(event.native_session_id.as_deref(), Some("session-1"));
        assert!(!serde_json::to_string(&event).unwrap().contains("SECRET"));
    }
}
