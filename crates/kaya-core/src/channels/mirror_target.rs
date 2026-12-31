//! 仅保存已准入入站确定的镜像目标。会话映射不提供收件人授权。
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// 旧版工作区的 mirror.json 没有渠道身份，不能接续。路径不含账号或凭据明文。
pub fn binding_path(home: &Path, identity: [u8; 32]) -> Option<PathBuf> {
    if !home.is_absolute() {
        return None;
    }
    use std::fmt::Write;
    let mut name = String::from("mirror-v1-");
    for byte in identity {
        write!(name, "{byte:02x}").ok()?;
    }
    let path = crate::agents::agent_host_root(home)
        .join("channels")
        .join(format!("{name}.json"));
    crate::agents::check_agent_host_path(home, &path).ok()?;
    Some(path)
}

/// 落盘 tmp 文件名的进程内单调序号(2026-09-01 评审修复,见
/// save_mirror_chat 注释)。
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(serde::Deserialize)]
struct MirrorFile {
    mirror_chat: Option<String>,
}

/// 读镜像目标 chat_key(「渠道:chat_id」复合键)。文件不存在 / 损坏 /
/// 缺字段 / 空串 → None(可丢弃缓存语义,与 SessionMap::load 一致)。
pub async fn load_mirror_chat(path: &Path) -> Option<String> {
    let read_path: PathBuf = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Option<String> {
        let bytes = std::fs::read(&read_path).ok()?;
        let parsed: MirrorFile = serde_json::from_slice(&bytes).ok()?;
        let key = parsed.mirror_chat?;
        if key.is_empty() {
            None
        } else {
            Some(key)
        }
    })
    .await
    .ok()
    .flatten()
}

/// 原子落盘:先写 `<path>.tmp.<pid>.<seq>`(0o600 创建 + fsync),再
/// rename 覆盖 —— 实现逐行照 `session_map.rs::flush` 的 round-119
/// 隐私惯例。tmp 名带 pid + 进程内单调序号(2026-09-01 评审修复):
/// 并发的两条准入消息各写各的 tmp,rename 天然原子(后者整文件覆盖
/// 前者),消除固定 tmp 名时两写者 truncate 竞争拼接出「短文本 +
/// 长文本尾巴」损坏文件的可能(损坏的 mirror.json 重启恢复即退化
/// 为 None,恰好复发本模块要修的丢绑定 bug)。tmp 恒为新建,OpenOptions
/// 的 mode(0o600) 直接生效(umask 只会更严),无需复用旧 tmp 的
/// 权限收紧兜底;崩溃残留的唯一名 tmp 极少且无害,不做清理。
pub async fn save_mirror_chat(path: &Path, chat_key: &str) -> Result<(), String> {
    let path = path.to_path_buf();
    let json = serde_json::json!({ "mirror_chat": chat_key });
    let text = serde_json::to_string_pretty(&json).map_err(|e| e.to_string())?;
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        if let Some(parent) = path.parent() {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .recursive(true)
                .create(parent)
                .map_err(|e| e.to_string())?;
        }
        let tmp = path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).map_err(|e| e.to_string())?;
        use std::io::Write;
        f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
    .map_err(|e| format!("mirror_target spawn_blocking join error: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// happy path:save → load 读回;未写过的路径 load → None。
    #[tokio::test]
    async fn mirror_chat_roundtrip_and_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mirror.json");
        assert_eq!(load_mirror_chat(&path).await, None);
        save_mirror_chat(&path, "feishu:oc_1").await.unwrap();
        assert_eq!(
            load_mirror_chat(&path).await.as_deref(),
            Some("feishu:oc_1")
        );
    }

    /// 损坏 JSON / 缺字段 / 空串一律 None(视为可丢弃缓存,不阻塞启动)。
    #[tokio::test]
    async fn corrupt_or_empty_content_yields_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mirror.json");
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(load_mirror_chat(&path).await, None);
        std::fs::write(&path, br#"{"other":1}"#).unwrap();
        assert_eq!(load_mirror_chat(&path).await, None);
        std::fs::write(&path, br#"{"mirror_chat":""}"#).unwrap();
        assert_eq!(load_mirror_chat(&path).await, None);
    }

    /// 隐私回归锁(0o600):mirror.json 含 IM chat_id,创建即 owner-only。
    #[cfg(unix)]
    #[tokio::test]
    async fn saved_file_is_owner_only_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mirror.json");
        save_mirror_chat(&path, "feishu:oc_1").await.unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "mirror.json 必须 0o600,got {mode:o}");
    }

    /// 并发落盘不互踩(2026-09-01 评审修复回归锁):16 个 task 用不同
    /// chat_key 并发 save,mirror.json 必须始终是其中之一的完整 JSON
    /// —— 固定 tmp 名时代两写者 truncate 竞争可能拼出损坏文件。
    #[tokio::test]
    async fn concurrent_saves_never_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mirror.json");
        let mut handles = Vec::new();
        for i in 0..16 {
            let p = path.clone();
            handles.push(tokio::spawn(async move {
                save_mirror_chat(&p, &format!("feishu:oc_{i}"))
                    .await
                    .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let loaded = load_mirror_chat(&path)
            .await
            .expect("并发落盘后的 mirror.json 必须可解析");
        assert!(
            loaded.starts_with("feishu:oc_"),
            "落盘结果必须是某个完整 chat_key,got {loaded}"
        );
    }
}
