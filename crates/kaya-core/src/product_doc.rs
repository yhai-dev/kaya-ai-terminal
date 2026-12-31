//! Product self-knowledge sync (added 2026-08-16).
//!
//! The LLM's system prompt only carries a one-line role definition — it
//! knows nothing about kaya's features, settings, privacy boundaries, or
//! troubleshooting steps, so "how do I do X in kaya" questions used to be
//! answered from hallucination. The fix is deliberately small:
//!
//! 1. `docs/PRODUCT.md` (the bilingual user manual, maintained as the
//!    canonical user-facing surface) is embedded into the binary at
//!    compile time via `include_str!` — no Tauri `bundle.resources`, no
//!    runtime resource-path resolution, works identically in dev, in the
//!    packaged .app, and in the standalone CLI.
//! 2. At startup both surfaces (desktop `src-tauri/src/lib.rs::setup`
//!    and CLI `kaya-cli/src/llm_setup.rs`) call [`sync_product_doc`],
//!    which writes the manual to `~/.kaya/docs/PRODUCT.md` — i.e. under
//!    the *existing* trusted-read root, so the already-shipped policy
//!    gate lets the model `cat` / `grep` / `sed -n` it via `run_shell`
//!    without any new tool or any new trust boundary.
//! 3. The system prompt (zh + en) carries a short pointer telling the
//!    model to grep the manual for kaya-self questions instead of
//!    answering from training memory.
//!
//! The write is content-compared first: when the on-disk copy already
//! matches the embedded one (the common case — every launch after the
//! first) no write happens, so we don't churn mtime / trigger file
//! watchers on every startup. A stale copy (older app version, user
//! edits) is overwritten — the embedded copy is the single source of
//! truth and always matches the running app's version.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The bilingual user manual, embedded at compile time. Path is relative
/// to this source file: src/ → kaya-core/ → crates/ → repo root.
pub const PRODUCT_DOC: &str = include_str!("../../../docs/PRODUCT.md");

/// Path of the synced manual relative to the trusted-read root
/// (`~/.kaya`). Surfaced in the system prompt so the LLM knows where to
/// look; keep in sync with the prompt pointer text if this ever moves.
pub const PRODUCT_DOC_REL: &str = "docs/PRODUCT.md";

// 由 build.rs 生成(2026-08-20,agent 使用文档打包):
// `pub static AGENT_DOCS: &[(&str, &str, &str)]` = &[(agent_id, 页面文件名, 内容)]。
// 数据源是 docs/agents/<id>/ 目录(官方文档快照 + 手工 INDEX.md),
// 取代 2026-08-19 的手写 include_str! 单文件列表——kaya 不只「驾驶」各
// agent,还要作为使用专家直接答「claude code 怎么设置目标」这类问题,
// 单文件驾驶参考覆盖不住,改为打包 usage 相关官方页面,LLM 先查
// INDEX.md 定位再读详情页。快照由 scripts/fetch-agent-docs.mjs 生成,
// 文件头带来源 URL + 抓取日期。agent id 与 agents/catalog_builtin.toml
// 对齐(下方 tripwire 锁)。
include!(concat!(env!("OUT_DIR"), "/agent_docs_generated.rs"));

/// Agent references dir relative to the trusted-read root. Surfaced in the
/// system prompt's local-docs section; keep in sync with the prompt
/// pointer text if this ever moves.
pub const AGENT_DOCS_REL_DIR: &str = "docs/agents";

/// 每个 agent 目录里的意图索引文件名(LLM 的第一跳:先 grep 它定位,
/// 再读它指向的详情页)。system prompt 指针与 terminal_write 工具描述
/// 锁的都是「{AGENT_DOCS_REL_DIR}/<id>/{AGENT_DOCS_INDEX}」这条路径。
pub const AGENT_DOCS_INDEX: &str = "INDEX.md";

/// Sync the embedded manual to `<home>/.kaya/docs/PRODUCT.md`, plus the
/// per-agent doc snapshots to `<home>/.kaya/docs/agents/<id>/<page>.md`
/// (same content-compare write, same call sites — single sync point).
///
/// Returns the manual path written (or already current). Errors are
/// `io::Error` from the directory create / file write; callers treat them
/// as non-fatal (the chat works without the docs — the model just falls
/// back to less accurate answers) and log them.
pub fn sync_product_doc(home: &Path) -> io::Result<PathBuf> {
    let dir = home.join(".kaya").join("docs");
    fs::create_dir_all(&dir)?;
    let path = dir.join("PRODUCT.md");
    // Content-compare before writing: identical → no-op (common case on
    // every launch after the first); stale/missing/corrupt → overwrite.
    match fs::read(&path) {
        Ok(existing) if existing == PRODUCT_DOC.as_bytes() => {}
        _ => fs::write(&path, PRODUCT_DOC)?,
    }
    sync_agent_docs(home)?;
    Ok(path)
}

