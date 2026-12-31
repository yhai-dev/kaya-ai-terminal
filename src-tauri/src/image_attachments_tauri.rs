//! 图片临时落盘命令壳(2026-10-02,粘贴图片 P2 / Task 9)。
//!
//! 实现全在 `kaya_core::attachments`(0o600 原子写 + 会话目录管理 +
//! session_id 白名单校验);这里只做参数解析 + home 解析 + spawn_blocking
//! (与 history_tauri.rs 同款:磁盘 IO 不上主线程)。
//!
//! Wire 形状:顶层参数 camelCase(tauri-macros 默认映射,与
//! `model_library::agents_model_bind` 同文件惯例)——
//! `image_attachments_stage(chatSessionId, images)`;images 条目字段
//! snake_case(复用 llm_commands::ImageArgs,无 serde rename)。
//! 落盘:`~/.kaya/tmp-images/<chat_session_id>/img_<uuid>.<ext>`。

use kaya_core::llm::types::ImageAttachment;

use crate::llm_commands::ImageArgs;

fn resolve_home() -> Result<std::path::PathBuf, String> {
    kaya_core::pty::get_home_dir()
        .ok_or_else(|| "无法解析 home 目录(HOME/USERPROFILE 均未设置)".to_string())
}

/// 发送前把本条消息的图片落盘,返回各图绝对路径(与 images 同序)。
/// 失败(非法 session_id / 坏 base64 / 未知 mime / 磁盘错误)整体 Err —
/// 前端 runAgent catch 后不带 path 继续发送,不阻断 LLM 回合。
#[tauri::command]
pub async fn image_attachments_stage(
    chat_session_id: String,
    images: Vec<ImageArgs>,
) -> Result<Vec<String>, String> {
    tokio::task::spawn_blocking(move || {
        let home = resolve_home()?;
        let imgs: Vec<ImageAttachment> = images
            .into_iter()
            .map(|i| ImageAttachment {
                mime: i.mime,
                data_base64: i.data_base64,
            })
            .collect();
        kaya_core::attachments::stage_images(&home, &chat_session_id, &imgs)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("image_attachments_stage join error: {e}"))?
}

/// `/new` 边界:删除旧会话的临时图片目录(幂等,前端 fire-and-forget)。
#[tauri::command]
pub async fn image_attachments_cleanup(chat_session_id: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let home = resolve_home()?;
        kaya_core::attachments::cleanup_session(&home, &chat_session_id).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("image_attachments_cleanup join error: {e}"))?
}

/// boot 清扫:删除整个 tmp-images 根(R6:图片不跨进程存活,最迟下次
/// 启动清除;app 关闭不保证删,boot 兜底)。幂等,前端 fire-and-forget。
#[tauri::command]
pub async fn image_attachments_sweep() -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let home = resolve_home()?;
        kaya_core::attachments::sweep_all(&home).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("image_attachments_sweep join error: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HOME_LOCK;

    // HOME 重定向 guard:与 history_tauri::tests 同款(双钉 USERPROFILE,
    // 共享 crate::HOME_LOCK 串行化全 crate 的 HOME 变更)。
    struct HomeGuard {
        previous: Option<String>,
        previous_userprofile: Option<String>,
        tmp: std::path::PathBuf,
    }

    impl HomeGuard {
        fn new() -> Self {
            let tmp =
                std::env::temp_dir().join(format!("kaya-img-attach-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&tmp).unwrap();
            let previous = std::env::var("HOME").ok();
            std::env::set_var("HOME", &tmp);
            let previous_userprofile = std::env::var("USERPROFILE").ok();
            std::env::set_var("USERPROFILE", &tmp);
            Self {
                previous,
                previous_userprofile,
                tmp,
            }
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match &self.previous_userprofile {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
            let _ = std::fs::remove_dir_all(&self.tmp);
        }
    }

    fn img(b64: &str) -> ImageArgs {
        ImageArgs {
            mime: "image/png".into(),
            data_base64: b64.into(),
        }
    }

    #[tokio::test]
    async fn stage_cleanup_sweep_roundtrip() {
        let _lock = HOME_LOCK.lock();
        let home = HomeGuard::new();

        let paths = image_attachments_stage("sess_1".into(), vec![img("QUJD"), img("REVG")])
            .await
            .expect("stage must succeed");
        assert_eq!(paths.len(), 2);
        // 平台无关断言:Windows 下分隔符是 \,contains("a/b/") 恒假。
        // 用 Path::starts_with 按路径组件比较。
        let expect_dir = home.tmp.join(".kaya").join("tmp-images").join("sess_1");
        assert!(
            std::path::Path::new(&paths[0]).starts_with(&expect_dir),
            "{} 必须落在 {:?} 下",
            paths[0],
            expect_dir
        );
        for p in &paths {
            assert!(std::path::Path::new(p).exists(), "{p} 必须存在");
        }

        image_attachments_cleanup("sess_1".into())
            .await
            .expect("cleanup must succeed");
        assert!(!std::path::Path::new(&paths[0]).exists());

        // 再落一次 + sweep 清根。
        image_attachments_stage("sess_2".into(), vec![img("QUJD")])
            .await
            .expect("stage again");
        image_attachments_sweep().await.expect("sweep must succeed");
        assert!(!home.tmp.join(".kaya").join("tmp-images").exists());
    }

    #[tokio::test]
    async fn stage_rejects_path_escape_session_id() {
        let _lock = HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let r = image_attachments_stage("../evil".into(), vec![img("QUJD")]).await;
        assert!(r.is_err(), "路径逃逸必须 fail-closed");
        assert!(r.unwrap_err().contains("chat_session_id"));
    }
}
