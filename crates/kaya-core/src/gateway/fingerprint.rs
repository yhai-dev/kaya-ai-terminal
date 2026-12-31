//! 会话指纹(2026-10-20 批次一,spec §4.4):`$KAYA_SESSION_FINGERPRINT`
//! 哨兵的请求期求值。语义照 CC Switch `proxy/forwarder.rs:74-98` 并适配
//! kaya 管线:求值输入是**令牌化之后**的出站 body(令牌内容寻址 HMAC,
//! 同内容同令牌,指纹天然稳定,且真值不出哈希)。

use sha2::{Digest, Sha256};

#[cfg(test)]
thread_local! {
    pub(super) static FINGERPRINT_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 动态哨兵:extra_headers 值等于它时请求期求值(库 / overlay 预填形态)。
pub const SESSION_FINGERPRINT_SENTINEL: &str = "$KAYA_SESSION_FINGERPRINT";

/// 递归剥除 `cache_control`(CC Switch 同款:缓存断点标注不影响会话身份)。
fn strip_cache_control(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(map) => {
            map.remove("cache_control");
            for child in map.values_mut() {
                strip_cache_control(child);
            }
        }
        serde_json::Value::Array(items) => {
            for child in items {
                strip_cache_control(child);
            }
        }
        _ => {}
    }
}

// serde_json 的 IgnoredAny 会跳过普通 Value 解析中的部分校验（包括递归深度）。
// 用 deserialize_any 递归消费无关字段，保留完整 JSON 校验但不构造其 Value。
struct Discard;

macro_rules! discard_scalars {
    () => {
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(Self::Value::default())
        }
        fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(Self::Value::default())
        }
        fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(Self::Value::default())
        }
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(Self::Value::default())
        }
        fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok(Self::Value::default())
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Self::Value::default())
        }
    };
}

impl<'de> serde::de::DeserializeSeed<'de> for Discard {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
        de.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for Discard {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON value")
    }
    discard_scalars!();
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element_seed(Discard)?.is_some() {}
        Ok(())
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while map.next_key::<String>()?.is_some() {
            map.next_value_seed(Discard)?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Projection {
    // Option 外层表示字段存在，Value::Null 仍参与指纹。
    system: Option<serde_json::Value>,
    user: Option<serde_json::Value>,
}

struct Root;
impl<'de> serde::de::Visitor<'de> for Root {
    type Value = Projection;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON value")
    }
    discard_scalars!();
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, seq: A) -> Result<Projection, A::Error> {
        serde::de::Visitor::visit_seq(Discard, seq)?;
        Ok(Projection::default())
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Projection, A::Error> {
        let mut result = Projection::default();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "system" => {
                    result.system = None;
                    result.system = Some(map.next_value()?);
                }
                "messages" => {
                    result.user = None;
                    result.user = map.next_value_seed(Messages)?;
                }
                _ => map.next_value_seed(Discard)?,
            }
        }
        Ok(result)
    }
}

struct Messages;
impl<'de> serde::de::DeserializeSeed<'de> for Messages {
    type Value = Option<serde_json::Value>;
    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_any(self)
    }
}
impl<'de> serde::de::Visitor<'de> for Messages {
    type Value = Option<serde_json::Value>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON value")
    }
    discard_scalars!();
    fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        serde::de::Visitor::visit_map(Discard, map)?;
        Ok(None)
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut first_user = None;
        while first_user.is_none() {
            let Some(message) = seq.next_element::<serde_json::Value>()? else {
                return Ok(None);
            };
            if message.get("role").and_then(|r| r.as_str()) == Some("user") {
                first_user = Some(message);
            }
        }
        while seq.next_element_seed(Discard)?.is_some() {}
        Ok(first_user)
    }
}

