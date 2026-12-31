//! `kaya-core::pty::status_sink` — watcher 事件出口抽象 `AgentStatusSink`
//! (2026-09-15,远程访问 Phase 0 任务 0-D;设计 §7.1)。
//!
//! 背景:交互等待 watcher 的常驻轮询循环此前直接把事件
//! `app.emit("tui:interaction", TuiInteractionPayload)` 到 WebView,并挂钩
//! ChannelState 做 IM 主动通知 —— 出口硬编码在 src-tauri glue 里,远程端
//! (remote/agent_sink.rs,Phase 1)没有挂点。本模块把出口抽象成 sink:
//!
//! - `TuiInteractionPayload` — 线缆形状(事件名 `tui:interaction` 的
//!   payload)从 src-tauri 下沉到这里,serde 形状逐字段不变
//!   (wire_shape_tripwire 锁死,前端 TS 消费零感知);
//! - `AgentStatusSink` — 同步非阻塞的出口 trait,纪律与
//!   `llm/agent_events.rs::LlmEventSink` 一致:实现必须
//!   `Send + Sync + 'static`,emit 绝不阻塞 / 绝不 panic 上抛(传输失败
//!   静默,状态机下次迁移会重发);
//! - `FanoutAgentStatusSink` — 组合多个 sink 顺序扇出(与
//!   `llm/fanout_sink.rs` 同款模式:「多端同看」是加 sink,不是改 watcher)。
//!
//! src-tauri glue(interaction_watch_tauri.rs)组合 [Tauri emit sink,
//! IM notify sink];远程 sink 作为第三个实现预留(本阶段不实现)。

use std::sync::{Arc, Mutex};

use crate::pty::interaction_watch::{AgentUiStatus, MenuOption};

/// `tui:interaction` 事件的 payload(2026-09-15 从
/// src-tauri/src/interaction_watch_tauri.rs 下沉;serde 形状逐字段保持,
/// 前端 `tui:interaction` listener / interaction_waiting_now /
/// interaction_idle_now 的返回值类型不变)。
#[derive(serde::Serialize, Clone)]
pub struct TuiInteractionPayload {
    pub kind: &'static str, // "waiting" | "resolved" | "idle" | "busy" | "agent_appeared" | "agent_exited" | "status_update"
    pub tab_id: String,
    pub agent_id: String,
    pub excerpt: String,
    /// waiting 时解析出的菜单选项(前端待决策条列出各序号含义,用户敲
    /// 数字经 interaction_answer 写回);无菜单/其他 kind 恒为空数组。
    pub options: Vec<MenuOption>,
    /// 运行状态行解析结果(2026-09-20):模型 / thinking 档位 / 权限模式 /
    /// context 用量,主要来自 status_update kind;None = 该 agent 无
    /// status_patterns 或画面解析不到。None 时整键不序列化
    /// (skip_serializing_if),六个旧 kind 的 wire 形状逐字节不变。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<AgentUiStatus>,
}

/// watcher 事件出口:一次状态迁移一条 payload,同步非阻塞。
///
/// 实现纪律(对齐 `LlmEventSink`):watcher 轮询循环持有 sink 跨整轮事件
/// 扇出,emit 在 2s tick 的热路径上 —— 实现绝不阻塞(网络 / I/O 经队列
/// 转交后台 task)、失败静默(状态机下次迁移重发,单帧丢失可恢复)。
pub trait AgentStatusSink: Send + Sync + 'static {
    fn emit(&self, payload: &TuiInteractionPayload);

    /// 可选同帧观察 seam；peer 用它签发等待票，其余消费者保持 no-op。
    fn on_observations(
        &self,
        _observations: &[crate::pty::interaction_watch::TabObservation],
        _watcher: &crate::pty::interaction_watch::InteractionWatcher,
    ) {
    }

    /// poll事件扇出后提供原观察帧；安全事实登记独立于UI边沿去重。
    fn on_polled_observations(
        &self,
        _observations: &[crate::pty::interaction_watch::TabObservation],
        _watcher: &crate::pty::interaction_watch::InteractionWatcher,
    ) {
    }

    /// tab 关闭 / PTY EOF 的注册表对账通知(2026-10-18):watcher 对这类
    /// 路径刻意不发 AgentExited 事件(本地语义是「tab 已消失」而非「回到
    /// shell」,绑定清理由前端 tab-gone 路径负责),但跨机 peer 需要知道
    /// 卡片该摘除。默认 no-op —— 只有 `PeerAgentSink` 实现,其余 sink
    /// (前端 / IM / SPA / 注册表)行为不变。二元组保留注册表历史 agent_id
    /// 供其他 sink 使用;peer 的 tab-gone 语义是整个 tab 消失,刻意忽略它
    /// 并发空 id,让接收端不按可能陈旧的身份过滤。
    fn on_tabs_exited(&self, _tabs: &[(String, String)]) {}
}

