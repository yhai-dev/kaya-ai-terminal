//! 远程 watcher 状态扇出(Phase 1 任务 1-C,设计 §7.1 / §3.3)。
//!
//! 两件交付:
//!
//! - [`RemoteDownlink`] — 下行帧出口抽象。入站分发(inbound.rs 的
//!   ack / error / snapshot / 扩展响应帧)与 watcher 扇出(本文件)
//!   共用的唯一出站口;**与 1-B 的 event_sink / registry 刻意解耦**
//!   (并发开发):本 trait 只承诺「同步非阻塞投递一个应用层 payload」,
//!   1-D 装配时用 relay_client 的出站缓冲实现它(分级丢弃 / 断线缓冲
//!   由实现侧负责),届时 1-B 的 RemoteEventSink 与这里的两个生产者
//!   共享同一个出口实例。同步纪律与 `LlmEventSink` 一致:emit 绝不
//!   阻塞、绝不 panic 上抛,失败静默(状态机下次迁移 / SPA 重连
//!   snapshot_req 重建可恢复)。
//! - [`RemoteAgentSink`] — `AgentStatusSink` 实现:watcher 的
//!   `TuiInteractionPayload` → `DownPayload::AgentEvent`(state 命名
//!   映射:busy → running、agent_appeared → appeared、agent_exited →
//!   exited,status_update → status_update(2026-09-20),设计 §3.3)
//!   → 下行帧;`status` 透传、`cwd` 使用 watcher 已核验的实例目录
//!   (均为可选增量字段,None 不序列化,旧 SPA 零感知)。另附
//!   [`agent_status_frame`] 全量快照帧构造函数,供入站分发的
//!   agents_snapshot 命令复用。

use std::sync::Arc;

use crate::agents::state_registry::AgentStateRegistry;
use crate::llm::scrub::{self, ScrubLevel};
use crate::pty::interaction_watch::{AgentUiStatus, MenuOption};
use crate::pty::status_sink::{AgentStatusSink, TuiInteractionPayload};

use super::is_bidi_or_zero_width;
use super::protocol::{
    AgentEventPayload, AgentEventState, AgentStatusPayload, DownPayload, RemoteAgentStatusEntry,
};

/// 远程 SPA `cwd` 字段的 UTF-8 字节预算上限（1 KiB）。
pub const SPA_CWD_MAX_BYTES: usize = 1024;
/// 正则脱敏前对极端超长原始输入的字节预截断上限（16 KiB），防正则 DoS。
const SPA_CWD_PRE_SCRUB_MAX_BYTES: usize = 16 * 1024;
/// 控制字符剥离前的原始输入硬上限（64 KiB）。
const SPA_CWD_RAW_PRE_STRIP_MAX_BYTES: usize = 64 * 1024;

fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// 剥离 ANSI 转义序列（CSI / OSC / 8-bit CSI / 双字节 ESC）与全部 C0/DEL/C1 控制符及 bidi/零宽字符。
fn strip_ansi_and_controls(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(SPA_CWD_PRE_SCRUB_MAX_BYTES));
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    for seq in chars.by_ref() {
                        if ('@'..='~').contains(&seq) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    while let Some(seq) = chars.next() {
                        if seq == '\x07' {
                            break;
                        }
                        if seq == '\x1b' && chars.peek().copied() == Some('\\') {
                            let _ = chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    let _ = chars.next();
                }
                None => {}
            }
            continue;
        }
        if c == '\u{009B}' {
            for seq in chars.by_ref() {
                if ('@'..='~').contains(&seq) {
                    break;
                }
            }
            continue;
        }
        if c.is_control() || is_bidi_or_zero_width(c) {
            continue;
        }
        out.push(c);
    }
    out
}

