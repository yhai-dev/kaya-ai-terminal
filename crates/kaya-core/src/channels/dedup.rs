//! msgid 去重缓存(spec: docs/superpowers/specs/2026-08-21-im-channels-design.md)。
//!
//! 用途:飞书 / 企业微信断线重连后可能重复投递同一条消息(同一
//! msgid),不挡住就会触发重复 agent turn。本模块提供有界去重
//! 缓存:`insert_new` 首次见返回 true、重复见返回 false,超容量
//! 淘汰最旧条目。
//!
//! 2026-09-05 review:持久化到 `~/.kaya/channels/dedup.json` ——
//! 此前纯内存 cap 64,进程重启后窗口清零,重启瞬间平台重投的
//! 消息会被当成新消息再跑一轮 turn(IM 侧表现为「回复复读」)。
//! 容量提到 256(覆盖重启后平台重投窗口),启动 `load` 载入,
//! 落盘由调用方触发 `flush`(debounce / 随 sessions flush 同节奏,
//! 见 channel_tauri 的周期 flush task)。原子写走
//! [`super::atomic_write_json_0600`](tmp + rename,0o600)。
//!
//! **本地合成 id 不占窗口**:卡片批准补回合(`grant-resume-*`)与
//! interaction host 注入(`interaction-host-*`)的 msg_id 是进程内
//! 生成的 uuid;让它们入平台去重窗口只会挤占真实 msg_id 的名额
//! (且落盘后永不命中),`insert_new` 对这类 id 直接返回 true 且不登记。

use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::PathBuf;

/// 持久化实例的建议容量(2026-09-05 review:64 → 256,覆盖重启后
/// 平台重投窗口)。调用方(channel_start)以此构造 `MsgIdDedup::load`。
pub const DEDUP_PERSIST_CAP: usize = 256;

/// 本地合成消息 id 前缀(channel_tauri 的 dispatch_grant_resume /
/// interaction host 注入)。
const SYNTHETIC_PREFIXES: &[&str] = &["grant-resume-", "interaction-host-"];

/// 是否本地合成消息 id(天然唯一,不需要判重、不占去重窗口名额)。
pub fn is_synthetic_msg_id(msg_id: &str) -> bool {
    SYNTHETIC_PREFIXES.iter().any(|p| msg_id.starts_with(p))
}

/// 有界 msgid 去重缓存:两平台断线重连后可能重复投递同一
/// msgid,防重复 agent turn。`VecDeque` 保插入序、`HashSet`
/// 做 O(1) 查重;超容量时弹最旧,内存占用有硬上限。
///
/// `path` 为 Some 时支持 `flush` 落盘 / `load` 载入(2026-09-05);
/// `new` 构造的纯内存实例(path=None)`flush` 是 no-op。
pub struct MsgIdDedup {
    cap: usize,
    order: VecDeque<String>,
    seen: HashSet<String>,
    path: Option<PathBuf>,
    /// 自上次 flush 以来是否有新条目(调用方据此跳过无谓 IO)。
    dirty: bool,
}

