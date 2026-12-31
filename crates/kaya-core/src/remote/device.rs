//! 本机设备身份与浏览器远程访问开关的持久化实现。
//!
//! 读写统一走独立 `.lock` 跨进程文件锁 + `O_NOFOLLOW` + `fchmod(0o600)` + 原子 `rename`。
//! 文件损坏、格式非法或身份缺失时返回明确 `Err`，绝不静默重铸新 ULID 破坏全网白名单。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::peer_access::{read_file_nofollow, with_file_lock, write_atomic_0600_nofollow};
use super::peer_protocol::is_valid_peer_id;

const DEVICE_LOCK_NAME: &str = "device.lock";

/// `device.json` 磁盘形状。`spa_enabled` 控制浏览器远程访问（SPA），
/// 与跨机协同（`peers.json.enabled`）完全解耦；兼容读取旧字段名 `enabled`。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceIdentity {
    /// 随机 ULID（26 字符 Crockford Base32），首次生成后稳定。
    pub device_id: String,
    /// 展示名（默认主机名，可动态修改）。
    pub device_name: String,
    #[serde(default, alias = "enabled")]
    pub spa_enabled: bool,
}

/// 与跨机准入目录同源。旧工作区的身份和 SPA 开关都不能授权远程访问。
pub fn device_path_for(home: &str) -> PathBuf {
    super::peer_access::access_dir(Path::new(home)).join("device.json")
}

fn parent_dir(path: &Path) -> Result<&Path, String> {
    let dir = path
        .parent()
        .ok_or_else(|| "device.json path missing parent directory".to_owned())?;
    super::peer_access::check_remote_files(
        dir,
        &["device.json", DEVICE_LOCK_NAME, "device.json.tmp"],
    )
    .map_err(|e| e.to_string())?;
    Ok(dir)
}

fn validate_device(dev: &DeviceIdentity) -> Result<(), String> {
    if !is_valid_peer_id(&dev.device_id) {
        return Err("device.json contains invalid device_id".to_owned());
    }
    if dev.device_name.trim().is_empty() || dev.device_name.chars().any(|c| c.is_control()) {
        return Err("device.json contains invalid device_name".to_owned());
    }
    Ok(())
}

fn load_device_unlocked(path: &Path) -> Result<Option<DeviceIdentity>, String> {
    let Some(bytes) =
        read_file_nofollow(path).map_err(|e| format!("读取 device.json 失败: {e}"))?
    else {
        return Ok(None);
    };
    let dev: DeviceIdentity =
        serde_json::from_slice(&bytes).map_err(|e| format!("device.json 解析失败: {e}"))?;
    validate_device(&dev)?;
    Ok(Some(dev))
}

/// 带锁读取设备身份：文件不存在返回 `Ok(None)`，损坏或校验失败返回明确 `Err`（绝不重铸新 ULID）。
pub fn load_device(path: &Path) -> Result<Option<DeviceIdentity>, String> {
    let dir = parent_dir(path)?;
    let locked = with_file_lock(dir, DEVICE_LOCK_NAME, false, false, || {
        load_device_unlocked(path).map_err(std::io::Error::other)
    })
    .map_err(|e| e.to_string())?;
    Ok(locked.flatten())
}