struct HashWriter<'a>(&'a mut Sha256);
impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// system + 首条 user 消息 → `kaya-<sha256 前 32 hex>`；无匹配字段或
/// 非法 JSON → None。仅保留 system 与首条 user（查找期间最多一条消息），
/// 对重复字段保留最后一次；序列化直接写入哈希，不分配完整字符串。
pub fn conversation_fingerprint(body: &[u8]) -> Option<String> {
    use serde::Deserializer as _;
    #[cfg(test)]
    FINGERPRINT_PARSES.with(|count| count.set(count.get() + 1));
    let mut de = serde_json::Deserializer::from_slice(body);
    let mut projection = de.deserialize_any(Root).ok()?;
    de.end().ok()?;
    let mut hasher = Sha256::new();
    let mut fed = false;
    for value in [&mut projection.system, &mut projection.user]
        .into_iter()
        .flatten()
    {
        strip_cache_control(value);
        serde_json::to_writer(HashWriter(&mut hasher), value).ok()?;
        fed = true;
    }
    if !fed {
        return None;
    }
    let digest = format!("{:x}", hasher.finalize());
    Some(format!("kaya-{}", &digest[..32]))
}

/// extra_headers 单条值的求值:哨兵 → 指纹(无可用消息回落路由级
/// `session_fallback`,再缺 → None 跳过该头);其余 → 字面值原样。
///
/// 即时版(每条头各算一次指纹)。生产 resolver 用下面的
/// [`resolve_extra_header_value_cached`];本函数保留为语义基准与单测入口。
pub fn resolve_extra_header_value(
    template: &str,
    body: &[u8],
    session_fallback: Option<&str>,
) -> Option<String> {
    let fp = if template == SESSION_FINGERPRINT_SENTINEL {
        conversation_fingerprint(body)
    } else {
        None
    };
    resolve_with_fingerprint(template, fp, session_fallback)
}

/// 惰性求值版(2026-10-22):语义与 [`resolve_extra_header_value`] **逐字
/// 相同**,只是把指纹计算交给调用方的缓存 —— 同一份 body 上可能挂着多条
/// 哨兵头或被 401 重放,逐次 `serde_json::from_slice` 解析整份 body
/// (上限 64MB)是无谓放大。首次计算流式校验整份出站 JSON。
///
/// 缓存必须是 `OnceLock<Option<String>>`(只在此处填充):body 变了就得换
/// 一个新 cell —— 只有同一份出站 body 的重试才能共用。
///
/// 用 `OnceLock`(Sync)而不是 `cell::OnceCell`:调用方是 axum handler 的
/// `async fn`,resolver 闭包借出的缓存若 `!Sync`,整个 future 就不再 `Send`
/// (编译期即失败)。
pub fn resolve_extra_header_value_cached(
    template: &str,
    body: &[u8],
    session_fallback: Option<&str>,
    fingerprint: &std::sync::OnceLock<Option<String>>,
) -> Option<String> {
    let fp = if template == SESSION_FINGERPRINT_SENTINEL {
        fingerprint
            .get_or_init(|| conversation_fingerprint(body))
            .clone()
    } else {
        // 非哨兵形态不看 body(字面值 / 未知 `$KAYA_` 哨兵),绝不为此白算
        // 一份指纹。
        None
    };
    resolve_with_fingerprint(template, fp, session_fallback)
}

