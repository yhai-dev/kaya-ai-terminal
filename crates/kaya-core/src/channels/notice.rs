//! 提示类出站文本的冷却门与文案(2026-09-05 review)。
//!
//! 背景:两类「需要主动回一句话,但绝不能刷屏」的场景 —
//! - 不支持的消息类型(图片 / 文件 / 合并转发等):用户发图得到的是
//!   沉默,疑似机器人挂了;要回一句「暂不支持该消息类型」,但断线
//!   重投 / 用户连发时不能每张图都回一条。
//! - @机器人 剥完占位符只剩空白(任务:空文本拦截):要回一句引导,
//!   同样不能连刷。
//!
//! 冷却门是进程内共享的静态表(与 `mod.rs` 的 `WARN_THROTTLE` 同款
//! 理由:渠道实例 v1 唯一,跨渠道同提示合并冷却也无害);纯判定函数
//! 注入 map / now 供离线单测。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::llm::locale::Locale;

/// 提示冷却窗口:同 scope 5 分钟内只放行一次。
pub const NOTICE_COOLDOWN: Duration = Duration::from_secs(5 * 60);

/// 冷却表防御性封顶:scope 含 chat_id 与消息类型,异常 churn 时
/// 整表清零重计(防内存无界增长,窗口语义近似保留)。
const NOTICE_GATE_CAP: usize = 128;

static NOTICE_GATE: std::sync::LazyLock<parking_lot::Mutex<HashMap<String, Instant>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

/// 节流纯判定(注入 now / window 可单测,照 `warn_throttle_should_fire`
/// 先例):同 scope 窗口内只放行第一次,窗口过后再放行。
pub(crate) fn notice_gate_should_fire(
    map: &mut HashMap<String, Instant>,
    scope: &str,
    now: Instant,
    window: Duration,
) -> bool {
    match map.get(scope) {
        Some(t) if now.duration_since(*t) < window => false,
        _ => {
            if !map.contains_key(scope) && map.len() >= NOTICE_GATE_CAP {
                map.clear();
            }
            map.insert(scope.to_string(), now);
            true
        }
    }
}

/// 冷却判定 + 登记:返回 true = 本次应发提示(窗口内首次)。
///
/// `scope` 由调用方组装,建议含渠道与 chat(如 `feishu:oc_x:image` /
/// `wecom:u1:empty`)—— 不同 chat / 不同类型各自独立冷却。
pub fn notice_cooldown_ok(scope: &str) -> bool {
    let mut map = NOTICE_GATE.lock();
    notice_gate_should_fire(&mut map, scope, Instant::now(), NOTICE_COOLDOWN)
}

/// 「不支持的消息类型」提示文案(zh/en,与出站既有双语惯例一致)。
pub fn unsupported_type_hint(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "暂不支持该消息类型,请发送文字消息。"
    } else {
        "This message type is not supported yet — please send plain text."
    }
}

/// 空文本(@机器人 后无正文)的引导文案(zh/en)。
pub fn empty_text_hint(locale: Locale) -> &'static str {
    if locale.is_zh() {
        "请问有什么可以帮你?"
    } else {
        "How can I help you?"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 冷却门本体:窗口内同 scope 只放行一次;不同 scope 互不影响;
    /// 窗口过后再放行。
    #[test]
    fn notice_gate_fires_once_per_window() {
        let mut map = HashMap::new();
        let t0 = Instant::now();
        let w = Duration::from_secs(300);
        assert!(notice_gate_should_fire(
            &mut map,
            "feishu:oc_1:image",
            t0,
            w
        ));
        assert!(!notice_gate_should_fire(
            &mut map,
            "feishu:oc_1:image",
            t0 + Duration::from_secs(60),
            w
        ));
        // 同 chat 不同类型独立冷却。
        assert!(notice_gate_should_fire(
            &mut map,
            "feishu:oc_1:file",
            t0 + Duration::from_secs(60),
            w
        ));
        // 窗口过后同 scope 再放行(复发是新事件)。
        assert!(notice_gate_should_fire(
            &mut map,
            "feishu:oc_1:image",
            t0 + Duration::from_secs(301),
            w
        ));
    }

    /// 防御性封顶:scope 数量超 cap 时整表清零重计,内存有硬上限。
    #[test]
    fn notice_gate_caps_map_growth() {
        let mut map = HashMap::new();
        let t0 = Instant::now();
        let w = Duration::from_secs(300);
        for i in 0..NOTICE_GATE_CAP {
            assert!(notice_gate_should_fire(&mut map, &format!("s{i}"), t0, w));
        }
        assert_eq!(map.len(), NOTICE_GATE_CAP);
        assert!(notice_gate_should_fire(&mut map, "overflow", t0, w));
        assert_eq!(map.len(), 1, "超限后整表清零只留新 scope");
    }

    /// 文案双语契约(zh 默认,en 不混中文)。
    #[test]
    fn hint_texts_follow_locale() {
        assert!(unsupported_type_hint(Locale::ZhCn).contains("文字"));
        assert!(unsupported_type_hint(Locale::En).contains("plain text"));
        assert!(empty_text_hint(Locale::ZhCn).contains("帮你"));
        assert!(!empty_text_hint(Locale::En).contains("帮你"));
    }
}