/// 统一 SPA `cwd` 出口清洗：
/// 1) 剥离 ANSI 转义、`\r`/`\n`/C0/DEL/C1 控制符与 bidi/零宽字符并 trim；
/// 2) 16 KiB UTF-8 字符边界预截断防正则 DoS，再执行 `ScrubLevel::Strict` 脱敏；
/// 3) 按 [`SPA_CWD_MAX_BYTES`]（1024 B）在 UTF-8 字符边界截断，若落点位于 `[REDACTED:...]`
///    占位符内部（含前缀 `[RED`）则回退到 `[` 之前，确保绝不泄漏残缺占位符；
/// 4) trim 后为空返回 `None`。
pub fn sanitize_spa_cwd(raw: &str) -> Option<String> {
    let raw_bounded = truncate_utf8_prefix(raw, SPA_CWD_RAW_PRE_STRIP_MAX_BYTES);
    let stripped = strip_ansi_and_controls(raw_bounded);
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return None;
    }
    let pre_scrub = truncate_utf8_prefix(trimmed, SPA_CWD_PRE_SCRUB_MAX_BYTES);
    let scrubbed = scrub::scrub_text(pre_scrub, ScrubLevel::Strict).text;
    let scrubbed = scrubbed.trim();
    if scrubbed.is_empty() {
        return None;
    }

    let final_slice = if scrubbed.len() <= SPA_CWD_MAX_BYTES {
        scrubbed
    } else {
        let mut end = SPA_CWD_MAX_BYTES;
        while end > 0 && !scrubbed.is_char_boundary(end) {
            end -= 1;
        }
        if let Some(open) = scrubbed[..end].rfind('[') {
            if scrubbed[open..].starts_with("[REDACTED:") && !scrubbed[open..end].contains(']') {
                end = open;
            }
        }
        scrubbed[..end].trim()
    };

    (!final_slice.is_empty()).then(|| final_slice.to_owned())
}

fn sanitize_spa_status_field(raw: &str) -> Option<String> {
    let scrubbed = scrub::scrub_text(raw, ScrubLevel::Strict).text;
    let trimmed = scrubbed.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn sanitize_spa_status(status: &AgentUiStatus) -> Option<AgentUiStatus> {
    let cleaned = AgentUiStatus {
        model: status.model.as_deref().and_then(sanitize_spa_status_field),
        thinking: status
            .thinking
            .as_deref()
            .and_then(sanitize_spa_status_field),
        permission: status
            .permission
            .as_deref()
            .and_then(sanitize_spa_status_field),
        context_pct: status.context_pct,
        context_detail: status
            .context_detail
            .as_deref()
            .and_then(sanitize_spa_status_field),
    };
    (!cleaned.is_empty()).then_some(cleaned)
}

/// 下行帧出口(kaya → SPA 的应用层 payload)。详见模块头注释。
///
/// 实现纪律(对齐 `LlmEventSink` / `AgentStatusSink`):`send_frame` 在
/// watcher 2s tick 与入站分发热路径上被调,必须同步返回 —— 网络 I/O
/// 经队列转交后台 writer task;失败静默(不 panic、不向上抛)。
pub trait RemoteDownlink: Send + Sync + 'static {
    /// 投递一个已序列化的应用层 payload(JSON 对象,含 `kind` tag)。
    /// 收 `Value` 而非 `DownPayload`:历史原因是带数据响应帧曾与 typed
    /// 帧分通道;2026-09-15 协议收口(commit 520dd0f3)后四种响应帧
    /// 已是 `DownPayload` 正式变体,新代码优先走 [`Self::send_payload`],
    /// 本入口保留给不入枚举的特型帧。
    fn send_frame(&self, payload: serde_json::Value);

    /// typed 便捷入口:`DownPayload` 序列化后走 [`Self::send_frame`]。
    /// 序列化失败静默(DownPayload 全字段可序列化,实际不可达;
    /// sink 纪律不允许上抛)。
    fn send_payload(&self, payload: &DownPayload) {
        if let Ok(v) = serde_json::to_value(payload) {
            self.send_frame(v);
        }
    }
}

/// watcher kind → 远程 agent_event.state(设计 §3.3 命名映射)。
/// 未知 kind → None(fail-safe:不发送 —— 未知值只可能来自未来新增,
/// 宁可漏发一帧(SPA 重连快照重建)也不发一个 SPA 不认识的 state)。
/// 2026-09-20 起 watcher 第七种 kind `status_update` 映射到同名 state
/// (此前刻意走 None 漏发;远程 SPA 渲染卡片状态行需要它)。
pub fn map_agent_event_state(kind: &str) -> Option<AgentEventState> {
    Some(match kind {
        "waiting" => AgentEventState::Waiting,
        "idle" => AgentEventState::Idle,
        "busy" => AgentEventState::Running,
        "resolved" => AgentEventState::Resolved,
        "agent_appeared" => AgentEventState::Appeared,
        "agent_exited" => AgentEventState::Exited,
        "status_update" => AgentEventState::StatusUpdate,
        _ => return None,
    })
}