/// 扇出组合:按构造顺序逐 sink 投递(与 llm/fanout_sink.rs 同款:
/// 「多端同看一个事件流」是加 sink,不是改 watcher)。
pub struct FanoutAgentStatusSink {
    sinks: Vec<Arc<dyn AgentStatusSink>>,
}

impl FanoutAgentStatusSink {
    pub fn new(sinks: Vec<Arc<dyn AgentStatusSink>>) -> Self {
        Self { sinks }
    }
}

impl AgentStatusSink for FanoutAgentStatusSink {
    fn emit(&self, payload: &TuiInteractionPayload) {
        for sink in &self.sinks {
            sink.emit(payload);
        }
    }

    fn on_observations(
        &self,
        observations: &[crate::pty::interaction_watch::TabObservation],
        watcher: &crate::pty::interaction_watch::InteractionWatcher,
    ) {
        for sink in &self.sinks {
            sink.on_observations(observations, watcher);
        }
    }

    fn on_polled_observations(
        &self,
        observations: &[crate::pty::interaction_watch::TabObservation],
        watcher: &crate::pty::interaction_watch::InteractionWatcher,
    ) {
        for sink in &self.sinks {
            sink.on_polled_observations(observations, watcher);
        }
    }

    fn on_tabs_exited(&self, tabs: &[(String, String)]) {
        for sink in &self.sinks {
            sink.on_tabs_exited(tabs);
        }
    }
}

/// 测试用内存 sink(对齐 llm/agent_events.rs::RecordingSink):记录每条
/// 投递的 payload 快照供断言,不用于生产。
#[derive(Default)]
pub struct RecordingAgentStatusSink {
    /// (kind, tab_id, agent_id, excerpt) 快照 —— TuiInteractionPayload 的
    /// kind 是 &'static str、options 不参与大多数断言,四元组足够。
    pub events: Mutex<Vec<(String, String, String, String)>>,
}

impl RecordingAgentStatusSink {
    pub fn snapshot(&self) -> Vec<(String, String, String, String)> {
        self.events.lock().unwrap().clone()
    }
}

