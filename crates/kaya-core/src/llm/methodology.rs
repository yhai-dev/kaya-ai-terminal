// crates/kaya-core/src/llm/methodology.rs
//! 编程规范(methodology)加载 —— 总指挥角色段的规范来源(2026-09-25,
//! spec docs/superpowers/specs/2026-09-25-commander-role-design.md §3.2):
//! 用户自定义 `{trusted_root}/methodology.md` 优先,缺省/空文件/读取失败
//! 回退内置默认(zh/en 双语)。注入 system prompt = 内容发给 LLM —— 与
//! trusted root「用户主动放入的文件 LLM 可读」语义一致;超
//! MAX_METHODODOLOGY_BYTES 截断(is_char_boundary 回退,防挤爆
//! 24576B proxy cap;上限取值依据见 MAX_METHODODOLOGY_BYTES 注释)。

use crate::llm::locale::Locale;

/// 用户规范文件字节上限:超出截断,防大文件挤占 system prompt 预算。
/// 取值依据(2026-09-25 review round 2):cap tripwire 用无 methodology 的
/// trusted_root 渲染,用户文件注入不在其覆盖内;实测全矩阵最坏形态是
/// en/Windows(内置兜底下硬余量仅 ~393B,可容用户注入上限 ~715B)——
/// 640B + 15B 截断尾缀(实测 `"\n…(truncated)"` = 1+3+11 = 15B)注入后
/// 余量 ~75B;768B(round 1 取值)在 en/Win 下越界 ~53B。
/// 余量更新(2026-09-25 发版 review Minor-2):「目标明确」纪律(commit
/// 8b646fc8)后 en/Win 满档注入实测余量仅 **7B**(zh/Win 265B / en/mac
/// 352B / zh/mac 833B)——后续给 system prompt 加字必须先算字节;
/// 服务端 32768 提额部署、客户端 MAX_SYSTEM_BYTES 同步后约束解除。
pub const MAX_METHODODOLOGY_BYTES: usize = 640;

/// 内置默认规范(zh)。en 镜像在 BUILTIN_EN;措辞改动注意 24576B cap。
pub const BUILTIN_ZH: &str = "\
- 小步快跑:一次任务一个关注点,改动可独立验收。\n\
- 测试随行:改动带测试;不测试要在交接里说明理由。\n\
- 验收要证据:完成结论必须有屏幕/日志证据,不凭「应该好了」。\n\
- 失败先归因:重试前先定位是任务不清/派发问题/agent 卡住/环境问题,换打法不硬重试。";

/// 内置默认规范(en)。zh 原文在 BUILTIN_ZH;措辞改动注意 24576B cap。
pub const BUILTIN_EN: &str = "\
- Small steps: one concern per task, independently verifiable.\n\
- Tests alongside: changes ship with tests, or the handoff says why not.\n\
- Evidence-based acceptance: never conclude done without screen/log evidence.\n\
- Attribute before retry: unclear task / dispatch issue / agent stuck / environment — change approach, never blind-retry.";

/// 加载编程规范:用户文件优先(原样注入,用户写什么语言就是什么语言),
/// 缺省/空/读取失败回退内置默认;超 MAX_METHODODOLOGY_BYTES 截断。
pub fn load_methodology(trusted_root: &str, locale: Locale) -> String {
    let path = std::path::Path::new(trusted_root).join("methodology.md");
    match read_methodology(&path) {
        Some(c) if !c.trim().is_empty() => truncate_methodology(&c),
        _ => match locale {
            Locale::ZhCn => BUILTIN_ZH.to_string(),
            Locale::En => BUILTIN_EN.to_string(),
        },
    }
}

// 规范会自动进入模型请求，不能由工作区链接把读取扩展到其他目录。
fn read_methodology(path: &std::path::Path) -> Option<String> {
    use std::io::Read;
    if !path.parent()?.symlink_metadata().ok()?.is_dir() || !path.symlink_metadata().ok()?.is_file()
    {
        return None;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
        return None;
    }
    // 多读一个完整字符用于识别截断；仅容忍读取上限处的不完整 UTF-8。
    let mut bytes = Vec::new();
    let limit = MAX_METHODODOLOGY_BYTES + 4;
    file.take(limit as u64).read_to_end(&mut bytes).ok()?;
    if let Err(e) = std::str::from_utf8(&bytes) {
        if bytes.len() != limit || e.error_len().is_some() {
            return None;
        }
        bytes.truncate(e.valid_up_to());
    }
    String::from_utf8(bytes).ok()
}

fn truncate_methodology(s: &str) -> String {
    if s.len() <= MAX_METHODODOLOGY_BYTES {
        return s.to_string();
    }
    let mut end = MAX_METHODODOLOGY_BYTES;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n…(truncated)", &s[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::locale::Locale;

    #[cfg(unix)]
    #[test]
    fn external_links_cannot_supply_methodology() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".kaya");
        std::fs::create_dir(&root).unwrap();
        let outside = dir.path().join("other");
        std::fs::write(&outside, "outside").unwrap();
        let path = root.join("methodology.md");
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        assert_eq!(
            load_methodology(root.to_str().unwrap(), Locale::En),
            BUILTIN_EN
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&outside, &path).unwrap();
        assert_eq!(
            load_methodology(root.to_str().unwrap(), Locale::En),
            BUILTIN_EN
        );
        std::fs::remove_file(&path).unwrap();
        std::os::unix::net::UnixListener::bind(path).unwrap();
        assert_eq!(
            load_methodology(root.to_str().unwrap(), Locale::En),
            BUILTIN_EN
        );
    }

    #[test]
    fn missing_file_falls_back_to_builtin_zh() {
        let dir = tempfile::tempdir().unwrap();
        let out = load_methodology(dir.path().to_str().unwrap(), Locale::ZhCn);
        assert!(out.contains("小步快跑"), "got: {out}");
    }

    #[test]
    fn missing_file_falls_back_to_builtin_en() {
        let dir = tempfile::tempdir().unwrap();
        let out = load_methodology(dir.path().to_str().unwrap(), Locale::En);
        assert!(out.contains("Small steps"), "got: {out}");
    }

    #[test]
    fn user_file_overrides_builtin() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("methodology.md"), "我的规范:先评审再合入").unwrap();
        let out = load_methodology(dir.path().to_str().unwrap(), Locale::ZhCn);
        assert_eq!(out, "我的规范:先评审再合入");
    }

    #[test]
    fn whitespace_only_file_falls_back_to_builtin() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("methodology.md"), "  \n\n").unwrap();
        let out = load_methodology(dir.path().to_str().unwrap(), Locale::ZhCn);
        assert!(out.contains("小步快跑"));
    }

    #[test]
    fn oversized_file_truncates_at_char_boundary() {
        let dir = tempfile::tempdir().unwrap();
        // 数据远超上限必触发截断:截断不得劈开字符,emoji 不得进输出。
        let mut s = "规".repeat(700); // 2100 字节(每字 3B)
        s.push('🙂');
        std::fs::write(dir.path().join("methodology.md"), &s).unwrap();
        let out = load_methodology(dir.path().to_str().unwrap(), Locale::ZhCn);
        assert!(out.len() <= MAX_METHODODOLOGY_BYTES + "\n…(truncated)".len());
        assert!(out.ends_with("…(truncated)"));
        assert!(!out.contains('🙂'));
    }
}