/// TuiInteractionPayload → AgentEventPayload 字段映射(纯函数,可单测)。
/// 未知 kind → None(调用方跳过发送)。`excerpt` / `options[].label` / `status`
/// 统一过 `ScrubLevel::Strict` 纵深脱敏，与全量快照出口的 Strict 不变量对齐；
/// `cwd` 由调用方经 [`sanitize_spa_cwd`] 清洗后传入 —— 本函数保持纯函数不碰锁。
pub fn agent_event_payload(
    payload: &TuiInteractionPayload,
    cwd: Option<String>,
) -> Option<AgentEventPayload> {
    let excerpt = scrub::scrub_text(&payload.excerpt, ScrubLevel::Strict).text;
    let options = payload
        .options
        .iter()
        .map(|opt| MenuOption {
            key: opt.key.clone(),
            label: scrub::scrub_text(&opt.label, ScrubLevel::Strict).text,
        })
        .collect();
    let status = payload.status.as_ref().and_then(sanitize_spa_status);
    Some(AgentEventPayload {
        tab_id: payload.tab_id.clone(),
        agent_id: payload.agent_id.clone(),
        state: map_agent_event_state(payload.kind)?,
        excerpt,
        options,
        status,
        cwd,
    })
}

/// agents 全量快照帧构造函数(设计 §3.3 agent_status):入站分发的
/// agents_snapshot 命令与任何需要即时全量推送的路径共用。
pub fn agent_status_frame(agents: Vec<RemoteAgentStatusEntry>) -> DownPayload {
    DownPayload::AgentStatus(AgentStatusPayload { agents })
}

/// watcher 事件 → 下行 agent_event 帧的扇出 sink。
/// 构造即持有下行出口与实例注册表;`emit` 同步投递,
/// 纪律见 [`RemoteDownlink`]。
pub struct RemoteAgentSink {
    downlink: Arc<dyn RemoteDownlink>,
    registry: AgentStateRegistry,
}

impl RemoteAgentSink {
    pub fn new(downlink: Arc<dyn RemoteDownlink>, registry: AgentStateRegistry) -> Self {
        Self { downlink, registry }
    }

    fn cwd_of(&self, payload: &TuiInteractionPayload) -> Option<String> {
        let raw = {
            let registry = self.registry.lock();
            let entry = registry.get(&payload.tab_id)?;
            let generation = entry.observed_instance_generation.as_deref()?;
            let agent_id = if payload.agent_id.is_empty() {
                &entry.agent_id
            } else {
                &payload.agent_id
            };
            entry
                .matches_cwd_owner(agent_id, generation)
                .then(|| entry.cwd.clone())
                .flatten()
        };
        raw.as_deref().and_then(sanitize_spa_cwd)
    }
}

