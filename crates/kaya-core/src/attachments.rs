//! 聊天图片临时落盘(2026-10-02,粘贴图片 P2 / Task 9,纯逻辑无 Tauri)。
//!
//! 用户粘贴的图片随消息发给 LLM(wire 字段)之外,还要落一份到
//! `~/.kaya/tmp-images/<chat_session_id>/img_<uuid>.<ext>`,供「发送给
//! agent」按钮把**绝对路径**交接给被驾驶的编程 agent(驾驶通道物理上
//! 无法粘贴图片,agent 自行按路径读文件,spec §2.5)。
//!
//! 生命周期(R6「会话结束即消失,最迟下次启动清除」):
//! - 发送时 `stage_images` 落盘(0o600 原子写,复用 memory/store.rs 的
//!   `write_atomic_0600` —— tmp 的 mode 即 rename 后目标的 mode);
//! - `/new` 边界 `cleanup_session` 删当次会话目录;
//! - app boot `sweep_all` 删整个 tmp-images 根(进程崩溃 / 直接退出的
//!   兜底,图片不跨进程存活)。
//!
//! 落在 `~/.kaya/`(trusted root)下,kaya 自己的 LLM 也能按既有
//! trusted-read 规则读这些文件。
//!
//! 安全不变量:chat_session_id 只许 `[a-zA-Z0-9_-]+`,其余一律
//! `io::Error(InvalidInput)` —— 路径逃逸(`..` / `/` / 空串)fail-closed,
//! 命令壳入口来自 IPC,必须当作不可信输入。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::llm::types::ImageAttachment;
use crate::memory::store::write_atomic_0600;

/// 单条消息最多落盘的图片张数。与 src-tauri/src/llm_commands.rs 的
/// `validate_images` 常量 `MAX_IMAGES_PER_MESSAGE` 同值 —— 两处各存一份,
/// 改一侧必须同步另一侧(与「三张命令表两侧同 PR」纪律同精神)。
const MAX_IMAGES_PER_MESSAGE: usize = 4;
/// 单张图片 decoded 体积上限(5MB);用 base64 长度估算(decoded ≈ len*3/4,
/// 前端 canvas 已重编码,估算即可)。与 llm_commands.rs 的 `MAX_IMAGE_BYTES`
/// 同值,对齐义务同上。
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// `~/.kaya/tmp-images` —— 全部聊天临时图片的根目录。
pub fn tmp_images_dir(home: &Path) -> PathBuf {
    home.join(".kaya").join("tmp-images")
}

/// chat_session_id 白名单校验:`[a-zA-Z0-9_-]+`(非空)。
/// 路径逃逸 fail-closed —— 含 `..` / `/` / `\` / 空白 / 非 ASCII 一律拒。
fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn invalid_session_id(id: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("非法 chat_session_id(只许 [a-zA-Z0-9_-]):{id:?}"),
    )
}

/// mime → 扩展名。白名单与 llm_commands.rs 的 ALLOWED_IMAGE_MIMES 一致
/// (png/jpeg/webp/gif,前端 canvas 重编码产物);未知 mime fail-closed。
fn ext_for_mime(mime: &str) -> io::Result<&'static str> {
    match mime {
        "image/png" => Ok("png"),
        "image/jpeg" => Ok("jpg"),
        "image/webp" => Ok("webp"),
        "image/gif" => Ok("gif"),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("不支持的图片类型 {mime}"),
        )),
    }
}