/// 同步 per-agent 文档快照到 `<home>/.kaya/` 下的
/// `{AGENT_DOCS_REL_DIR}/<id>/<page>.md`(docs 目录已由调用方建好)。
/// 逐文件内容比对后写,与 PRODUCT.md 同款。另外两件卫生事项:
/// - 存量迁移(2026-08-20):删除旧版单文件 `<id>.md`(目录结构取代了
///   它),防 LLM grep 命中双份陈旧内容。
/// - 清理快照里已移除的页:只删文件头带 `<!-- source:` / `<!-- fetched:`
///   快照标记的 .md(review 2026-08-20,重要级)——用户自放的 .md 笔记
///   没有该标记,不会被静默删除。
fn sync_agent_docs(home: &Path) -> io::Result<()> {
    let base = home.join(".kaya").join(AGENT_DOCS_REL_DIR);
    fs::create_dir_all(&base)?;
    let mut by_agent: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    for (id, page, content) in AGENT_DOCS {
        by_agent.entry(id).or_default().push((*page, *content));
    }
    for (id, pages) in &by_agent {
        let legacy = base.join(format!("{id}.md"));
        if legacy.exists() {
            fs::remove_file(&legacy)?;
        }
        let dir = base.join(id);
        fs::create_dir_all(&dir)?;
        let expected: BTreeSet<&str> = pages.iter().map(|(page, _)| *page).collect();
        for (page, content) in pages {
            let path = dir.join(page);
            match fs::read(&path) {
                Ok(existing) if existing == content.as_bytes() => {}
                _ => fs::write(&path, content)?,
            }
        }
        // 清理快照里已移除的页。**只删带快照标记的文件**(文件头两行为
        // `<!-- source:` / `<!-- fetched:`,fetch 脚本注入)——~/.kaya 是
        // 用户 trusted root,用户在 docs/agents/<id>/ 里自放的 .md 笔记
        // 不得被静默删除(review 2026-08-20,重要级)。没有标记的文件
        // 一律保留。
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".md") || expected.contains(name.as_str()) {
                continue;
            }
            if is_snapshot_file(&entry.path()) {
                fs::remove_file(entry.path())?;
            }
        }
    }
    // 2026-09-11 review:清理已从 catalog 移除的 agent 的**整个快照目录**
    // (旧用户升级后 `~/.kaya/docs/agents/reasonix/` 等会残留,LLM 仍能
    // grep 到已下线 agent 的文档)。保守策略与页级清理一致:只删带快照标记
    // 的 .md,目录仅在清空后删除;用户自放文件一律保留。
    let known: BTreeSet<&str> = by_agent.keys().copied().collect();
    for entry in fs::read_dir(&base)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_dir() {
            if known.contains(name.as_str()) {
                continue;
            }
            let dir = entry.path();
            for file in fs::read_dir(&dir)? {
                let file = file?;
                if !file.file_type()?.is_file() {
                    continue;
                }
                let fname = file.file_name().to_string_lossy().into_owned();
                if fname.ends_with(".md") && is_snapshot_file(&file.path()) {
                    fs::remove_file(file.path())?;
                }
            }
            // 仍有用户文件 → remove_dir 失败(非空),忽略即可。
            let _ = fs::remove_dir(&dir);
        } else if name.ends_with(".md") {
            // 旧版单文件布局 `<id>.md`:已移除 agent 的也清掉。
            let stem = name.trim_end_matches(".md");
            if !known.contains(stem) && is_snapshot_file(&entry.path()) {
                fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}

/// 文件是否由 `scripts/fetch-agent-docs.mjs` 生成的快照(头两行是
/// `<!-- source:` / `<!-- fetched:` 注入标记)。用户自放文件没有该标记,
/// 不得被清理(2026-08-20 review,重要级)。
fn is_snapshot_file(path: &Path) -> bool {
    let first_lines = fs::read_to_string(path).unwrap_or_default();
    first_lines.starts_with("<!-- source: ")
        && first_lines
            .lines()
            .nth(1)
            .is_some_and(|l| l.starts_with("<!-- fetched: "))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 取某 agent 的 INDEX.md 内嵌内容(测试辅助)。
    fn index_content(id: &str) -> &'static str {
        AGENT_DOCS
            .iter()
            .find(|(aid, page, _)| *aid == id && *page == AGENT_DOCS_INDEX)
            .unwrap_or_else(|| panic!("{id} 缺少 {AGENT_DOCS_INDEX}"))
            .2
    }

    #[test]
    fn embedded_doc_is_the_real_manual() {
        // Guards the include_str! path: if the file moves and someone
        // fixes the path to the wrong file, these markers disappear.
        assert!(PRODUCT_DOC.contains("kaya 用户手册 / User Guide"));
        assert!(PRODUCT_DOC.contains("中文用户手册"));
        assert!(PRODUCT_DOC.contains("English User Guide"));
    }

    #[test]
    fn sync_writes_manual_under_kaya_docs() {
        let tmp = tempfile::tempdir().unwrap();
        let path = sync_product_doc(tmp.path()).unwrap();
        assert_eq!(
            path,
            tmp.path().join(".kaya").join("docs").join("PRODUCT.md")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), PRODUCT_DOC);
    }

    #[test]
    fn sync_overwrites_stale_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let path = sync_product_doc(tmp.path()).unwrap();
        fs::write(&path, "stale user edits").unwrap();
        let path2 = sync_product_doc(tmp.path()).unwrap();
        assert_eq!(path, path2);
        assert_eq!(fs::read_to_string(&path2).unwrap(), PRODUCT_DOC);
    }

    #[test]
    fn sync_is_noop_when_current() {
        let tmp = tempfile::tempdir().unwrap();
        let path = sync_product_doc(tmp.path()).unwrap();
        // Second sync must succeed and leave content untouched.
        let path2 = sync_product_doc(tmp.path()).unwrap();
        assert_eq!(path, path2);
        assert_eq!(fs::read_to_string(&path2).unwrap(), PRODUCT_DOC);
    }

    #[test]
    fn embedded_agent_docs_cover_catalog_agents() {
        // tripwire(2026-08-20 目录化后沿用):catalog_builtin.toml 里每个
        // collaborative(可驾驶)agent 都必须有 docs/agents/<id>/ 目录且
        // 含 INDEX.md——新增协同 agent 忘了补文档会在这里红。非协同
        // agent 不需要,不要求。
        let catalog = crate::agents::catalog::load_catalog_from(None);
        let doc_ids: BTreeSet<&str> = AGENT_DOCS.iter().map(|(id, _, _)| *id).collect();
        for agent in catalog.agents.iter().filter(|a| a.collaborative) {
            assert!(
                doc_ids.contains(agent.id.as_str()),
                "collaborative agent {} 缺少 docs/agents/ 文档目录(build.rs 未收集到)",
                agent.id
            );
        }
        // 反向:AGENT_DOCS 里不得有 catalog 不认识的 id(拼错/过期)。
        for id in &doc_ids {
            assert!(
                catalog.agents.iter().any(|a| a.id == *id),
                "AGENT_DOCS 注册了 catalog 不存在的 agent id: {id}"
            );
        }
        // 每个 agent 必须有 INDEX.md,且保留双语标题与核实日期标记。
        for id in &doc_ids {
            let content = index_content(id);
            assert!(
                content.contains("驾驶参考 / Driving Reference")
                    || content.contains("使用参考 / Usage Reference"),
                "{id} INDEX.md 缺少双语标题标记"
            );
            assert!(
                content.contains("Last verified") || content.contains("最后核实"),
                "{id} INDEX.md 缺少核实日期标记"
            );
        }
    }

    #[test]
    fn index_covers_core_intents() {
        // 内容门禁(2026-08-20):文档厚了但高频问答仍落空是本次改造的
        // 动机事故(「claude code 怎么设置目标」答非所问),锁死核心意图
        // 必须出现在每个 agent 的 INDEX.md 里。
        let doc_ids: BTreeSet<&str> = AGENT_DOCS.iter().map(|(id, _, _)| *id).collect();
        for id in doc_ids {
            let content = index_content(id);
            for intent in ["目标", "模型", "上下文", "权限", "帮助"] {
                assert!(
                    content.contains(intent),
                    "{id} INDEX.md 缺少核心意图「{intent}」条目"
                );
            }
        }
    }

    #[test]
    fn sync_writes_agent_docs_under_kaya_docs_agents() {
        let tmp = tempfile::tempdir().unwrap();
        sync_product_doc(tmp.path()).unwrap();
        for (id, page, content) in AGENT_DOCS {
            let path = tmp
                .path()
                .join(".kaya")
                .join("docs")
                .join("agents")
                .join(id)
                .join(page);
            assert_eq!(fs::read_to_string(&path).unwrap(), *content);
        }
    }

    #[test]
    fn sync_overwrites_stale_agent_doc() {
        let tmp = tempfile::tempdir().unwrap();
        sync_product_doc(tmp.path()).unwrap();
        let path = tmp
            .path()
            .join(".kaya")
            .join("docs")
            .join("agents")
            .join("kimi-code")
            .join(AGENT_DOCS_INDEX);
        fs::write(&path, "stale user edits").unwrap();
        sync_product_doc(tmp.path()).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            index_content("kimi-code")
        );
    }

    #[test]
    fn sync_removes_pages_dropped_from_snapshot() {
        // 快照里移除的页要从 ~/.kaya 清掉,防 grep 命中陈旧内容。清理
        // 只针对带快照标记的文件(review 2026-08-20):用户自放的 .md
        // 笔记没有 `<!-- source:` / `<!-- fetched:` 头,必须保留。
        let tmp = tempfile::tempdir().unwrap();
        sync_product_doc(tmp.path()).unwrap();
        let dir = tmp
            .path()
            .join(".kaya")
            .join("docs")
            .join("agents")
            .join("kimi-code");
        // 模拟「上一版快照收录、新版已移除」的页(带快照头)→ 删除。
        let stale = dir.join("stale-page.md");
        fs::write(
            &stale,
            "<!-- source: https://example.com/stale -->\n<!-- fetched: 2026-08-01 -->\n\nold snapshot page",
        )
        .unwrap();
        // 用户自放的 .md 笔记(无快照头)→ 保留,不得静默删除。
        let user_note = dir.join("my-notes.md");
        fs::write(&user_note, "# 我的 kimi-code 备忘\n- 自定义工作流").unwrap();
        // 非 .md 文件 → 保留。
        let keep = dir.join("my-notes.txt");
        fs::write(&keep, "user file").unwrap();
        sync_product_doc(tmp.path()).unwrap();
        assert!(!stale.exists());
        assert!(user_note.exists());
        assert!(keep.exists());
    }

    #[test]
    fn sync_removes_docs_of_agents_dropped_from_catalog() {
        // 2026-09-11 review:从 catalog 移除的 agent 的整个快照目录/旧版
        // 单文件都要清(否则旧用户 ~/.kaya 里残留,LLM 仍能 grep 到);但
        // 带用户文件的目录与用户自放文件必须保留。
        let tmp = tempfile::tempdir().unwrap();
        sync_product_doc(tmp.path()).unwrap();
        let base = tmp.path().join(".kaya").join("docs").join("agents");
        let gone = base.join("reasonix");
        fs::create_dir_all(&gone).unwrap();
        let snap = gone.join("INDEX.md");
        fs::write(
            &snap,
            "<!-- source: https://example.com/x -->\n<!-- fetched: 2026-08-01 -->\n\nold snapshot",
        )
        .unwrap();
        let user = gone.join("my-notes.md");
        fs::write(&user, "# 用户笔记").unwrap();
        let legacy = base.join("cc-switch.md");
        fs::write(
            &legacy,
            "<!-- source: https://example.com/y -->\n<!-- fetched: 2026-08-01 -->\n\nold snapshot",
        )
        .unwrap();

        sync_product_doc(tmp.path()).unwrap();

        assert!(!snap.exists(), "移除 agent 的快照页应删除");
        assert!(user.exists(), "用户自放文件必须保留");
        assert!(gone.exists(), "含用户文件的目录不得删除");
        assert!(!legacy.exists(), "移除 agent 的旧版单文件快照应删除");
    }

    #[test]
    fn embedded_snapshot_pages_carry_source_and_fetched_headers() {
        // tripwire(2026-08-20 review M-4):40 个快照页必须带 fetch 脚本
        // 注入的来源/日期头(spec §1「只收录已核实事实」的机器可查部分)。
        // 若 withHeader 注入回归或有人手工编辑删掉头部,这里红。
        for (id, page, content) in AGENT_DOCS {
            if *page == AGENT_DOCS_INDEX {
                continue; // INDEX 手工维护,不要求快照头
            }
            let first = content.lines().next().unwrap_or("");
            let second = content.lines().nth(1).unwrap_or("");
            assert!(
                first.starts_with("<!-- source: ") && second.starts_with("<!-- fetched: "),
                "{id}/{page} 缺少快照头部标记(source/fetched),前两行为:\n{first}\n{second}"
            );
        }
    }

    #[test]
    fn sync_removes_legacy_single_file_agent_docs() {
        // 存量迁移(2026-08-20):旧版的 <id>.md 单文件必须被清掉。
        let tmp = tempfile::tempdir().unwrap();
        sync_product_doc(tmp.path()).unwrap();
        let base = tmp.path().join(".kaya").join("docs").join("agents");
        let legacy = base.join("kimi-code.md");
        fs::write(&legacy, "legacy single-file reference").unwrap();
        sync_product_doc(tmp.path()).unwrap();
        assert!(!legacy.exists());
        assert!(base.join("kimi-code").join(AGENT_DOCS_INDEX).exists());
    }

    #[test]
    fn dual_state_embedded_snapshot_contract() {
        for id in ["claude-code", "codex", "kimi-code", "opencode"] {
            assert!(
                AGENT_DOCS
                    .iter()
                    .any(|(aid, page, _)| *aid == id && *page == AGENT_DOCS_INDEX),
                "AGENT_DOCS 必须始终内嵌 {id}/{AGENT_DOCS_INDEX}"
            );
        }
        if let Ok(spec) = std::env::var("KAYA_TEST_EXPECT_EMBEDDED_DOC") {
            let (rel, sentinel) = spec
                .split_once('=')
                .expect("KAYA_TEST_EXPECT_EMBEDDED_DOC 格式应为 <agent>/<page>.md=<sentinel>");
            let (agent, page) = rel
                .split_once('/')
                .expect("KAYA_TEST_EXPECT_EMBEDDED_DOC 路径应为 <agent>/<page>.md");
            let found = AGENT_DOCS
                .iter()
                .find(|(aid, p, _)| *aid == agent && *p == page)
                .unwrap_or_else(|| panic!("State B 期望 AGENT_DOCS 内嵌 {agent}/{page}，但未找到"));
            assert!(
                found.2.contains(sentinel),
                "State B 内嵌的 {agent}/{page} 未包含预期哨兵内容 {sentinel:?}"
            );
            assert!(
                crate::agents::config_optimize::doc_ref_exists(
                    agent,
                    &format!("{AGENT_DOCS_REL_DIR}/{agent}/{page}")
                ),
                "State B 中 doc_ref_exists 应接受已内嵌快照 {agent}/{page}"
            );
        }
        if let Ok(rel) = std::env::var("KAYA_TEST_EXPECT_ABSENT_DOC") {
            let (agent, page) = rel
                .split_once('/')
                .expect("KAYA_TEST_EXPECT_ABSENT_DOC 格式应为 <agent>/<page>.md");
            assert!(
                !AGENT_DOCS
                    .iter()
                    .any(|(aid, p, _)| *aid == agent && *p == page),
                "State A 不应再包含已移除快照 {agent}/{page}"
            );
            assert!(
                !crate::agents::config_optimize::doc_ref_exists(
                    agent,
                    &format!("{AGENT_DOCS_REL_DIR}/{agent}/{page}")
                ),
                "State A 中 doc_ref_exists 应拒绝未内嵌快照 {agent}/{page}"
            );
        }
        if std::env::var("KAYA_TEST_EXPECT_INDEX_ONLY").as_deref() == Ok("1") {
            assert_eq!(
                AGENT_DOCS.len(),
                4,
                "完全清理后默认检出应仅内嵌 4 份 INDEX.md，实际数量={}",
                AGENT_DOCS.len()
            );
        }
    }

    #[test]
    fn system_prompt_pointer_matches_agent_docs_dir() {
        // tripwire(2026-08-20 改为锁 INDEX 路径):local-docs 小节的参考
        // 指针路径必须与 AGENT_DOCS_REL_DIR / AGENT_DOCS_INDEX 互锁——
        // 两侧任何一侧改了路径,另一侧没跟上,LLM 就会 grep 一个不存在的
        // 位置。zh/en 双侧都查。
        //
        // 注意工具表刻意不含 terminal_write:指针是**无条件**小节(普通
        // 聊天问「claude code 怎么用」也要能看到),不是 driving section
        // 的条件内容——这是本次改造的关键路由修复。
        let tools = ["run_shell", "list_dir", "probe_env"];
        for locale in [
            crate::llm::locale::Locale::ZhCn,
            crate::llm::locale::Locale::En,
        ] {
            let prompt =
                crate::llm::system_prompt::load_system_prompt(locale, "/Users/test/.kaya", &tools);
            assert!(
                prompt.contains(&format!("{AGENT_DOCS_REL_DIR}/<id>/{AGENT_DOCS_INDEX}")),
                "{locale:?} local-docs 指针与 AGENT_DOCS_REL_DIR/AGENT_DOCS_INDEX 漂移"
            );
        }
    }
}