impl AgentStatusSink for RemoteAgentSink {
    fn emit(&self, payload: &TuiInteractionPayload) {
        if payload.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID {
            return;
        }
        if payload.agent_id.is_empty()
            && self
                .registry
                .lock()
                .get(&payload.tab_id)
                .is_some_and(|entry| entry.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID)
        {
            return;
        }
        // 退出事件只用于摘卡；pane 可能已被下一进程接管。
        let cwd = if payload.kind == "agent_exited" {
            None
        } else {
            self.cwd_of(payload)
        };
        if let Some(event) = agent_event_payload(payload, cwd) {
            self.downlink.send_payload(&DownPayload::AgentEvent(event));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use super::*;
    use crate::agents::state_registry::{
        apply_payload, new_agent_state_registry, reconcile_observed_instance, update_observed_cwd,
    };
    use crate::pty::interaction_watch::MenuOption;

    /// 记录每条下行帧的 fake 出口(断言 kind 与字段)。
    #[derive(Default)]
    struct FakeDownlink {
        frames: StdMutex<Vec<serde_json::Value>>,
    }

    impl FakeDownlink {
        fn snapshot(&self) -> Vec<serde_json::Value> {
            self.frames.lock().unwrap().clone()
        }
    }

    impl RemoteDownlink for FakeDownlink {
        fn send_frame(&self, payload: serde_json::Value) {
            self.frames.lock().unwrap().push(payload);
        }
    }

    fn payload(kind: &'static str) -> TuiInteractionPayload {
        TuiInteractionPayload {
            kind,
            tab_id: "tab-1".into(),
            agent_id: "kimi-code".into(),
            excerpt: "Run this command?".into(),
            options: vec![MenuOption {
                key: "1".into(),
                label: "Approve".into(),
            }],
            status: None,
        }
    }

    /// 字段映射 + 事件名:watcher 七态逐字映射到设计 §3.3 的
    /// agent_event.state 全集(2026-09-20 起含 status_update),帧 kind
    /// 恒为 agent_event,其余字段原样。
    #[test]
    fn watcher_kinds_map_to_agent_event_states() {
        let cases = [
            ("waiting", "waiting"),
            ("idle", "idle"),
            ("busy", "running"),
            ("resolved", "resolved"),
            ("agent_appeared", "appeared"),
            ("agent_exited", "exited"),
            ("status_update", "status_update"),
        ];
        for (kind, state) in cases {
            let down = Arc::new(FakeDownlink::default());
            let sink = RemoteAgentSink::new(down.clone(), new_agent_state_registry());
            sink.emit(&payload(kind));
            let frames = down.snapshot();
            assert_eq!(frames.len(), 1, "kind={kind} 应发一帧");
            let f = &frames[0];
            assert_eq!(f["kind"], "agent_event");
            assert_eq!(f["state"], state, "kind={kind} 的 state 映射");
            assert_eq!(f["tab_id"], "tab-1");
            assert_eq!(f["agent_id"], "kimi-code");
            assert_eq!(f["excerpt"], "Run this command?");
            assert_eq!(f["options"][0]["key"], "1");
            assert_eq!(f["options"][0]["label"], "Approve");
            // 空 store + status=None:两个可选键都缺席
            assert!(!f.as_object().unwrap().contains_key("status"));
            assert!(!f.as_object().unwrap().contains_key("cwd"));
        }
    }

    /// status 透传，并附带同一前台实例的 cwd。
    #[test]
    fn status_and_cwd_are_carried_on_wire() {
        use crate::pty::interaction_watch::AgentUiStatus;
        let registry = new_agent_state_registry();
        apply_payload(
            &mut registry.lock(),
            &payload("busy"),
            std::time::SystemTime::now(),
        );
        reconcile_observed_instance(&registry, "tab-1", "kimi-code", Some("42:1"));
        assert!(update_observed_cwd(
            &registry,
            "tab-1",
            "kimi-code",
            "42:1",
            0,
            Some("/Users/me/work")
        ));
        let down = Arc::new(FakeDownlink::default());
        let sink = RemoteAgentSink::new(down.clone(), registry.clone());
        let mut p = payload("status_update");
        p.status = Some(AgentUiStatus {
            model: Some("K3".into()),
            context_pct: Some(13),
            ..AgentUiStatus::default()
        });
        sink.emit(&p);
        let frames = down.snapshot();
        assert_eq!(frames.len(), 1);
        let f = &frames[0];
        assert_eq!(f["state"], "status_update");
        assert_eq!(f["status"]["model"], "K3");
        assert_eq!(f["status"]["context_pct"], 13);
        assert_eq!(f["cwd"], "/Users/me/work");

        reconcile_observed_instance(&registry, "tab-1", "kimi-code", Some("43:1"));
        sink.emit(&p);
        assert!(down.snapshot()[1].get("cwd").is_none());
    }

    /// 未知 kind(future watcher 新增)fail-safe:不发送。
    #[test]
    fn unknown_kind_is_not_fanned_out() {
        assert!(map_agent_event_state("future_kind").is_none());
        let down = Arc::new(FakeDownlink::default());
        let sink = RemoteAgentSink::new(down.clone(), new_agent_state_registry());
        sink.emit(&payload("future_kind"));
        assert!(down.snapshot().is_empty(), "未知 kind 不得发帧");
    }

    #[test]
    fn agy_local_only_skips_remote_spa_events() {
        let registry = new_agent_state_registry();
        apply_payload(
            &mut registry.lock(),
            &payload("busy"),
            std::time::SystemTime::now(),
        );
        reconcile_observed_instance(&registry, "tab-1", "kimi-code", Some("42:1"));
        assert!(update_observed_cwd(
            &registry,
            "tab-1",
            "kimi-code",
            "42:1",
            0,
            Some("/Users/me/work")
        ));
        let down = Arc::new(FakeDownlink::default());
        let sink = RemoteAgentSink::new(down.clone(), registry);
        for kind in ["agent_appeared", "agent_exited", "status_update"] {
            let mut event = payload(kind);
            event.agent_id = crate::agents::catalog::ANTIGRAVITY_CLI_ID.into();
            sink.emit(&event);
        }
        sink.emit(&payload("agent_exited"));
        let frames = down.snapshot();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["agent_id"], "kimi-code");
        assert_eq!(frames[0]["state"], "exited");
        assert!(frames[0].get("cwd").is_none());
    }

    #[test]
    fn newly_appeared_collaborative_agent_delivers_verified_cwd_while_agy_stays_local() {
        let registry = new_agent_state_registry();
        let down = Arc::new(FakeDownlink::default());
        let sink = RemoteAgentSink::new(down.clone(), registry.clone());

        // 1) agent_appeared 先于目录核验到达，随后补发 status_update 将 cwd 送达 SPA
        let appeared = TuiInteractionPayload {
            kind: "agent_appeared",
            tab_id: "tab-1".into(),
            agent_id: "kimi-code".into(),
            excerpt: String::new(),
            options: vec![],
            status: None,
        };
        apply_payload(
            &mut registry.lock(),
            &appeared,
            std::time::SystemTime::now(),
        );
        sink.emit(&appeared);
        reconcile_observed_instance(&registry, "tab-1", "kimi-code", Some("42:1"));
        assert!(update_observed_cwd(
            &registry,
            "tab-1",
            "kimi-code",
            "42:1",
            0,
            Some("/Users/me/first-project")
        ));
        sink.emit(&TuiInteractionPayload {
            kind: "status_update",
            tab_id: "tab-1".into(),
            agent_id: "kimi-code".into(),
            excerpt: String::new(),
            options: vec![],
            status: None,
        });

        let frames = down.snapshot();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["state"], "appeared");
        assert!(frames[0].get("cwd").is_none());
        assert_eq!(frames[1]["state"], "status_update");
        assert_eq!(frames[1]["cwd"], "/Users/me/first-project");

        // 2) 若 agent_appeared 之前已核验并写入 cwd，则首帧 appeared 直接携带 cwd
        let appeared_two = TuiInteractionPayload {
            kind: "agent_appeared",
            tab_id: "tab-2".into(),
            agent_id: "codex".into(),
            excerpt: String::new(),
            options: vec![],
            status: None,
        };
        apply_payload(
            &mut registry.lock(),
            &appeared_two,
            std::time::SystemTime::now(),
        );
        reconcile_observed_instance(&registry, "tab-2", "codex", Some("52:1"));
        assert!(update_observed_cwd(
            &registry,
            "tab-2",
            "codex",
            "52:1",
            0,
            Some("/Users/me/second-project")
        ));
        sink.emit(&appeared_two);
        let frames = down.snapshot();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[2]["state"], "appeared");
        assert_eq!(frames[2]["cwd"], "/Users/me/second-project");