/// 把一组图片落盘到 `~/.kaya/tmp-images/<chat_session_id>/`,返回各图的
/// 绝对路径(与入参同序对齐)。
///
/// base64 解码失败 / mime 不在白名单 / 超张数 / 超体积 / 写盘失败 →
/// `InvalidInput`/`InvalidData` Err,调用方(命令壳)整体失败 —— 前端
/// runAgent 会 catch 后不带 path 继续发送,单张坏图不阻断 LLM 回合。
/// 中途失败 **fail-clean**(2026-10-03 复审修复):本次已写文件逐个删掉
/// 再返回,不留悬空引用(「发送给 agent」交接的路径必须要么全在、要么
/// 全不在);清理 best-effort,删除失败不遮蔽原始错误。
pub fn stage_images(
    home: &Path,
    chat_session_id: &str,
    images: &[ImageAttachment],
) -> io::Result<Vec<String>> {
    if !is_valid_session_id(chat_session_id) {
        return Err(invalid_session_id(chat_session_id));
    }
    // 上限复验(2026-10-02 终审 Fix 3):image_attachments_stage 是独立 IPC
    // 入口,不经过 llm_chat 的 validate_images —— 命令壳入口即不可信输入,
    // 张数 / 体积 / mime 三道闸在这里再挡一次(阈值两处同值,见常量注释;
    // mime 白名单由逐图 ext_for_mime fail-closed 承担)。
    if images.len() > MAX_IMAGES_PER_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "图片数量 {} 超过上限 {}",
                images.len(),
                MAX_IMAGES_PER_MESSAGE
            ),
        ));
    }
    use base64::Engine;
    let dir = tmp_images_dir(home).join(chat_session_id);
    let mut paths = Vec::with_capacity(images.len());
    for img in images {
        let staged = (|| -> io::Result<PathBuf> {
            let ext = ext_for_mime(&img.mime)?;
            // 体积复验:base64 解码前估算 decoded ≈ len*3/4(与
            // validate_images 同口径),超限不耗解码内存。
            if img.data_base64.len() * 3 / 4 > MAX_IMAGE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("图片超过 {} 字节上限", MAX_IMAGE_BYTES),
                ));
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&img.data_base64)
                .map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("图片 base64 解码失败:{e}"),
                    )
                })?;
            let name = format!("img_{}.{}", uuid::Uuid::new_v4().simple(), ext);
            let path = dir.join(name);
            write_atomic_0600(&path, &bytes)?;
            Ok(path)
        })();
        match staged {
            Ok(path) => paths.push(path.to_string_lossy().into_owned()),
            Err(e) => {
                // fail-clean:删掉本次已写文件再返回原始错误。
                for p in &paths {
                    if let Err(clean_err) = fs::remove_file(p) {
                        eprintln!("[attachments] stage 中途失败清理 {p} 失败:{clean_err}");
                    }
                }
                return Err(e);
            }
        }
    }
    Ok(paths)
}