/// 同步原子落盘（供测试与阻塞上下文使用）。
pub fn save_device_blocking(path: &Path, device: &DeviceIdentity) -> Result<(), String> {
    validate_device(device)?;
    let dir = parent_dir(path)?;
    let body = serde_json::to_vec_pretty(device).map_err(|e| e.to_string())?;
    with_file_lock(dir, DEVICE_LOCK_NAME, true, true, || {
        write_atomic_0600_nofollow(path, &body)
    })
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// 带跨进程锁与 `O_NOFOLLOW` + `fchmod(0o600)` + 原子 `rename` 持久化 `device.json`。
pub async fn save_device(path: &Path, device: &DeviceIdentity) -> Result<(), String> {
    let path = path.to_path_buf();
    let device = device.clone();
    tokio::task::spawn_blocking(move || save_device_blocking(&path, &device))
        .await
        .map_err(|e| e.to_string())?
}

/// 共享启动依赖：在单次独占文件锁内检查身份；仅当文件确实不存在时生成新 ULID 并持久化；
/// 文件损坏时明确返回 `Err`，绝不静默覆盖既有配置。
pub async fn ensure_device_at(path: &Path) -> Result<DeviceIdentity, String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let dir = parent_dir(&path)?;
        let out = with_file_lock(
            dir,
            DEVICE_LOCK_NAME,
            true,
            true,
            || match load_device_unlocked(&path) {
                Ok(Some(existing)) => Ok(existing),
                Ok(None) => {
                    let fresh = DeviceIdentity {
                        device_id: new_ulid(),
                        device_name: default_device_name(),
                        spa_enabled: false,
                    };
                    let body = serde_json::to_vec_pretty(&fresh).map_err(std::io::Error::other)?;
                    write_atomic_0600_nofollow(&path, &body)?;
                    Ok(fresh)
                }
                Err(reason) => Err(std::io::Error::new(std::io::ErrorKind::InvalidData, reason)),
            },
        )
        .map_err(|e| e.to_string())?;
        out.ok_or_else(|| "device lock failed without result".to_owned())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 锁内原子读-改-写 `device.json`，防止并发切换 `spa_enabled` 或改名丢失更新。
pub async fn update_device_at<F>(path: &Path, mutate: F) -> Result<DeviceIdentity, String>
where
    F: FnOnce(&mut DeviceIdentity) + Send + 'static,
{
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let dir = parent_dir(&path)?;
        let out = with_file_lock(dir, DEVICE_LOCK_NAME, true, true, || {
            let mut current = match load_device_unlocked(&path) {
                Ok(Some(existing)) => existing,
                Ok(None) => DeviceIdentity {
                    device_id: new_ulid(),
                    device_name: default_device_name(),
                    spa_enabled: false,
                },
                Err(reason) => {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, reason));
                }
            };
            mutate(&mut current);
            validate_device(&current)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
            let body = serde_json::to_vec_pretty(&current).map_err(std::io::Error::other)?;
            write_atomic_0600_nofollow(&path, &body)?;
            Ok(current)
        })
        .map_err(|e| e.to_string())?;
        out.ok_or_else(|| "device update failed without result".to_owned())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 锁内原子读-改-写 `device.json`（同步版）：仅在文件已存在时加载、修改、校验并原子落盘；
/// 文件或父目录不存在时返回 `Ok(None)`，绝不创建 `device.json` 或重铸新 ULID；
/// 文件损坏时返回明确 `Err`。
pub fn update_device_if_exists_blocking<F>(
    path: &Path,
    mutate: F,
) -> Result<Option<DeviceIdentity>, String>
where
    F: FnOnce(&mut DeviceIdentity),
{
    let dir = parent_dir(path)?;
    let out = with_file_lock(dir, DEVICE_LOCK_NAME, true, false, || {
        let Some(mut current) = load_device_unlocked(path)
            .map_err(|reason| std::io::Error::new(std::io::ErrorKind::InvalidData, reason))?
        else {
            return Ok(None);
        };
        let before = current.clone();
        mutate(&mut current);
        validate_device(&current)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        if current != before {
            let body = serde_json::to_vec_pretty(&current).map_err(std::io::Error::other)?;
            write_atomic_0600_nofollow(path, &body)?;
        }
        Ok(Some(current))
    })
    .map_err(|e| e.to_string())?;
    Ok(out.flatten())
}

/// 锁内原子读-改-写 `device.json`：仅在文件已存在时加载、修改、校验并原子落盘；
/// 文件或父目录不存在时返回 `Ok(None)`（绝不创建 `device.json`），文件损坏时返回明确 `Err`。
pub async fn update_device_if_exists_at<F>(
    path: &Path,
    mutate: F,
) -> Result<Option<DeviceIdentity>, String>
where
    F: FnOnce(&mut DeviceIdentity) + Send + 'static,
{
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || update_device_if_exists_blocking(&path, mutate))
        .await
        .map_err(|e| e.to_string())?
}

/// Crockford Base32（ULID 字母表，排除 I/L/O/U）。
pub const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// 随机 ULID（26 字符）：48-bit 毫秒时间戳（10 字符）+ 80-bit 随机数（16 字符）。
pub fn new_ulid() -> String {
    let ms = chrono::Utc::now().timestamp_millis() as u64;
    let mut out = String::with_capacity(26);
    for i in (0..10u32).rev() {
        out.push(CROCKFORD[((ms >> (i * 5)) & 0x1f) as usize] as char);
    }
    let mut rand = [0u8; 16];
    rand.copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    let r = u128::from_be_bytes(rand);
    for i in (0..16u32).rev() {
        out.push(CROCKFORD[((r >> (i * 5)) & 0x1f) as usize] as char);
    }
    out
}