        // 3) AGY 实例仍只保留在本地，不向 SPA 发送任何帧
        let appeared_agy = TuiInteractionPayload {
            kind: "agent_appeared",
            tab_id: "tab-agy".into(),
            agent_id: crate::agents::catalog::ANTIGRAVITY_CLI_ID.into(),
            excerpt: String::new(),
            options: vec![],
            status: None,
        };
        apply_payload(
            &mut registry.lock(),
            &appeared_agy,
            std::time::SystemTime::now(),
        );
        reconcile_observed_instance(
            &registry,
            "tab-agy",
            crate::agents::catalog::ANTIGRAVITY_CLI_ID,
            Some("62:1"),
        );
        sink.emit(&appeared_agy);
        sink.emit(&TuiInteractionPayload {
            kind: "status_update",
            tab_id: "tab-agy".into(),
            agent_id: crate::agents::catalog::ANTIGRAVITY_CLI_ID.into(),
            excerpt: String::new(),
            options: vec![],
            status: None,
        });
        assert_eq!(down.snapshot().len(), 3);
    }

    /// 快照帧构造:kind=agent_status,条目字段逐字段透传。
    #[test]
    fn agent_status_frame_wraps_entries() {
        let frame = agent_status_frame(vec![RemoteAgentStatusEntry {
            tab_id: "t1".into(),
            agent_id: "claude-code".into(),
            display_name: "Claude Code".into(),
            state: AgentEventState::Waiting,
            excerpt: "允许写入?".into(),
            options: vec![],
            status: None,
            cwd: None,
        }]);
        let v = serde_json::to_value(&frame).unwrap();
        assert_eq!(v["kind"], "agent_status");
        assert_eq!(v["agents"][0]["tab_id"], "t1");
        assert_eq!(v["agents"][0]["display_name"], "Claude Code");
        assert_eq!(v["agents"][0]["state"], "waiting");
        // 可选字段 None → 整键缺席(旧 SPA 形状不变)
        let entry = &v["agents"][0];
        assert!(!entry.as_object().unwrap().contains_key("status"));
        assert!(!entry.as_object().unwrap().contains_key("cwd"));
    }

    /// sink 必须对象安全 + Send + Sync(watcher loop 跨 task 共享,
    /// 与 status_sink.rs 的同款编译期锁)。
    #[test]
    fn remote_agent_sink_is_object_safe_and_send_sync() {
        fn assert_send_sync<T: Send + Sync + 'static>() {}
        assert_send_sync::<RemoteAgentSink>();
        let sink: Arc<dyn AgentStatusSink> = Arc::new(RemoteAgentSink::new(
            Arc::new(FakeDownlink::default()),
            new_agent_state_registry(),
        ));
        sink.emit(&payload("busy"));
    }

    #[test]
    fn sanitize_spa_cwd_preserves_normal_paths_and_scrubs_secrets_controls_and_overlong_utf8() {
        // 1) 普通 Unix / Windows / 中文路径原样保留
        assert_eq!(
            sanitize_spa_cwd("/Users/me/work/kaya-app").as_deref(),
            Some("/Users/me/work/kaya-app")
        );
        assert_eq!(
            sanitize_spa_cwd(r"C:\Users\dev\repos\kaya").as_deref(),
            Some(r"C:\Users\dev\repos\kaya")
        );
        assert_eq!(
            sanitize_spa_cwd("/Users/me/工作区/项目一").as_deref(),
            Some("/Users/me/工作区/项目一")
        );

        // 2) 含密钥与 PII 的路径必须 Strict 脱敏、零明文泄漏
        let secrets = [
            "sk-proj-abcdefghijklmnopqrstuvwxyz1234567890ABCDEFGHIJ",
            "AKIAIOSFODNN7EXAMPLE",
            "ghp_1234567890abcdef1234567890abcdef1234",
            "api_key=supersecretvalue1234567890",
            "alice@example.com",
        ];
        for secret in secrets {
            let raw = format!("/Users/dev/{secret}/workspace");
            let cleaned = sanitize_spa_cwd(&raw).expect("脱敏后路径仍应保留前后缀");
            assert!(
                !cleaned.contains(secret),
                "cwd 不得泄漏明文凭据/PII {secret:?}: {cleaned:?}"
            );
            assert!(
                cleaned.contains("[REDACTED:"),
                "cwd 应包含 Strict 脱敏占位符: {cleaned:?}"
            );
        }

        // 3) ANSI 转义 / C0 / DEL / C1 / bidi / 零宽字符全部剥离
        let dirty =
            "  \x1b[31m/Users/me/\x1b]0;title\x07\r\n\t\x00\x7f\u{0085}\u{202E}\u{200B}proj\x1b[0m  ";
        assert_eq!(sanitize_spa_cwd(dirty).as_deref(), Some("/Users/me/proj"));

        // 4) 超长多字节 UTF-8 路径截断 <= SPA_CWD_MAX_BYTES 且不得切碎 [REDACTED:...] 占位符
        let prefix = format!("/{}", "中文目录/".repeat(78)); // 78 * 13 + 1 = 1015 bytes
        let boundary_raw = format!("{prefix}alice@example.com/tail");
        let bounded = sanitize_spa_cwd(&boundary_raw).expect("应保留有效前缀");
        assert!(
            bounded.len() <= SPA_CWD_MAX_BYTES,
            "截断后字节数不得超上限: len={}",
            bounded.len()
        );
        assert!(
            !bounded.contains("alice@example.com"),
            "超长截断不得泄漏明文邮箱: {bounded:?}"
        );
        assert!(
            !bounded.ends_with("[RED") && !bounded.contains("[REDACTED:ema"),
            "截断落点落在占位符内部时必须回退至 '[' 之前，绝不输出残缺占位符: {bounded:?}"
        );
        assert_eq!(
            bounded.matches("[REDACTED:").count(),
            bounded.matches(']').count()
        );

        // 5) 纯空白/控制符返回 None
        assert_eq!(
            sanitize_spa_cwd("  \r\n\t\x1b[31m\x1b[0m\x07\u{200B}\u{202E}  "),
            None
        );
    }

    #[test]
    fn remote_agent_sink_emit_strict_scrubs_cwd_excerpt_options_and_status() {
        let registry = new_agent_state_registry();
        apply_payload(
            &mut registry.lock(),
            &payload("busy"),
            std::time::SystemTime::now(),
        );
        reconcile_observed_instance(&registry, "tab-1", "kimi-code", Some("42:1"));
        let secret_ghp = "ghp_1234567890abcdef1234567890abcdef1234";
        let secret_ant = "sk-proj-abcdefghijklmnopqrstuvwxyz1234567890ABCDEFGHIJ";
        assert!(update_observed_cwd(
            &registry,
            "tab-1",
            "kimi-code",
            "42:1",
            0,
            Some(&format!(
                "\x1b[32m/Users/alice@example.com/{secret_ghp}\x1b[0m\n"
            ))
        ));

        let down = Arc::new(FakeDownlink::default());
        let sink = RemoteAgentSink::new(down.clone(), registry);
        let mut p = payload("waiting");
        p.excerpt = format!("Run with {secret_ant} for alice@example.com");
        p.options = vec![MenuOption {
            key: "1".into(),
            label: format!("Approve {secret_ghp}"),
        }];
        p.status = Some(AgentUiStatus {
            model: Some(format!("gpt {secret_ant}")),
            thinking: Some("alice@example.com".into()),
            permission: Some(format!("allow {secret_ghp}")),
            context_pct: Some(42),
            context_detail: Some("AKIAIOSFODNN7EXAMPLE".into()),
        });
        sink.emit(&p);

        let frames = down.snapshot();
        assert_eq!(frames.len(), 1);
        let wire = serde_json::to_string(&frames[0]).unwrap();
        for forbidden in [
            secret_ghp,
            secret_ant,
            "alice@example.com",
            "AKIAIOSFODNN7EXAMPLE",
            "\x1b[",
        ] {
            assert!(
                !wire.contains(forbidden),
                "SPA 下行事件帧不得泄漏 {forbidden:?}: {wire}"
            );
        }
        assert!(frames[0]["cwd"].as_str().unwrap().contains("[REDACTED:"));
        assert!(frames[0]["excerpt"]
            .as_str()
            .unwrap()
            .contains("[REDACTED:"));
        assert!(frames[0]["options"][0]["label"]
            .as_str()
            .unwrap()
            .contains("[REDACTED:"));
        assert!(frames[0]["status"]["model"]
            .as_str()
            .unwrap()
            .contains("[REDACTED:"));
        assert!(frames[0]["status"]["context_detail"]
            .as_str()
            .unwrap()
            .contains("[REDACTED:"));
    }
}