impl AgentStatusSink for RecordingAgentStatusSink {
    fn emit(&self, payload: &TuiInteractionPayload) {
        self.events.lock().unwrap().push((
            payload.kind.to_string(),
            payload.tab_id.clone(),
            payload.agent_id.clone(),
            payload.excerpt.clone(),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(kind: &'static str) -> TuiInteractionPayload {
        TuiInteractionPayload {
            kind,
            tab_id: "tab-1".into(),
            agent_id: "kimi-code".into(),
            excerpt: "Run this command?".into(),
            options: vec![MenuOption {
                key: "1".into(),
                label: "Approve once".into(),
            }],
            status: None,
        }
    }

    /// Wire tripwire(任务 0-D):payload 从 src-tauri 下沉到 kaya-core,
    /// serde 形状必须逐字段不变 —— 前端 `tui:interaction` listener 按
    /// 这些键名读取(kind / tab_id / agent_id / excerpt / options[].key /
    /// options[].label),任何 drift 都是前端静默坏。
    #[test]
    fn tui_interaction_payload_wire_shape_tripwire() {
        let v = serde_json::to_value(payload("waiting")).unwrap();
        let obj = v.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
        keys.sort();
        assert_eq!(
            keys,
            ["agent_id", "excerpt", "kind", "options", "tab_id"],
            "payload 键集合漂移: {v}"
        );
        assert_eq!(v["kind"], "waiting");
        assert_eq!(v["tab_id"], "tab-1");
        assert_eq!(v["agent_id"], "kimi-code");
        assert_eq!(v["excerpt"], "Run this command?");
        let opt = &v["options"][0];
        let mut opt_keys: Vec<&str> = opt
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        opt_keys.sort();
        assert_eq!(opt_keys, ["key", "label"], "MenuOption 键集合漂移");
        assert_eq!(opt["key"], "1");
        assert_eq!(opt["label"], "Approve once");
    }

    /// kind 字符串全集逐字锁定(前端与 IM notify 按这七个值分发;
    /// 2026-09-20 新增 status_update)。
    #[test]
    fn tui_interaction_payload_kind_strings_locked() {
        for kind in [
            "waiting",
            "resolved",
            "idle",
            "busy",
            "agent_appeared",
            "agent_exited",
            "status_update",
        ] {
            let v = serde_json::to_value(payload(kind)).unwrap();
            assert_eq!(v["kind"], kind);
        }
    }

    /// status 字段的 wire 形状(2026-09-20):Some 时序列化为 snake_case
    /// 内层键(model / thinking / permission / context_pct / context_detail,
    /// None 段不序列化);None 时整个 "status" 键缺席(上方 wire tripwire
    /// 的键集合断言因此不受影响,旧 kind 形状逐字节不变)。
    #[test]
    fn tui_interaction_payload_status_wire_shape() {
        let mut p = payload("status_update");
        assert!(!serde_json::to_value(&p)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("status"));
        p.status = Some(AgentUiStatus {
            model: Some("K3".into()),
            thinking: Some("high".into()),
            permission: Some("auto".into()),
            context_pct: Some(13),
            context_detail: Some("132k/1M".into()),
        });
        let v = serde_json::to_value(&p).unwrap();
        let st = &v["status"];
        assert_eq!(st["model"], "K3");
        assert_eq!(st["thinking"], "high");
        assert_eq!(st["permission"], "auto");
        assert_eq!(st["context_pct"], 13);
        assert_eq!(st["context_detail"], "132k/1M");
        // 缺段不序列化:卡片按段跳过靠 None,wire 上同样不留空壳键
        p.status = Some(AgentUiStatus {
            model: Some("gpt-5.5".into()),
            ..AgentUiStatus::default()
        });
        let st = serde_json::to_value(&p).unwrap()["status"].clone();
        let obj = st.as_object().unwrap();
        assert_eq!(obj.keys().collect::<Vec<_>>(), ["model"], "got {st}");
    }

    #[test]
    fn fanout_delivers_to_all_sinks_in_order() {
        let a = Arc::new(RecordingAgentStatusSink::default());
        let b = Arc::new(RecordingAgentStatusSink::default());
        let fanout = FanoutAgentStatusSink::new(vec![a.clone(), b.clone()]);
        fanout.emit(&payload("waiting"));
        fanout.emit(&payload("idle"));
        for sink in [a, b] {
            let got = sink.snapshot();
            assert_eq!(got.len(), 2);
            assert_eq!(got[0].0, "waiting");
            assert_eq!(got[1].0, "idle");
        }
    }

    #[test]
    fn agent_status_sink_is_object_safe_and_send_sync() {
        // 编译期锁:sink 必须能进 Arc<dyn …> 跨任务共享(与 LlmEventSink
        // 同款使用形态,watcher loop 与未来远程 writer task 共享)。
        fn assert_send_sync<T: Send + Sync + 'static>() {}
        assert_send_sync::<FanoutAgentStatusSink>();
        assert_send_sync::<RecordingAgentStatusSink>();
        let sink: Arc<dyn AgentStatusSink> = Arc::new(RecordingAgentStatusSink::default());
        sink.emit(&payload("busy"));
    }
}