/// 默认设备名：`HOSTNAME` / `COMPUTERNAME` → `hostname` 命令 → 「我的 Mac」。
pub fn default_device_name() -> String {
    fn sanitize(s: &str) -> Option<String> {
        let t = s.trim();
        if t.is_empty() || t.chars().count() > 64 || t.chars().any(|c| c.is_control()) {
            None
        } else {
            Some(t.to_string())
        }
    }
    for key in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(v) = std::env::var(key) {
            if let Some(v) = sanitize(&v) {
                return v;
            }
        }
    }
    if let Ok(out) = std::process::Command::new("hostname").output() {
        if out.status.success() {
            if let Some(v) = sanitize(&String::from_utf8_lossy(&out.stdout)) {
                return v;
            }
        }
    }
    "我的 Mac".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ensure_device_generates_missing_file_then_reuses_it_without_touching_spa_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".kaya/remote/device.json");
        assert!(!path.exists());

        let first = ensure_device_at(&path).await.unwrap();
        assert_eq!(first.device_id.len(), 26);
        assert!(!first.spa_enabled, "首次生成不得启用 SPA");
        assert!(path.is_file(), "缺文件必须立即生成并持久化");

        let second = ensure_device_at(&path).await.unwrap();
        assert_eq!(second, first, "重复加载必须返回同一身份");

        let updated = update_device_at(&path, |d| d.spa_enabled = true)
            .await
            .unwrap();
        assert!(updated.spa_enabled);
        assert_eq!(updated.device_id, first.device_id);

        let third = ensure_device_at(&path).await.unwrap();
        assert_eq!(third, updated);
    }

    #[tokio::test]
    async fn migrates_legacy_enabled_alias_and_fails_loudly_on_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("legacy/device.json");
        std::fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
        std::fs::write(
            &legacy_path,
            r#"{"device_id":"01J9XYZABCDEFGHJKMNPQRSTVW","device_name":"OldMac","enabled":true}"#,
        )
        .unwrap();
        let loaded = load_device(&legacy_path).unwrap().unwrap();
        assert!(loaded.spa_enabled);
        assert_eq!(loaded.device_name, "OldMac");

        let corrupt_path = dir.path().join("corrupt/device.json");
        std::fs::create_dir_all(corrupt_path.parent().unwrap()).unwrap();
        let raw_corrupt = b"{broken json";
        std::fs::write(&corrupt_path, raw_corrupt).unwrap();

        assert!(load_device(&corrupt_path).is_err());
        assert!(
            ensure_device_at(&corrupt_path).await.is_err(),
            "损坏文件绝不能静默重铸新 ULID"
        );
        assert_eq!(
            std::fs::read(&corrupt_path).unwrap(),
            raw_corrupt,
            "损坏文件内容必须原样保留等待人工修复"
        );
    }

    #[tokio::test]
    async fn invalid_device_id_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("device.json");
        std::fs::write(
            &path,
            r#"{"device_id":"../escape","device_name":"Bad","spa_enabled":false}"#,
        )
        .unwrap();
        assert!(load_device(&path).is_err());
        assert!(ensure_device_at(&path).await.is_err());
    }

    #[tokio::test]
    async fn update_device_if_exists_does_not_create_missing_and_updates_existing_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let missing_dir_path = dir.path().join("absent/device.json");
        let missing_res = update_device_if_exists_at(&missing_dir_path, |d| d.spa_enabled = false)
            .await
            .unwrap();
        assert_eq!(missing_res, None);
        assert!(
            !missing_dir_path.exists() && !missing_dir_path.parent().unwrap().exists(),
            "父目录与文件均不存在时不得创建目录或 device.json"
        );

        let empty_dir = dir.path().join("present_empty");
        std::fs::create_dir_all(&empty_dir).unwrap();
        let missing_file_path = empty_dir.join("device.json");
        let missing_file_res =
            update_device_if_exists_at(&missing_file_path, |d| d.spa_enabled = false)
                .await
                .unwrap();
        assert_eq!(missing_file_res, None);
        assert!(
            !missing_file_path.exists(),
            "device.json 不存在时不得创建新文件"
        );

        let created = ensure_device_at(&missing_file_path).await.unwrap();
        let enabled = update_device_if_exists_at(&missing_file_path, |d| d.spa_enabled = true)
            .await
            .unwrap()
            .expect("已存在文件应返回 Some");
        assert!(enabled.spa_enabled);
        assert_eq!(enabled.device_id, created.device_id);
        assert!(
            load_device(&missing_file_path)
                .unwrap()
                .unwrap()
                .spa_enabled
        );

        let disabled = update_device_if_exists_at(&missing_file_path, |d| d.spa_enabled = false)
            .await
            .unwrap()
            .expect("更新已存在文件应返回 Some");
        assert!(!disabled.spa_enabled);
        assert!(
            !load_device(&missing_file_path)
                .unwrap()
                .unwrap()
                .spa_enabled
        );

        // 损坏文件必须返回 Err 且不得覆盖原内容。
        let corrupt_path = dir.path().join("corrupt/device.json");
        std::fs::create_dir_all(corrupt_path.parent().unwrap()).unwrap();
        std::fs::write(&corrupt_path, b"{corrupt").unwrap();
        assert!(
            update_device_if_exists_at(&corrupt_path, |d| d.spa_enabled = false)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&corrupt_path).unwrap(), b"{corrupt");
    }

    #[cfg(unix)]
    #[test]
    fn unix_fifo_on_device_files_fails_promptly_without_wedging_lock() {
        use super::super::peer_access::{make_fifo_for_test, run_prompt_for_test};

        let sample = DeviceIdentity {
            device_id: "01J9XYZABCDEFGHJKMNPQRSTVW".to_string(),
            device_name: "MacMini".to_string(),
            spa_enabled: true,
        };

        // 1) device.json 为无写端 FIFO：load_device / ensure_device_at / update_device_if_exists_blocking / save_device_blocking 均快速失败且保留 FIFO。
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("device.json");
            make_fifo_for_test(&path);

            let p1 = path.clone();
            assert!(
                run_prompt_for_test("load_device(device.json FIFO)", move || {
                    load_device(&p1)
                })
                .is_err()
            );

            let p_ensure = path.clone();
            assert!(
                run_prompt_for_test("ensure_device_at(device.json FIFO)", move || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap()
                        .block_on(ensure_device_at(&p_ensure))
                })
                .is_err()
            );

            let p2 = path.clone();
            assert!(run_prompt_for_test(
                "update_device_if_exists_blocking(device.json FIFO)",
                move || update_device_if_exists_blocking(&p2, |d| d.spa_enabled = false),
            )
            .is_err());

            let p3 = path.clone();
            let s1 = sample.clone();
            assert!(
                run_prompt_for_test("save_device_blocking(device.json FIFO)", move || {
                    save_device_blocking(&p3, &s1)
                })
                .is_err()
            );

            // 移除 FIFO 后配置锁必须立即可用。
            std::fs::remove_file(&path).unwrap();
            let p4 = path.clone();
            let s2 = sample.clone();
            run_prompt_for_test("recover device save after device.json FIFO", move || {
                save_device_blocking(&p4, &s2).unwrap();
                assert_eq!(load_device(&p4).unwrap().unwrap(), s2);
            });
        }

        // 2) device.lock 为 FIFO：load_device 与 save_device_blocking 快速失败；移除后锁立即可用。
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("device.json");
            let lock_path = dir.path().join(DEVICE_LOCK_NAME);
            make_fifo_for_test(&lock_path);

            let p1 = path.clone();
            assert!(
                run_prompt_for_test("load_device(device.lock FIFO)", move || {
                    load_device(&p1)
                })
                .is_err()
            );

            let p2 = path.clone();
            let s1 = sample.clone();
            assert!(
                run_prompt_for_test("save_device_blocking(device.lock FIFO)", move || {
                    save_device_blocking(&p2, &s1)
                })
                .is_err()
            );

            std::fs::remove_file(&lock_path).unwrap();
            let p3 = path.clone();
            let s2 = sample.clone();
            run_prompt_for_test("recover device save after device.lock FIFO", move || {
                save_device_blocking(&p3, &s2).unwrap();
                assert_eq!(load_device(&p3).unwrap().unwrap(), s2);
            });
        }

        // 3) device.json.tmp 为无读端 FIFO：save_device_blocking 快速失败，不破坏已有 device.json，移除后立即可写。
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("device.json");
            save_device_blocking(&path, &sample).unwrap();

            let tmp_path = dir.path().join("device.json.tmp");
            make_fifo_for_test(&tmp_path);

            let mut updated = sample.clone();
            updated.spa_enabled = false;
            let p1 = path.clone();
            let u1 = updated.clone();
            assert!(
                run_prompt_for_test("save_device_blocking(device.json.tmp FIFO)", move || {
                    save_device_blocking(&p1, &u1)
                })
                .is_err()
            );
            assert!(load_device(&path).unwrap().unwrap().spa_enabled);

            std::fs::remove_file(&tmp_path).unwrap();
            let p2 = path.clone();
            let u2 = updated.clone();
            run_prompt_for_test("recover device save after .tmp FIFO", move || {
                save_device_blocking(&p2, &u2).unwrap();
                assert!(!load_device(&p2).unwrap().unwrap().spa_enabled);
            });
        }
    }
}