impl MsgIdDedup {
    /// `cap` 为 0 时退化为「永不记住」——每次都视为首次。
    /// 纯内存实例(不落盘):测试与旧调用点用。
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            order: VecDeque::new(),
            seen: HashSet::new(),
            path: None,
            dirty: false,
        }
    }

    /// 从 `path` 载入持久化去重窗口;文件不存在或内容损坏时返回
    /// 空表(损坏视为可丢弃缓存,同 session_map 的取舍 —— 最坏后果
    /// 是重启重投的消息多跑一轮,不阻塞 IM 消息处理)。超容量条目
    /// 只保留最新的 `cap` 条。
    pub async fn load(path: PathBuf, cap: usize) -> Self {
        let read_path = path.clone();
        let ids = tokio::task::spawn_blocking(move || -> Vec<String> {
            match std::fs::read(&read_path) {
                Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
                Err(_) => Vec::new(),
            }
        })
        .await
        .unwrap_or_default();
        let mut d = Self::new(cap);
        d.path = Some(path);
        // 只保留最新 cap 条(文件可能来自旧版本更大的窗口)。
        let start = ids.len().saturating_sub(cap);
        for id in &ids[start..] {
            if is_synthetic_msg_id(id) {
                continue; // 历史版本可能落过合成 id,载入时丢弃
            }
            if d.seen.insert(id.clone()) {
                d.order.push_back(id.clone());
            }
        }
        d.dirty = false;
        d
    }

    /// 首次见该 msgid 返回 true(调用方应继续处理),重复见返回 false。
    /// 本地合成 id(`grant-resume-*` / `interaction-host-*`)不登记、
    /// 恒 true(天然唯一,见模块头注释)。
    pub fn insert_new(&mut self, msg_id: &str) -> bool {
        if is_synthetic_msg_id(msg_id) {
            return true;
        }
        if !self.seen.insert(msg_id.to_string()) {
            return false;
        }
        self.order.push_back(msg_id.to_string());
        if self.order.len() > self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        self.dirty = true;
        true
    }

    /// 是否有未落盘的新条目(周期 flush task 据此跳过空写)。
    pub fn needs_flush(&self) -> bool {
        self.dirty && self.path.is_some()
    }

    /// 原子落盘(仅持久化实例;纯内存实例 no-op)。成功后清 dirty。
    pub async fn flush(&mut self) -> Result<(), String> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        let json = serde_json::to_string_pretty(&self.order).map_err(|e| e.to_string())?;
        super::atomic_write_json_0600(path, json).await?;
        self.dirty = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_first_true_repeat_false_evicts_oldest() {
        let mut d = MsgIdDedup::new(2);
        assert!(d.insert_new("m1"));
        assert!(!d.insert_new("m1"));
        assert!(d.insert_new("m2"));
        assert!(d.insert_new("m3")); // 挤掉 m1
        assert!(d.insert_new("m1"));
    }

    /// 本地合成 id(卡片批准补回合 / interaction host 注入)不登记、
    /// 恒 true:占窗口名额只会挤掉真实平台 msg_id 的记忆(2026-09-05)。
    #[test]
    fn synthetic_msg_ids_never_consume_window() {
        let mut d = MsgIdDedup::new(1);
        assert!(d.insert_new("grant-resume-abc"));
        assert!(d.insert_new("interaction-host-def"));
        // 合成 id 不占名额:真实 msg_id 仍按容量判重。
        assert!(d.insert_new("om_real_1"));
        assert!(!d.insert_new("om_real_1"));
        // 合成 id 重复到达也放行(它们每次新生成,理论上不会重复;
        // 即便重复也不该被本进程自己的缓存误杀)。
        assert!(d.insert_new("grant-resume-abc"));
        assert_eq!(d.order.len(), 1, "只有真实平台 msg_id 占窗口");
    }

    #[test]
    fn is_synthetic_msg_id_matches_known_prefixes() {
        assert!(is_synthetic_msg_id("grant-resume-0123"));
        assert!(is_synthetic_msg_id("interaction-host-abc"));
        assert!(!is_synthetic_msg_id("om_b1e370"));
        assert!(!is_synthetic_msg_id("MSG1"));
        assert!(!is_synthetic_msg_id("grant-resumefoo")); // 无前缀连字符不算
    }

    #[test]
    fn peer_host_prefix_is_no_longer_synthetic() {
        assert!(!is_synthetic_msg_id(
            "peer-host-00000000-0000-0000-0000-000000000000"
        ));
        assert!(!is_synthetic_msg_id("peer-host"));
    }

    /// 持久化 roundtrip:insert → flush → 重新 load 判重记忆仍在
    /// (重启后平台重投被拦下,2026-09-05 主修复点)。
    #[tokio::test]
    async fn persisted_dedup_survives_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup.json");
        let mut d = MsgIdDedup::load(path.clone(), 256).await;
        assert!(!d.needs_flush(), "空表不需落盘");
        assert!(d.insert_new("om_a"));
        assert!(d.insert_new("om_b"));
        assert!(d.needs_flush());
        d.flush().await.unwrap();
        assert!(!d.needs_flush());

        let mut d2 = MsgIdDedup::load(path, 256).await;
        assert!(!d2.insert_new("om_a"), "重启后重投必须被判重拦下");
        assert!(!d2.insert_new("om_b"));
        assert!(d2.insert_new("om_c"), "新消息不受影响");
    }

    /// 文件不存在 / 内容损坏 → 空表(可丢弃缓存,不阻塞消息处理)。
    #[tokio::test]
    async fn load_missing_or_corrupt_file_yields_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup.json");
        let mut d = MsgIdDedup::load(path.clone(), 16).await;
        assert!(d.insert_new("om_x"));

        std::fs::write(&path, b"not json {{{").unwrap();
        let mut d2 = MsgIdDedup::load(path, 16).await;
        assert!(d2.insert_new("om_x"), "损坏文件 → 空表重记");
    }

    /// 容量硬上限:超出容量只保留最新条目;合成 id 不占名额。
    #[tokio::test]
    async fn load_keeps_newest_cap_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup.json");
        let ids: Vec<String> = (0..10).map(|i| format!("om_{i}")).collect();
        std::fs::write(&path, serde_json::to_string(&ids).unwrap()).unwrap();
        let mut d = MsgIdDedup::load(path, 4).await;
        // 最新 4 条在窗口内(判重拦下;重复 insert 不改变窗口)。
        for i in 6..10 {
            assert!(!d.insert_new(&format!("om_{i}")), "om_{i} 应在窗口内");
        }
        // 最旧的 6 条已被丢弃(最后断言,避免新插入扰动窗口)。
        assert!(d.insert_new("om_0"), "超容量旧条目不载入");
    }

    /// 历史版本可能把合成 id 落了盘:载入时丢弃,不复活进窗口。
    #[tokio::test]
    async fn load_drops_persisted_synthetic_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup.json");
        std::fs::write(
            &path,
            serde_json::to_string(&vec!["grant-resume-x".to_string(), "om_real".to_string()])
                .unwrap(),
        )
        .unwrap();
        let mut d = MsgIdDedup::load(path, 16).await;
        assert_eq!(d.order.len(), 1);
        assert!(!d.insert_new("om_real"));
    }

    /// flush 是 0o600 原子写(隐私惯例:msgid 清单也是用户数据)。
    /// unix-only:权限位语义是 unix 的。
    #[cfg(unix)]
    #[tokio::test]
    async fn flushed_dedup_file_is_owner_only_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup.json");
        let mut d = MsgIdDedup::load(path.clone(), 16).await;
        d.insert_new("om_a");
        d.flush().await.unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "dedup.json 必须 0o600,got {mode:o}");
    }

    /// 纯内存实例(new)flush 是 no-op,不产生文件。
    #[tokio::test]
    async fn in_memory_flush_is_noop() {
        let mut d = MsgIdDedup::new(4);
        d.insert_new("om_a");
        assert!(!d.needs_flush(), "无 path 的实例永远不需落盘");
        d.flush().await.unwrap();
    }

    /// 2026-09-15 Phase 0-A(远程控制):dedup 只认 msg_id 字符串、
    /// 不认渠道 —— 远程入站的 msg_id(命令帧 cmd_id,ULID 形态,
    /// 无平台前缀惯例)与平台 msg_id 同款判重、同款持久化;也不会
    /// 与本地合成前缀(grant-resume-* / interaction-host-*)误撞。
    #[tokio::test]
    async fn remote_msg_ids_dedup_and_persist_like_platform_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedup.json");
        let mut d = MsgIdDedup::load(path.clone(), 256).await;
        let cmd_id = "01J9ZQ8K3M4N5P6Q7R8S9T0V1W"; // ULID 形态
        assert!(d.insert_new(cmd_id), "首见放行");
        assert!(!d.insert_new(cmd_id), "重投(重连 / 多端重发)判重拦下");
        // 与平台 msg_id 共享同一窗口,互不影响。
        assert!(d.insert_new("om_feishu_1"));
        assert!(!d.insert_new(cmd_id));
        // 持久化后重启窗口仍在(远程端断线重投同 cmd_id 不再跑一轮)。
        d.flush().await.unwrap();
        let mut d2 = MsgIdDedup::load(path, 256).await;
        assert!(!d2.insert_new(cmd_id), "重启后重投必须被判重拦下");
        // 远程 cmd_id 不以合成前缀开头,不会被误当成本地合成 id 放行。
        assert!(!is_synthetic_msg_id(cmd_id));
    }
}