/// `/new` 边界:删除某次会话的临时图片目录。目录不存在不是错误
/// (幂等 —— 该会话可能从未发过图)。
pub fn cleanup_session(home: &Path, chat_session_id: &str) -> io::Result<()> {
    if !is_valid_session_id(chat_session_id) {
        return Err(invalid_session_id(chat_session_id));
    }
    let dir = tmp_images_dir(home).join(chat_session_id);
    match fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// boot 清扫:删除整个 tmp-images 根(图片不跨进程存活,R6;app 关闭
/// 不保证删,boot 兜底)。根不存在不是错误。
pub fn sweep_all(home: &Path) -> io::Result<()> {
    match fs::remove_dir_all(tmp_images_dir(home)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_img(b64: &str) -> ImageAttachment {
        ImageAttachment {
            mime: "image/png".into(),
            data_base64: b64.into(),
        }
    }

    #[test]
    fn stage_images_writes_files_with_content_ext_and_0600() {
        let tmp = tempfile::tempdir().unwrap();
        // "ABC" / "DEF" 的 base64
        let paths =
            stage_images(tmp.path(), "sess_1-x", &[png_img("QUJD"), png_img("REVG")]).unwrap();
        assert_eq!(paths.len(), 2);
        let root = tmp_images_dir(tmp.path()).join("sess_1-x");
        for (i, p) in paths.iter().enumerate() {
            let path = PathBuf::from(p);
            assert!(path.is_absolute(), "返回必须是绝对路径:{p}");
            assert!(path.starts_with(&root), "路径必须在会话目录下:{p}");
            assert_eq!(path.extension().and_then(|e| e.to_str()), Some("png"));
            let want: &[u8] = if i == 0 { b"ABC" } else { b"DEF" };
            assert_eq!(fs::read(&path).unwrap(), want, "内容 round-trip");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&paths[0]).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "临时图片必须 0o600");
        }
    }

    #[test]
    fn stage_images_maps_mime_to_extension() {
        let tmp = tempfile::tempdir().unwrap();
        let imgs = vec![
            ImageAttachment {
                mime: "image/jpeg".into(),
                data_base64: "QUJD".into(),
            },
            ImageAttachment {
                mime: "image/webp".into(),
                data_base64: "QUJD".into(),
            },
            ImageAttachment {
                mime: "image/gif".into(),
                data_base64: "QUJD".into(),
            },
        ];
        let paths = stage_images(tmp.path(), "sess_mime", &imgs).unwrap();
        let exts: Vec<_> = paths
            .iter()
            .map(|p| {
                PathBuf::from(p)
                    .extension()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(exts, vec!["jpg", "webp", "gif"]);
    }

    #[test]
    fn stage_images_rejects_path_escape_session_id() {
        let tmp = tempfile::tempdir().unwrap();
        for bad in ["..", "../x", "a/b", "a\\b", "", "a b", "会话", "a.b"] {
            let r = stage_images(tmp.path(), bad, &[png_img("QUJD")]);
            match r {
                Err(e) => assert_eq!(
                    e.kind(),
                    io::ErrorKind::InvalidInput,
                    "{bad:?} 必须 InvalidInput"
                ),
                Ok(_) => panic!("{bad:?} 必须被拒绝"),
            }
        }
        // 逃逸尝试不得在 tmp-images 之外留下任何文件。
        assert!(!tmp.path().join("x").exists());
    }

    #[test]
    fn stage_images_rejects_unknown_mime_and_bad_base64() {
        let tmp = tempfile::tempdir().unwrap();
        let svg = ImageAttachment {
            mime: "image/svg+xml".into(),
            data_base64: "QUJD".into(),
        };
        assert!(stage_images(tmp.path(), "s1", &[svg]).is_err());
        let bad = png_img("!!!not-base64!!!");
        let r = stage_images(tmp.path(), "s1", &[bad]);
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    /// 2026-10-02 终审 Fix 3:stage 侧上限复验 —— 与 llm_commands.rs 的
    /// validate_images 同值(≤4 张 / 估算 ≤5MB / mime 白名单),三形态
    /// 一律 InvalidInput 且不落任何文件。
    #[test]
    fn stage_images_rejects_overcount_oversize_and_bad_mime() {
        let tmp = tempfile::tempdir().unwrap();
        // 超张数:5 张小图。
        let five = vec![png_img("QUJD"); 5];
        let r = stage_images(tmp.path(), "s1", &five);
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        // 超体积:base64 长度 7MB → 估算 decoded ≈ 5.25MB > 5MB,解码前即拒。
        let huge = png_img(&"A".repeat(7 * 1024 * 1024));
        let r = stage_images(tmp.path(), "s1", &[huge]);
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        // 坏 mime:白名单外。
        let svg = ImageAttachment {
            mime: "image/svg+xml".into(),
            data_base64: "QUJD".into(),
        };
        let r = stage_images(tmp.path(), "s1", &[svg]);
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        // 拒绝路径不得落任何文件。
        assert!(!tmp_images_dir(tmp.path()).exists());
    }

    /// 2026-10-03 复审修复:中途失败 fail-clean —— 第 3 张坏 base64 时,
    /// 前 2 张已写文件必须被清理,不留悬空引用。
    #[test]
    fn stage_images_midway_failure_leaves_no_files() {
        let tmp = tempfile::tempdir().unwrap();
        let imgs = vec![
            png_img("QUJD"),
            png_img("REVG"),
            png_img("!!!not-base64!!!"),
        ];
        let r = stage_images(tmp.path(), "sess_mid", &imgs);
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidData);
        let dir = tmp_images_dir(tmp.path()).join("sess_mid");
        let remaining: Vec<_> = match fs::read_dir(&dir) {
            Ok(rd) => rd.collect::<Result<_, _>>().unwrap(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => panic!("read_dir 失败:{e}"),
        };
        assert!(remaining.is_empty(), "中途失败不得残留文件:{remaining:?}");
    }

    #[test]
    fn cleanup_session_removes_only_that_session() {
        let tmp = tempfile::tempdir().unwrap();
        stage_images(tmp.path(), "sess_a", &[png_img("QUJD")]).unwrap();
        stage_images(tmp.path(), "sess_b", &[png_img("QUJD")]).unwrap();
        cleanup_session(tmp.path(), "sess_a").unwrap();
        assert!(!tmp_images_dir(tmp.path()).join("sess_a").exists());
        assert!(tmp_images_dir(tmp.path()).join("sess_b").exists());
        // 幂等:目录不存在不是错误。
        cleanup_session(tmp.path(), "sess_a").unwrap();
        cleanup_session(tmp.path(), "never_existed").unwrap();
        // session_id 校验同样生效(fail-closed)。
        assert!(cleanup_session(tmp.path(), "../sess_b").is_err());
        assert!(tmp_images_dir(tmp.path()).join("sess_b").exists());
    }

    #[test]
    fn sweep_all_removes_root_and_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        stage_images(tmp.path(), "sess_a", &[png_img("QUJD")]).unwrap();
        stage_images(tmp.path(), "sess_b", &[png_img("QUJD")]).unwrap();
        sweep_all(tmp.path()).unwrap();
        assert!(!tmp_images_dir(tmp.path()).exists());
        // 根不存在再扫也不是错误(boot 每次都会调)。
        sweep_all(tmp.path()).unwrap();
    }
}
