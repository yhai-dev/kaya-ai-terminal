//! 扇出 sink(2026-08-22 镜像):把同一条 LlmEvent 分发给多个下游。
//! 镜像会话的 turn 用它同时喂 WebView(TauriLlmEventSink)与飞书
//! (ChannelEventSink);agent loop 不感知组合关系。

use crate::llm::agent_events::LlmEventSink;
use crate::llm::events::LlmEvent;
use std::sync::Arc;

pub struct FanoutSink {
    sinks: Vec<Arc<dyn LlmEventSink>>,
}

impl FanoutSink {
    pub fn new(sinks: Vec<Arc<dyn LlmEventSink>>) -> Self {
        Self { sinks }
    }
}

impl LlmEventSink for FanoutSink {
    fn emit_with_turn(&self, event: LlmEvent, stamp: super::turn_lifecycle::TurnEventStamp) {
        for sink in &self.sinks {
            sink.emit_with_turn(event.clone(), stamp.clone());
        }
    }
    fn emit(&self, event: LlmEvent) {
        // LlmEvent 是 Clone 的(events.rs derive);逐下游克隆分发,
        // 单下游失败(panic 除外)不影响其余 —— 各 sink 内部已自行
        // 吞发送错误(对照 TauriLlmEventSink / ChannelEventSink)。
        for sink in &self.sinks {
            sink.emit(event.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::events::LlmEvent;
    use std::sync::Mutex;

    #[derive(Default)]
    struct CaptureSink(Mutex<Vec<String>>);
    impl LlmEventSink for CaptureSink {
        fn emit(&self, event: LlmEvent) {
            let kind = serde_json::to_value(&event).unwrap()["kind"]
                .as_str()
                .unwrap()
                .to_string();
            self.0.lock().unwrap().push(kind);
        }
    }

    #[test]
    fn fanout_delivers_to_all_sinks() {
        let a = std::sync::Arc::new(CaptureSink::default());
        let b = std::sync::Arc::new(CaptureSink::default());
        let fan = FanoutSink::new(vec![a.clone(), b.clone()]);
        fan.emit(LlmEvent::TextDelta {
            conversation_id: "c".into(),
            message_id: "m".into(),
            delta: "x".into(),
            turn_id: None,
            turn_origin: None,
            inline_optimize_attempt_id: None,
            ts: 0,
        });
        assert_eq!(a.0.lock().unwrap().as_slice(), ["text_delta"]);
        assert_eq!(b.0.lock().unwrap().as_slice(), ["text_delta"]);
    }
}
