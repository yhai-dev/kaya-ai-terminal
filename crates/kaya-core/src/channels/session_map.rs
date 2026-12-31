//! IM channel 会话映射(spec: docs/superpowers/specs/2026-08-21-im-channels-design.md)。
//!
//! IM chat_id → kaya 会话 id 的持久化映射:同一条 IM 群聊/单聊的
//! 消息要路由到同一个 kaya 会话,进程重启后映射不能丢。内存持有
//! `BTreeMap`,落盘由调用方显式触发 `flush`(原子写:tmp + rename,
//! 0o600,照 `llm/conversation.rs::write_conv_file` 的 round-119
//! 惯例)。

use std::collections::BTreeMap;
use std::path::PathBuf;

/// chat_id → 会话 id 映射。`load` 读 JSON(文件不存在 = 空表),
/// `put` 只更新内存,`flush` 原子落盘。
pub struct SessionMap {
    path: PathBuf,
    entries: BTreeMap<String, String>,
}

impl SessionMap {
    /// 从 `path` 加载映射;文件不存在或内容损坏时返回空表
    /// (损坏视为可丢弃缓存,不阻塞 IM 消息处理 —— 下次 flush
    /// 会用新表整体覆盖)。
    pub async fn load(path: PathBuf) -> Self {
        let read_path = path.clone();
        let entries = tokio::task::spawn_blocking(move || -> BTreeMap<String, String> {
            match std::fs::read(&read_path) {
                Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
                Err(_) => BTreeMap::new(),
            }
        })
        .await
        .unwrap_or_default();
        Self { path, entries }
    }

    /// 查映射(键为 `session_key` 产出的「渠道:chat_id」复合键)。
    pub fn get(&self, key: &str) -> Option<String> {
        self.entries.get(key).cloned()
    }

    /// 写/覆盖映射,仅更新内存;持久化需随后调 `flush`。
    pub fn put(&mut self, key: &str, session_id: String) {
        self.entries.insert(key.to_string(), session_id);
    }

    /// 删除一条映射(2026-09-05,镜像迁移用):迁移绑定到新 chat 时
    /// 删掉旧 chat 的条目,避免新旧两个 chat 并入同一 conv。
    /// `key` 是 `session_key` 产出的「渠道:chat_id」复合键(与
    /// `get` / `put` 同约定);返回被删的会话 id(不存在则 None)。
    /// 仅更新内存;持久化需随后调 `flush`。
    pub fn remove(&mut self, key: &str) -> Option<String> {
        self.entries.remove(key)
    }

    /// 全部已映射 conv_id(stop 时按它定向 abort,避免误杀桌面 turn)。
    /// 注意:镜像绑定会把桌面 conv_id 也写进本表(channel_tauri.rs
    /// mirror_on_turn_start),这些条目由调用方(stop_inner 的
    /// mirror_convs 集合,2026-08-23 review Fix)负责跳过,本方法
    /// 只做无差别收集。
    pub fn conv_ids(&self) -> Vec<String> {
        self.entries.values().cloned().collect()
    }

    /// 该渠道 kind 下恰好一条映射时返回那条 key,否则 None(2026-08-22
    /// 镜像初始化:唯一 chat 直接视为当前镜像目标;多条则无法断定,等
    /// 下一条入站消息再定,见 channel_tauri.rs channel_start)。
    /// review 修复(Fix 1):按 `kind:` 前缀过滤 —— sessions.json 里
    /// 另一渠道(如 `wecom:user1`)的残留条目不算数,否则飞书渠道
    /// 启动时会把企微 chat 初始化成 last_chat,镜像内容错投到别的平台。
    pub fn sole_key(&self, kind: &str) -> Option<String> {
        let prefix = format!("{kind}:");
        let mut hits = self.entries.keys().filter(|k| k.starts_with(&prefix));
        match hits.next() {
            Some(only) if hits.next().is_none() => Some(only.clone()),
            _ => None,
        }
    }

