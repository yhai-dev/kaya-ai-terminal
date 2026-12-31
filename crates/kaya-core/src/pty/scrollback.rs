//! crates/kaya-core/src/pty/scrollback.rs
//! 滚动日志(~/.kaya/terminal/<tab_id>.log)读取共享 helper
//! (2026-09-24,分层上下文 v2,spec §3.6):agent_report 工具的数据源。
//! src-tauri 的 read_scrollback_chunk 走自己的回放加工链(xterm 回放
//! 与 LLM 文本是两种输出契约,不强行统一),此处只共享 tab_id 校验
//! 与路径约定。

use std::path::{Path, PathBuf};

/// 路径拼接 + tab_id 校验(复用 history::io 的同一正则,
/// ^[A-Za-z0-9_-]{1,64}$;tab_id 插进文件路径,必须过闸)。
pub fn scrollback_log_path_for(home: &Path, tab_id: &str) -> Result<PathBuf, String> {
    if !crate::history::io::is_valid_tab_id(tab_id) {
        return Err(format!(
            "invalid tab_id {tab_id:?} (must match ^[A-Za-z0-9_-]{{1,64}}$)"
        ));
    }
    Ok(home
        .join(".kaya")
        .join("terminal")
        .join(format!("{tab_id}.log")))
}

pub fn scrollback_log_path(tab_id: &str) -> Result<PathBuf, String> {
    let home =
        crate::pty::get_home_dir().ok_or_else(|| "cannot resolve home directory".to_string())?;
    scrollback_log_path_for(&home, tab_id)
}

/// 读日志尾部 max_bytes(行边界对齐,复用 tail_text);返回
/// (文本, truncated)。文件不存在/读失败 → Err(调用方转 NotFound)。
pub fn read_scrollback_tail_for(
    home: &Path,
    tab_id: &str,
    max_bytes: usize,
) -> Result<(String, bool), String> {
    let path = scrollback_log_path_for(home, tab_id)?;
    let raw =
        std::fs::read(&path).map_err(|e| format!("read scrollback {}: {e}", path.display()))?;
    let truncated = raw.len() > max_bytes;
    let text = String::from_utf8_lossy(&raw);
    Ok((crate::pty::history::tail_text(&text, max_bytes), truncated))
}

pub fn read_scrollback_tail(tab_id: &str, max_bytes: usize) -> Result<(String, bool), String> {
    let home =
        crate::pty::get_home_dir().ok_or_else(|| "cannot resolve home directory".to_string())?;
    read_scrollback_tail_for(&home, tab_id, max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_for_validates_tab_id() {
        let home = Path::new("/tmp/home");
        assert!(scrollback_log_path_for(home, "tab-1").is_ok());
        assert!(scrollback_log_path_for(home, "../etc").is_err());
        assert!(scrollback_log_path_for(home, "a/b").is_err());
        let p = scrollback_log_path_for(home, "tab-1").unwrap();
        assert!(p.ends_with(".kaya/terminal/tab-1.log"));
    }

    #[test]
    fn read_tail_returns_tail_and_truncated_flag() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join(".kaya/terminal/t1.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "line1\nline2\nline3\n").unwrap();
        let (text, truncated) = read_scrollback_tail_for(dir.path(), "t1", 1024).unwrap();
        assert_eq!(text, "line1\nline2\nline3\n");
        assert!(!truncated);
        let (text, truncated) = read_scrollback_tail_for(dir.path(), "t1", 8).unwrap();
        assert!(truncated);
        assert!(text.contains("line3"));
        let err = read_scrollback_tail_for(dir.path(), "ghost", 8).unwrap_err();
        assert!(err.contains("read scrollback"));
    }
}