/// 三分支求值本体(指纹由调用方给定):哨兵 → 指纹 → 路由级兜底;
/// 未知 `$KAYA_` 哨兵 → None;其余 → 字面值。
fn resolve_with_fingerprint(
    template: &str,
    fingerprint: Option<String>,
    session_fallback: Option<&str>,
) -> Option<String> {
    if template == SESSION_FINGERPRINT_SENTINEL {
        fingerprint.or_else(|| session_fallback.map(str::to_string))
    } else if template.starts_with("$KAYA_") {
        None // 未知哨兵:跳过,绝不把哨兵字面量发出网关
    } else {
        Some(template.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 完整 Value 是旧实现，作为独立的逐字兼容基准。
    fn reference(body: &[u8]) -> Option<String> {
        let mut root: serde_json::Value = serde_json::from_slice(body).ok()?;
        let mut hash = Sha256::new();
        let mut fed = false;
        if let Some(system) = root.get_mut("system") {
            strip_cache_control(system);
            hash.update(system.to_string().as_bytes());
            fed = true;
        }
        if let Some(user) = root
            .get_mut("messages")
            .and_then(|v| v.as_array_mut())
            .and_then(|ms| {
                ms.iter_mut()
                    .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
            })
        {
            strip_cache_control(user);
            hash.update(user.to_string().as_bytes());
            fed = true;
        }
        if !fed {
            return None;
        }
        let digest = format!("{:x}", hash.finalize());
        Some(format!("kaya-{}", &digest[..32]))
    }

    #[test]
    fn streaming_projection_matches_whole_value_semantics() {
        let cases: &[&[u8]] = &[
            br#"{"system":null}"#,
            br#"{"system":1,"system":null,"messages":[{"role":"user","role":"assistant"},{"role":"user","content":{"cache_control":1,"x":[{"cache_control":2,"a":3}]}}]}"#,
            br#"{"messages":[{"role":"user","content":"old"}],"messages":null,"system":[{"cache_control":{},"x":2}]}"#,
            br#"{"messages":{},"messages":[{"role":"assistant"},{"role":"user","content":1e-5}],"system":{"z":1,"a":2}}"#,
            br#"{"system":"escaped \" \\ \u4e2d","other":{"nested":[1,2,3]}}"#,
            br#"{"system":true,"ignored":1e400}"#,
            br#"{"system":true,"ignored":"\uD800"}"#,
            br#"{"system":true,"ignored":[1,]}"#,
            br#"{"system":true} trailing"#,
            b"{\"system\":true,\"ignored\":\"\xff\"}",
            br#"[1,2,{"system":true}]"#,
        ];
        for input in cases {
            assert_eq!(
                conversation_fingerprint(input),
                reference(input),
                "input: {:?}",
                String::from_utf8_lossy(input)
            );
        }
        // 每组覆盖重复字段和不同字段顺序；预期来自原整树实现。
        let systems = [
            "null",
            "true",
            "{\"b\":2,\"cache_control\":{}}",
            "[1,\"x\"]",
        ];
        let messages = [
            "null",
            "{}",
            "[{\"role\":\"assistant\"},{\"role\":\"user\",\"content\":1}]",
            "[{\"role\":\"user\",\"role\":\"assistant\"},{\"role\":\"user\",\"content\":[{\"cache_control\":1,\"x\":3}]}]",
        ];
        for first_system in systems {
            for last_system in systems {
                for first_messages in messages {
                    for last_messages in messages {
                        let input = format!(
                            "{{\"messages\":{first_messages},\"system\":{first_system},\"messages\":{last_messages},\"system\":{last_system}}}"
                        );
                        assert_eq!(
                            conversation_fingerprint(input.as_bytes()),
                            reference(input.as_bytes()),
                            "{input}"
                        );
                    }
                }
            }
        }
        for depth in [120, 126, 127, 128, 129, 140] {
            let input = format!(
                "{{\"system\":null,\"ignored\":{}0{}}}",
                "[".repeat(depth),
                "]".repeat(depth)
            );
            assert_eq!(
                conversation_fingerprint(input.as_bytes()),
                reference(input.as_bytes()),
                "depth {depth}"
            );
        }
        // 大量被跳过的历史以及很大的无关字段，不改变被选中的消息。
        let large = format!(
            "{{\"unused\":\"{}\",\"messages\":[{},{{\"role\":\"user\",\"content\":\"yes\"}},{}]}}",
            "x".repeat(2_000_000),
            "{\"role\":\"assistant\",\"content\":\"x\"},"
                .repeat(20_000)
                .trim_end_matches(','),
            "{\"role\":\"assistant\"},"
                .repeat(20_000)
                .trim_end_matches(',')
        );
        assert_eq!(
            conversation_fingerprint(large.as_bytes()),
            reference(large.as_bytes())
        );
    }

    #[test]
    fn same_body_same_fingerprint_and_cache_control_inert() {
        let a = br#"{"system":"s","messages":[{"role":"user","content":"hi"}]}"#;
        let b = br#"{"system":"s","messages":[{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]}"#;
        let fa = conversation_fingerprint(a).unwrap();
        assert_eq!(
            fa,
            conversation_fingerprint(b).unwrap(),
            "cache_control 不影响指纹"
        );
        assert!(fa.starts_with("kaya-") && fa.len() == 5 + 32);
        let c = br#"{"system":"other","messages":[{"role":"user","content":"hi"}]}"#;
        assert_ne!(fa, conversation_fingerprint(c).unwrap(), "不同会话不同指纹");
    }

    #[test]
    fn non_chat_body_falls_back_or_skips() {
        assert_eq!(conversation_fingerprint(b"not json"), None);
        assert_eq!(conversation_fingerprint(br#"{"input":"embed"}"#), None);
        // 兜底:路由级稳定随机值
        assert_eq!(
            resolve_extra_header_value(SESSION_FINGERPRINT_SENTINEL, b"not json", Some("kaya-fb1")),
            Some("kaya-fb1".to_string())
        );
        assert_eq!(
            resolve_extra_header_value(SESSION_FINGERPRINT_SENTINEL, b"not json", None),
            None
        );
        assert_eq!(
            resolve_extra_header_value("literal", b"", None),
            Some("literal".to_string())
        );
        assert_eq!(resolve_extra_header_value("$KAYA_UNKNOWN", b"", None), None);
    }

    /// 惰性版与即时版逐字同语义:多条哨兵头共用一次 body 解析(2026-10-22,
    /// 此前 resolver 对每个哨兵头各解析一遍整份 body),非哨兵形态不填缓存。
    #[test]
    fn cached_resolver_matches_eager_and_fills_cache_once() {
        let body = br#"{"system":"s","messages":[{"role":"user","content":"hi"}]}"#;
        let eager = resolve_extra_header_value(SESSION_FINGERPRINT_SENTINEL, body, None);
        let cache: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        let first =
            resolve_extra_header_value_cached(SESSION_FINGERPRINT_SENTINEL, body, None, &cache);
        assert_eq!(first, eager);
        assert!(cache.get().is_some(), "哨兵形态必须填充缓存");
        // 缓存命中路径(第二次哨兵头)返回同一个值,不再解析 body。
        let second = resolve_extra_header_value_cached(
            SESSION_FINGERPRINT_SENTINEL,
            b"not json",
            None,
            &cache,
        );
        assert_eq!(second, eager, "缓存命中后 body 不再参与求值");
    }

    #[test]
    fn cached_resolver_keeps_literal_and_unknown_sentinel_semantics() {
        let cache: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        assert_eq!(
            resolve_extra_header_value_cached("literal", b"junk", None, &cache),
            Some("literal".to_string())
        );
        assert_eq!(
            resolve_extra_header_value_cached("$KAYA_UNKNOWN", b"junk", None, &cache),
            None
        );
        assert!(
            cache.get().is_none(),
            "非哨兵值不得触发 body 解析(64MB 上限下白算一次指纹是纯浪费)"
        );
        // 兜底分支同样走缓存:指纹算不出来 → session_fallback。
        let cache: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        assert_eq!(
            resolve_extra_header_value_cached(
                SESSION_FINGERPRINT_SENTINEL,
                b"not json",
                Some("kaya-fb1"),
                &cache
            ),
            Some("kaya-fb1".to_string())
        );
        assert_eq!(
            cache.get(),
            Some(&None),
            "算不出来也要缓存(None),不重复解析"
        );
    }
}
