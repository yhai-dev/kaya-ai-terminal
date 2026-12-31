//! 远程控制的 turn 代次(generation)表(Phase 1 任务 1-B;设计 §3.3
//! 「代次防护」)。
//!
//! 语义对齐 IM outbound 的代次防护(channels/outbound.rs 头注释):每 turn
//! 一个代次,event 帧携带;SPA 重连 / 换端 / signal-prev 重叠后,旧代次
//! 残余帧静默忽略。与 IM 的差异:IM 的代次是**进程级**单调计数(每个
//! chat 一张卡,代次只需全局区分新旧),远程的 event 帧按 conversation
//! 路由,代次只需在**同一 conversation 内**区分新旧 turn —— 所以这里是
//! conversation_id → 当前代次的 per-conv 单调表:首 turn 从 1 开始,
//! 每次 `begin_turn` 晋级并返回新值(0 保留给「尚无 turn」的初始态,
//! 与 IM 的保留口径一致)。
//!
//! 进程内状态(远程会话映射的权威源在 kaya 内存,SPA 侧以快照 reconcile,
//! 见设计 §4.2),不落盘、跨 relay 重连存活。设计 §4.1 里 registry 还规划
//! 承载房间 / 设备连接状态,1-B 只先落代次表;后续任务在本模块扩展。
//!
//! 清理口径:条目是 (String, u64) 小对象,随会话自然累积;会话删除属于
//! 低频操作,1-B 不提供 remove(需要时由后续任务补,不影响代次正确性 —
//! 旧 conv id 复用不存在,id 由会话创建方保证唯一)。

use std::collections::HashMap;

use parking_lot::Mutex;

/// conversation_id → 当前 turn 代次的进程内表(parking_lot:无毒化,
/// 与 relay_client / channels 的项目惯例一致;emit 同步路径上可能
/// 经 `begin_turn` 晋级,poison panic 会连带炸掉整个 turn)。
pub struct GenerationRegistry {
    generations: Mutex<HashMap<String, u64>>,
}

impl GenerationRegistry {
    pub fn new() -> Self {
        Self {
            generations: Mutex::new(HashMap::new()),
        }
    }

    /// 新 turn 开始:晋级并返回该会话的新代次。同一 conversation 内严格
    /// 单调递增(1、2、3…);不同 conversation 互不影响。返回值交给
    /// `RemoteEventSink` 钉在本 turn 的全部下行帧上。
    pub fn begin_turn(&self, conversation_id: &str) -> u64 {
        let mut g = self.generations.lock();
        let next = g.get(conversation_id).copied().unwrap_or(0) + 1;
        g.insert(conversation_id.to_string(), next);
        next
    }

    /// 查询该会话当前代次;从未开始过 turn 返回 None(0 是保留初始态,
    /// 不作为有效代次出现)。
    pub fn current(&self, conversation_id: &str) -> Option<u64> {
        self.generations.lock().get(conversation_id).copied()
    }
}

impl Default for GenerationRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 同一 conversation 内:首 turn 从 1 起步,逐 turn 严格单调 +1,
    /// current 始终读到最后一次晋级的值。
    #[test]
    fn begin_turn_is_monotonic_per_conversation() {
        let reg = GenerationRegistry::new();
        let g1 = reg.begin_turn("c1");
        let g2 = reg.begin_turn("c1");
        let g3 = reg.begin_turn("c1");
        assert_eq!(g1, 1, "首 turn 代次从 1 起步(0 保留给初始态)");
        assert!(
            g2 > g1 && g3 > g2,
            "代次必须严格单调递增: {g1} → {g2} → {g3}"
        );
        assert_eq!(reg.current("c1"), Some(g3));
    }

    /// per-conv 隔离:一个会话的晋级不影响另一个会话的代次序列。
    #[test]
    fn generations_are_isolated_between_conversations() {
        let reg = GenerationRegistry::new();
        let a1 = reg.begin_turn("conv-a");
        let a2 = reg.begin_turn("conv-a");
        let b1 = reg.begin_turn("conv-b");
        assert_eq!(a1, 1);
        assert_eq!(a2, 2);
        assert_eq!(b1, 1, "conv-b 的首 turn 不受 conv-a 已晋级影响");
        assert_eq!(reg.current("conv-a"), Some(2));
        assert_eq!(reg.current("conv-b"), Some(1));
    }

    /// 从未开始过 turn 的会话:current 返回 None(而不是 0 —— 0 保留,
    /// 调用方据此区分「尚无 turn」与「第 N turn」)。
    #[test]
    fn current_returns_none_before_first_turn() {
        let reg = GenerationRegistry::new();
        assert_eq!(reg.current("never"), None);
        let _ = reg.begin_turn("other");
        assert_eq!(reg.current("never"), None, "其他会话的晋级不登记本会话");
    }

    #[test]
    fn default_constructible() {
        let reg = GenerationRegistry::default();
        assert_eq!(reg.begin_turn("c"), 1);
    }
}