    /// 该渠道 kind 前缀下全部已映射 conv_id(2026-09-15,远程访问 1-D):
    /// remote / peer 与 IM 共用同一张 sessions.json,remote_disable 的定向
    /// abort 只能杀 `remote:` / `peer:` 前缀的 conv —— `conv_ids()` 无差别
    /// 收集会把飞书 / 企微的在途 turn 一起误杀,故按前缀过滤(与
    /// `sole_key` 同款口径)。
    pub fn conv_ids_for(&self, kind: &str) -> Vec<String> {
        let prefix = format!("{kind}:");
        self.entries
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .map(|(_, v)| v.clone())
            .collect()
    }

    /// 反向查找:conv_id → 「渠道:chat_id」复合键(Task 7 迁移/主动
    /// 通知按会话找回 IM chat)。values 扫描,每 chat 一条的表量级下
    /// 无需反向索引。
    pub fn find_chat_for_conv(&self, conv_id: &str) -> Option<String> {
        self.entries
            .iter()
            .find(|(_, v)| v.as_str() == conv_id)
            .map(|(k, _)| k.clone())
    }

    /// 原子落盘:先写 `<path>.tmp`(0o600 创建 + fsync),再 rename
    /// 覆盖目标 —— 崩溃不会留下半截 JSON。
    pub async fn flush(&self) -> Result<(), String> {
        let path = self.path.clone();
        let json = serde_json::to_string_pretty(&self.entries).map_err(|e| e.to_string())?;
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let tmp = path.with_extension("json.tmp");
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).truncate(true).write(true);
            // 隐私惯例(round-119):会话映射含 IM chat_id 与会话 id 的
            // 对应关系,创建时必须 0o600 —— umask 默认 0644 会让同机
            // 其它用户可读。rename 保留 inode,tmp 的 mode 即最终 mode。
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp).map_err(|e| e.to_string())?;
            // mode() 只管新建;崩溃残留的同名旧 tmp 可能是 0644,
            // truncate 复用前顺手收紧既有 inode 权限。
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let m = f.metadata().map_err(|e| e.to_string())?;
                if m.permissions().mode() & 0o777 != 0o600 {
                    let mut perms = m.permissions();
                    perms.set_mode(0o600);
                    std::fs::set_permissions(&tmp, perms).map_err(|e| e.to_string())?;
                }
            }
            use std::io::Write;
            f.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
            drop(f);
            std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
            Ok(())
        })
        .await
        .map_err(|e| format!("session_map spawn_blocking join error: {e}"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// happy path:put → flush → 重新 load 能读回;未写入的 key 返回 None。
    ///
    /// 用 `tempfile::tempdir()` 隔离 fs 副作用,不污染用户 ~/.kaya
    /// (照 audit/io.rs 测试 pattern)。
    #[tokio::test]
    async fn session_map_roundtrip_and_missing_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut m = SessionMap::load(path.clone()).await;
        assert!(m.get("feishu:ou_x").is_none());
        m.put("feishu:ou_x", "c_123".into());
        m.flush().await.unwrap();
        let m2 = SessionMap::load(path).await;
        assert_eq!(m2.get("feishu:ou_x").as_deref(), Some("c_123"));
    }

    /// 文件不存在 → load 得空表,不报错(IM 消息处理不该被冷启动阻塞)。
    #[tokio::test]
    async fn load_missing_file_yields_empty_map() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("sessions.json");
        let m = SessionMap::load(path).await;
        assert!(m.get("wecom:wr_1").is_none());
    }

    /// put 不落盘:flush 前磁盘上没有文件 —— 落盘时机由调用方控制。
    #[tokio::test]
    async fn put_does_not_touch_disk_until_flush() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut m = SessionMap::load(path.clone()).await;
        m.put("feishu:ou_x", "c_1".into());
        assert!(!path.exists(), "flush 前不应有落盘文件");
    }

    /// conv_ids 收集全部已映射会话 id(stop_inner 定向 abort 的数据源):
    /// 空表返回空 vec,put 后按值收集、不含 key。
    #[tokio::test]
    async fn conv_ids_collects_all_mapped_session_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut m = SessionMap::load(path).await;
        assert!(m.conv_ids().is_empty());
        m.put("feishu:ou_a", "c_1".into());
        m.put("wecom:wr_1", "c_2".into());
        let mut ids = m.conv_ids();
        ids.sort();
        assert_eq!(ids, vec!["c_1".to_string(), "c_2".to_string()]);
    }

    /// conv_ids_for(2026-09-15,远程 1-D):按渠道前缀过滤收集 conv_id —
    /// 与 IM 共用一张表时,remote 的定向 abort 不会误收 feishu/wecom 的
    /// conv;空前缀匹配(裸 key 不带「:」)不会被误收。
    #[tokio::test]
    async fn conv_ids_for_filters_by_kind_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = SessionMap::load(dir.path().join("sessions.json")).await;
        assert!(m.conv_ids_for("remote").is_empty());
        m.put("remote:conv-a", "conv-a".into());
        m.put("remote:conv-b", "conv-b".into());
        m.put("feishu:oc_a", "c_im".into());
        m.put("wecom:wr_1", "c_im2".into());
        let mut ids = m.conv_ids_for("remote");
        ids.sort();
        assert_eq!(ids, vec!["conv-a".to_string(), "conv-b".to_string()]);
        assert_eq!(m.conv_ids_for("feishu"), vec!["c_im".to_string()]);
        assert!(m.conv_ids_for("nonexistent").is_empty());
    }

    /// 反向查找:conv_id → chat 复合键;未命中返回 None。
    #[tokio::test]
    async fn find_chat_for_conv_reverse_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = SessionMap::load(dir.path().join("sessions.json")).await;
        map.put("feishu:oc_a", "c_1".into());
        map.put("feishu:oc_b", "c_2".into());
        assert_eq!(
            map.find_chat_for_conv("c_2").as_deref(),
            Some("feishu:oc_b")
        );
        assert_eq!(map.find_chat_for_conv("c_nope"), None);
    }

    /// sole_key(镜像初始化):空表/多条 → None,恰好一条 → 那条 key。
    #[tokio::test]
    async fn sole_key_only_when_exactly_one_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = SessionMap::load(dir.path().join("sessions.json")).await;
        assert_eq!(map.sole_key("feishu"), None);
        map.put("feishu:oc_a", "c_1".into());
        assert_eq!(map.sole_key("feishu").as_deref(), Some("feishu:oc_a"));
        map.put("wecom:wr_1", "c_2".into());
        // 异渠道条目不算数(Fix 1):仍返回唯一的飞书 key。
        assert_eq!(map.sole_key("feishu").as_deref(), Some("feishu:oc_a"));
        assert_eq!(map.sole_key("wecom").as_deref(), Some("wecom:wr_1"));
    }

    /// 回归锁(review Fix 1):sessions.json 只有一条**异渠道**残留
    /// 条目时,本渠道不得拿到 sole key —— 否则镜像 last_chat 会初始
    /// 化到别的平台的 chat。
    #[tokio::test]
    async fn sole_key_of_other_kind_is_not_returned() {
        let dir = tempfile::tempdir().unwrap();
        let mut map = SessionMap::load(dir.path().join("sessions.json")).await;
        map.put("wecom:user1", "c_stale".into());
        assert_eq!(map.sole_key("feishu"), None);
        assert_eq!(map.sole_key("wecom").as_deref(), Some("wecom:user1"));
    }

    /// 2026-09-15 Phase 0-A(远程控制):sessions.json 混入 remote
    /// 条目(spec §4.4:远程会话与 IM 落同一张表)后,feishu 的
    /// sole_key 镜像启发式不受污染 —— 前缀过滤是 `sole_key` 的既有
    /// 语义,对新 kind 天然通用;remote 自己的 sole_key 同样成立。
    /// 顺带锁 remote key 的 put → flush → load roundtrip。
    #[tokio::test]
    async fn sole_key_with_remote_entries_does_not_pollute_feishu() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut map = SessionMap::load(path.clone()).await;
        map.put("feishu:oc_a", "c_1".into());
        map.put("remote:dev_session_1", "c_2".into());
        // 远程条目不算数:飞书镜像启发式仍返回唯一的飞书 key。
        assert_eq!(map.sole_key("feishu").as_deref(), Some("feishu:oc_a"));
        assert_eq!(
            map.sole_key("remote").as_deref(),
            Some("remote:dev_session_1")
        );
        // remote 条目多于一条时 remote 侧启发式同样失效(多条无法
        // 断定,等下一条入站消息再定 —— 与 IM 同语义)。
        map.put("remote:dev_session_2", "c_3".into());
        assert_eq!(map.sole_key("remote"), None);
        assert_eq!(map.sole_key("feishu").as_deref(), Some("feishu:oc_a"));

        // roundtrip:remote key 随 flush 落盘、重新 load 读回。
        map.flush().await.unwrap();
        let m2 = SessionMap::load(path).await;
        assert_eq!(
            m2.get("remote:dev_session_1").as_deref(),
            Some("c_2"),
            "remote 复合键必须能落盘读回(与 IM key 同表)"
        );
    }

    /// 隐私回归锁(0o600):sessions.json 含 IM chat_id ↔ 会话 id 映射,
    /// 创建即必须 owner-only,不允许 umask 放宽成 0644。
    /// unix-only:权限位语义是 unix 的(Windows 移植 Phase 0, 2026-08-24)。
    #[cfg(unix)]
    #[tokio::test]
    async fn flushed_file_is_owner_only_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut m = SessionMap::load(path.clone()).await;
        m.put("feishu:ou_x", "c_1".into());
        m.flush().await.unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "sessions.json 必须 0o600,got {mode:o}");
    }

    /// flush 是整体覆盖语义:第二次 put + flush 后,旧值被新表替换。
    #[tokio::test]
    async fn flush_overwrites_previous_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut m = SessionMap::load(path.clone()).await;
        m.put("feishu:ou_a", "c_1".into());
        m.flush().await.unwrap();
        m.put("feishu:ou_a", "c_2".into());
        m.put("feishu:ou_b", "c_3".into());
        m.flush().await.unwrap();
        let m2 = SessionMap::load(path).await;
        assert_eq!(m2.get("feishu:ou_a").as_deref(), Some("c_2"));
        assert_eq!(m2.get("feishu:ou_b").as_deref(), Some("c_3"));
    }

    /// remove(2026-09-05,镜像迁移用):删掉旧 chat 的映射并返回会话
    /// id;删不存在的 key 返回 None;remove + flush 后重新 load 读不回。
    #[tokio::test]
    async fn remove_drops_entry_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut m = SessionMap::load(path.clone()).await;
        m.put("feishu:oc_old", "c_1".into());
        m.put("feishu:oc_new", "c_1".into());
        assert_eq!(m.remove("feishu:oc_old").as_deref(), Some("c_1"));
        assert!(m.remove("feishu:oc_missing").is_none());
        assert!(m.get("feishu:oc_old").is_none());
        // 反向查找不得再解析到旧 chat(两 chat 并入同一 conv 的源头)。
        assert_eq!(
            m.find_chat_for_conv("c_1").as_deref(),
            Some("feishu:oc_new")
        );
        m.flush().await.unwrap();
        let m2 = SessionMap::load(path).await;
        assert!(
            m2.get("feishu:oc_old").is_none(),
            "remove 必须随 flush 落盘"
        );
        assert_eq!(m2.get("feishu:oc_new").as_deref(), Some("c_1"));
    }
}
