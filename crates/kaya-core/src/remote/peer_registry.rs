//! 对端在线状态与协议版本注册表（纯内存，不落盘）。

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;

use super::is_bidi_or_zero_width;
use super::peer_protocol::{is_valid_peer_device_name, PeerHelloV2, PEER_PROTOCOL_VERSION};

/// 对端设备名称结构化清洗。无效或空名回落设备 ID，防止在脱敏前截断或拼接原始内容。
pub fn sanitize_peer_device_name(raw: &str, fallback: &str) -> String {
    if !is_valid_peer_device_name(raw) {
        return fallback.to_owned();
    }
    let cleaned: String = raw.chars().filter(|&c| !is_bidi_or_zero_width(c)).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 对端设备快照（Contract E：`peer_list()` 的 wire 出口）。
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct PeerInfo {
    pub device_id: String,
    pub device_name: String,
    pub online: bool,
    pub protocol_v: Option<u32>,
    pub incompatible_version: bool,
    pub last_seen_ms: i64,
}

#[derive(Clone, Default)]
pub struct PeerRegistry {
    peers: Arc<Mutex<HashMap<String, PeerInfo>>>,
}

impl PeerRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert_hello(&self, device_id: &str, hello: &PeerHelloV2, now_ms: i64) -> String {
        let device_name = sanitize_peer_device_name(&hello.device_name, device_id);
        self.peers.lock().insert(
            device_id.to_owned(),
            PeerInfo {
                device_id: device_id.to_owned(),
                device_name: device_name.clone(),
                online: true,
                protocol_v: Some(hello.protocol_v),
                incompatible_version: hello.protocol_v != PEER_PROTOCOL_VERSION,
                last_seen_ms: now_ms,
            },
        );
        device_name
    }

    /// 收到 `v != 2` 的 peer 信封时登记设备级不兼容标记（保留既有设备名或回落 device_id）。
    pub fn mark_incompatible(&self, device_id: &str, observed_v: u32, now_ms: i64) {
        let mut peers = self.peers.lock();
        let entry = peers
            .entry(device_id.to_owned())
            .or_insert_with(|| PeerInfo {
                device_id: device_id.to_owned(),
                device_name: device_id.to_owned(),
                online: true,
                protocol_v: Some(observed_v),
                incompatible_version: true,
                last_seen_ms: now_ms,
            });
        entry.online = true;
        entry.protocol_v = Some(observed_v);
        entry.incompatible_version = observed_v != PEER_PROTOCOL_VERSION;
        entry.last_seen_ms = now_ms;
    }

    pub fn mark_offline(&self, device_id: &str) {
        if let Some(p) = self.peers.lock().get_mut(device_id) {
            p.online = false;
        }
    }

    /// presence 上线：返回上线前 `online` 状态（`None` = 新登记）。
    pub fn mark_online(&self, device_id: &str, device_name: Option<&str>) -> Option<bool> {
        let mut peers = self.peers.lock();
        let previous = peers.get(device_id).map(|p| p.online);
        let entry = peers
            .entry(device_id.to_owned())
            .or_insert_with(|| PeerInfo {
                device_id: device_id.to_owned(),
                device_name: device_id.to_owned(),
                online: false,
                protocol_v: None,
                incompatible_version: false,
                last_seen_ms: 0,
            });
        if entry.device_name == entry.device_id {
            if let Some(name) = device_name {
                entry.device_name = sanitize_peer_device_name(name, device_id);
            }
        }
        entry.online = true;
        previous
    }

    pub fn mark_all_offline(&self) -> Vec<String> {
        let mut flipped = Vec::new();
        for p in self.peers.lock().values_mut() {
            if p.online {
                p.online = false;
                flipped.push(p.device_id.clone());
            }
        }
        flipped
    }

    /// 登出 / 切换账号时立即清空全部跨机在线登记。
    pub fn clear(&self) {
        self.peers.lock().clear();
    }

    pub fn list(&self) -> Vec<PeerInfo> {
        let mut v: Vec<PeerInfo> = self.peers.lock().values().cloned().collect();
        v.sort_by(|a, b| {
            a.device_name
                .cmp(&b.device_name)
                .then_with(|| a.device_id.cmp(&b.device_id))
        });
        v
    }

    pub fn incompatible_peers(&self) -> Vec<PeerInfo> {
        self.list()
            .into_iter()
            .filter(|p| p.incompatible_version)
            .collect()
    }

    pub fn get(&self, device_id: &str) -> Option<PeerInfo> {
        self.peers.lock().get(device_id).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_hello_presence_incompatible_and_clear() {
        let r = PeerRegistry::new();
        r.upsert_hello(
            "dev-b",
            &PeerHelloV2 {
                device_name: "公司\u{061C}\u{202E} PC".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            1000,
        );
        let b = r.get("dev-b").unwrap();
        assert_eq!(b.device_name, "公司 PC");
        assert_eq!(b.protocol_v, Some(2));
        assert!(!b.incompatible_version);
        assert!(b.online);

        r.mark_offline("dev-b");
        assert!(!r.get("dev-b").unwrap().online);
        assert_eq!(r.mark_online("dev-b", None), Some(false));
        assert!(r.get("dev-b").unwrap().online);

        assert_eq!(r.mark_online("dev-old", Some("Old Mac")), None);
        r.mark_incompatible("dev-old", 1, 2000);
        let old = r.get("dev-old").unwrap();
        assert_eq!(old.protocol_v, Some(1));
        assert!(old.incompatible_version);
        assert_eq!(r.incompatible_peers().len(), 1);

        r.clear();
        assert!(r.list().is_empty());
    }

    #[test]
    fn presence_uses_device_id_for_an_invalid_or_invisible_name() {
        let registry = PeerRegistry::new();
        let overlong = "机".repeat(129);
        registry.mark_online("peer-long", Some(&overlong));
        registry.mark_online("peer-multiline", Some("Studio Mac\nAPI_TOKEN=fixture"));
        registry.mark_online("peer-blank", Some(" \u{061C} "));
        assert_eq!(registry.get("peer-long").unwrap().device_name, "peer-long");
        assert_eq!(
            registry.get("peer-multiline").unwrap().device_name,
            "peer-multiline"
        );
        assert_eq!(
            registry.get("peer-blank").unwrap().device_name,
            "peer-blank"
        );
        assert_eq!(
            registry.mark_online("peer-long", Some("Studio Mac")),
            Some(true)
        );
        assert_eq!(registry.get("peer-long").unwrap().device_name, "Studio Mac");
    }
}
