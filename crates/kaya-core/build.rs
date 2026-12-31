//! 构建期把 `docs/agents/<id>/*.md` 官方文档快照打成静态表
//! (`$OUT_DIR/agent_docs_generated.rs`),供 `product_doc.rs` `include!`。
//! 取代 2026-08-19 的手写 `include_str!` 列表(单文件 → 目录结构,
//! 2026-08-20;设计见 docs/superpowers/specs/
//! 2026-08-20-agent-usage-docs-bundle-design.md)。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// 嵌入总量上限(spec §5 体积门禁):超出直接 build 失败,防快照无约束
/// 膨胀撑大二进制。2026-08-25 由 1 MiB 上调至 1.5 MiB:claude-code 补
/// model-config / env-vars / troubleshoot-install 三页(官方 env-vars
/// 参考页单页 466 KB),4 个 agent 总量 1.31 MiB,留 ~200 KB 余量。
/// 2026-09-08 再上调至 2 MiB:新增 codex 5 页(config-reference 单页
/// ~107 KB,官方配置参考 + CLI/斜杠命令参考),5 个 agent 总量 1.54 MiB,
/// 1.5 MiB 上限余量已不足 3 KB,任何上游页面更新都会撞线;上调后余量
/// ~530 KB。scripts/fetch-agent-docs.mjs 的 TOTAL_BUDGET 同步。
const MAX_AGENT_DOCS_BYTES: u64 = 2_097_152;

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let source = "src/agents/macos_process.c";
        println!("cargo:rerun-if-changed={source}");
        cc::Build::new().file(source).compile("kaya_macos_process");
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    // crates/kaya-core → 仓库根 → docs/agents
    let agents_dir = manifest_dir.join("../../docs/agents");
    assert!(
        agents_dir.is_dir(),
        "docs/agents/ 目录不存在:{}(仓库默认跟踪 4 份 INDEX.md，可选详情快照由 scripts/fetch-agent-docs.mjs 在构建期按需抓取)",
        agents_dir.display()
    );
    // 目录本身也要监听:新增/删除 agent 目录或页面文件时触发重编。
    println!("cargo:rerun-if-changed={}", agents_dir.display());

    // (agent_id, 页面相对路径, 绝对路径);排序保证生成物确定。
    let mut entries: Vec<(String, String, PathBuf)> = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut ids: Vec<String> = fs::read_dir(&agents_dir)
        .unwrap()
        .filter_map(|e| {
            let e = e.unwrap();
            e.file_type()
                .unwrap()
                .is_dir()
                .then(|| e.file_name().to_string_lossy().into_owned())
        })
        .collect();
    ids.sort();
    for id in ids {
        let dir = agents_dir.join(&id);
        println!("cargo:rerun-if-changed={}", dir.display());
        let mut pages: Vec<(String, PathBuf)> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| {
                let e = e.unwrap();
                let name = e.file_name().to_string_lossy().into_owned();
                (e.file_type().unwrap().is_file() && name.ends_with(".md"))
                    .then(|| (name, e.path()))
            })
            .collect();
        pages.sort();
        for (name, abs) in pages {
            println!("cargo:rerun-if-changed={}", abs.display());
            total_bytes += fs::metadata(&abs).unwrap().len();
            entries.push((id.clone(), name, abs));
        }
    }
    assert!(
        total_bytes <= MAX_AGENT_DOCS_BYTES,
        "docs/agents/ 快照总量 {total_bytes}B 超过嵌入上限 {MAX_AGENT_DOCS_BYTES}B —— 裁剪低价值页面(spec:只收 usage 相关页)"
    );

    // 用绝对路径 include_str! 生成,避免内容转义;`{path:?}` 产出合法
    // 的 Rust 字符串字面量(带引号、已转义)。
    let mut out = String::from(
        "// 由 kaya-core/build.rs 生成,勿手改。\n\
         // (agent_id, 页面文件名, 文件内容)\n\
         pub static AGENT_DOCS: &[(&str, &str, &str)] = &[\n",
    );
    for (id, rel, abs) in &entries {
        out.push_str(&format!("    ({id:?}, {rel:?}, include_str!({abs:?})),\n"));
    }
    out.push_str("];\n");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    fs::write(out_dir.join("agent_docs_generated.rs"), out).unwrap();

    generate_agent_binding_strings(&manifest_dir, &out_dir);
}

/// 内嵌 /agents 绑定前缀模板(2026-09-15,远程访问 Phase 0-C):
/// `agent_binding.rs` 组装绑定前缀所需的全本文案,从 repo 根
/// `public/locales/{zh-CN,en}/chat.json` 构建期提取 —— 与前端 i18n 同一份
/// JSON 单一来源(与 kaya-cli/build.rs 的 locales 复制同款思路),改文案
/// 只改 locale JSON,TS(运行时读 JSON)与 Rust(构建期内嵌)天然不漂移;
/// 双侧输出由 golden 镜像测试(agent_binding.rs 单测 ↔
/// src/lib/__tests__/agentBindingPrefix.test.ts)逐字节锁定。
fn generate_agent_binding_strings(manifest_dir: &Path, out_dir: &Path) {
    let locales_dir = manifest_dir.join("../../public/locales");
    // (生成常量名, zh 取 key 路径, en 取 key 路径)—— zh/en 同 key。
    const KEYS: &[(&str, &str)] = &[
        ("TARGET_BOUND_PREFIX_ZH", "commands.targetBoundPrefix"),
        ("TARGET_BOUND_STATE_ZH", "commands.targetBoundState"),
        // 换绑便签(2026-11-11,#172 终审):便签模板的「首个占位符之前的
        // 固定文本」是壳层注入的第三个机器前缀标记,reply_language 按它
        // 把便签从用户正文里剥掉 —— 标记同样从 locale JSON 派生,不在
        // Rust 侧另抄一份文案。
        ("TARGET_SWITCHED_NOTE_ZH", "commands.targetSwitchedNote"),
        ("ACTIVITY_STATE_WAITING_ZH", "codingMode.stateWaiting"),
        ("ACTIVITY_STATE_IDLE_ZH", "codingMode.stateIdle"),
        ("ACTIVITY_STATE_BUSY_ZH", "codingMode.stateBusy"),
        ("ACTIVITY_STATE_APPEARED_ZH", "codingMode.stateAppeared"),
        ("ACTIVITY_STATE_EXITED_ZH", "codingMode.stateExited"),
    ];
    let mut out = String::from(
        "// 由 kaya-core/build.rs 从 public/locales/{zh-CN,en}/chat.json 生成,勿手改。\n",
    );
    for (locale, suffix) in [("zh-CN", "ZH"), ("en", "EN")] {
        let path = locales_dir.join(locale).join("chat.json");
        println!("cargo:rerun-if-changed={}", path.display());
        let text = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("读取 {} 失败:{e}", path.display()));
        let json: serde_json::Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("解析 {} 失败:{e}", path.display()));
        for (const_name, key_path) in KEYS {
            let value = key_path
                .split('.')
                .fold(Some(&json), |acc, seg| acc?.get(seg))
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| panic!("{} 缺少 key {key_path}", path.display()));
            let name = const_name.replace("_ZH", &format!("_{suffix}"));
            // `{value:?}` 产出合法 Rust 字符串字面量(带引号、已转义)。
            out.push_str(&format!("pub const {name}: &str = {value:?};\n"));
        }
    }
    fs::write(out_dir.join("agent_binding_strings_generated.rs"), out).unwrap();
}
