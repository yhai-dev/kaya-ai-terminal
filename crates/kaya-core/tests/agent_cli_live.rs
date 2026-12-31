//! 真机 live 测试(2026-09-09):四个协同 agent CLI(claude-code /
//! kimi-code / codex / opencode)对本机**真实安装**的集成契约。
//!
//! 默认全部跳过 —— 置 `KAYA_LIVE_AGENT_TESTS=1` 才执行(与 src-tauri
//! `agent_config.rs` 的 live 门同一旗标,对齐 `TEST_MODE=live` 惯例):
//!
//! ```sh
//! KAYA_LIVE_AGENT_TESTS=1 cargo test -p kaya-core --test agent_cli_live
//! ```
//!
//! 环境要求:本机真实安装四家 CLI(detect 不到即**失败**报告环境,
//! 不静默绿);`install_package_names_exist` 需要网络(npm registry /
//! brew);`codex_profile_exec_smoke` 需要 ~/.codex/kaya.config.toml
//! 已配置(Agents 面板对 codex 做过一次模型配置即可),会真实调用一次
//! 第三方端点(消耗少量配额)。
//!
//! 覆盖动机:单元测试全部用假二进制 / 录制帧,catalog 的 detect 正则、
//! launch 命令、install 包名对真实 CLI 的契约没有任何锁定 —— CLI 改版
//! (`--version` 输出格式变化、包改名、launch 参数失效)会静默劣化。

use kaya_core::agents::catalog::{load_catalog, AgentEntry, InstallKind};
use kaya_core::agents::detect::{augmented_path, detect_agent, find_on_path_in, run_version};
use std::path::PathBuf;
use std::time::Duration;

const LIVE_FLAG: &str = "KAYA_LIVE_AGENT_TESTS";
/// 协同白名单里的四家 CLI。
const TARGET_IDS: [&str; 4] = ["claude-code", "kimi-code", "codex", "opencode"];

fn live_enabled() -> bool {
    std::env::var_os(LIVE_FLAG).is_some()
}

fn target_entries() -> Vec<AgentEntry> {
    let catalog = load_catalog();
    TARGET_IDS
        .iter()
        .map(|id| {
            catalog
                .agents
                .iter()
                .find(|a| a.id == *id)
                .unwrap_or_else(|| panic!("内置 catalog 缺少 {id}"))
                .clone()
        })
        .collect()
}

/// `x.y.z` 形态检查(不引 regex,版本号契约就这一行)。
fn looks_like_semver(v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

fn find_on_augmented(command: &str) -> Option<PathBuf> {
    find_on_path_in(command, &augmented_path())
}

/// detect 契约:四家真机可 detect,且 version_regex 能从真实 `--version`
/// 输出抓出 semver。CLI 改版输出格式 → 这里红,而不是 detect 静默变
/// 「未安装」。
#[test]
fn detect_finds_all_four_clis_with_semver() {
    if !live_enabled() {
        eprintln!("跳过:置 {LIVE_FLAG}=1 才执行真机 detect");
        return;
    }
    for entry in target_entries() {
        let result = detect_agent(&entry);
        assert!(
            result.installed,
            "{}: 真机未 detect 到 `{}`(live 套件要求四家已装;若已装则查 \
             augmented_path 候选与 detect.command 是否仍对)",
            entry.id, entry.detect.command
        );
        let version = result.version.unwrap_or_else(|| {
            panic!(
                "{}: detect 到但版本未解析 —— catalog 的 version_regex 很可能 \
                 已跟不上真实 `--version` 输出",
                entry.id
            )
        });
        assert!(
            looks_like_semver(&version),
            "{}: 解析出的版本 {version:?} 不是 x.y.z 形态",
            entry.id
        );
        eprintln!("{} => {} ({})", entry.id, entry.detect.command, version);
    }
}

/// launch 契约:启动命令的首 token 在增强 PATH 上可解析(codex 的
/// `codex --profile kaya` 取 `codex`)。launch 命令改名/卸载 → 这里红。
#[test]
fn launch_command_binary_resolvable() {
    if !live_enabled() {
        eprintln!("跳过:置 {LIVE_FLAG}=1 才执行真机 launch 解析");
        return;
    }
    for entry in target_entries() {
        let token0 = entry
            .launch
            .command
            .split_whitespace()
            .next()
            .expect("launch.command 非空(catalog 结构测试已锁)");
        assert!(
            find_on_augmented(token0).is_some(),
            "{}: launch 命令 `{token0}` 在 augmented PATH 上不可解析",
            entry.id
        );
    }
}

/// install 契约:catalog 声明的 npm 包名 / brew formula 真实存在(联网)。
/// 包改名/下架 → 这里红(此前只有「字段非空」断言,包名错了无测试感知)。
#[test]
fn install_package_names_exist() {
    if !live_enabled() {
        eprintln!("跳过:置 {LIVE_FLAG}=1 才执行 install 包名核验");
        return;
    }
    let npm = find_on_augmented("npm");
    let brew = find_on_augmented("brew");
    for entry in target_entries() {
        for method in &entry.install.methods {
            match method.kind {
                InstallKind::Npm => {
                    let pkg = method.package.as_deref().expect("npm 方式带 package");
                    let npm = npm.as_ref().expect("live 环境要求 npm 可用");
                    let out = run_version(
                        npm,
                        &["view".into(), pkg.into(), "version".into()],
                        Duration::from_secs(60),
                    )
                    .unwrap_or_else(|| panic!("{}: `npm view {pkg} version` 超时/失败", entry.id));
                    assert!(
                        out.lines().any(|l| looks_like_semver(l.trim())),
                        "{}: `npm view {pkg} version` 输出无 semver(包不存在?): {out}",
                        entry.id
                    );
                }
                InstallKind::Brew => {
                    // brew 不在所有 live 环境都有:缺 brew 时跳过该方式的
                    // 核验(npm 行已兜底包名真实性)。
                    let Some(brew) = &brew else { continue };
                    let formula = method.formula.as_deref().expect("brew 方式带 formula");
                    let mut args = vec!["info".into(), formula.into()];
                    if method.cask {
                        args.push("--cask".into());
                    }
                    let out = run_version(brew, &args, Duration::from_secs(60))
                        .unwrap_or_else(|| panic!("{}: `brew info {formula}` 超时/失败", entry.id));
                    assert!(
                        !out.contains("No formulae or casks found"),
                        "{}: brew 找不到 {formula}: {out}",
                        entry.id
                    );
                }
                InstallKind::Script => {
                    // script 方式是一个 URL,联网核验交给 curl HEAD 太重,
                    // 且 script 永不支持 uninstall(catalog 语义已锁),跳过。
                }
            }
        }
    }
}

/// codex profile 契约(方案 B 的真机端):`codex --profile kaya` 真能跑通
/// 第三方端点。这是四个 launch 命令里唯一带参数形态的,也是 2.2.0 方案 B
/// 的核心行为 —— profile 文件解析、[model_providers] 表、bearer 鉴权
/// 任何一环被 codex 改版破坏,这里红。
#[test]
fn codex_profile_exec_smoke() {
    if !live_enabled() {
        eprintln!("跳过:置 {LIVE_FLAG}=1 才执行 codex profile 冒烟");
        return;
    }
    let home = dirs_like_home();
    assert!(
        home.join("kaya.config.toml").exists(),
        "未找到 ~/.codex/kaya.config.toml —— 先在 Agents 面板对 codex \
         做一次模型配置(方案 B 后配置落 profile 文件)"
    );
    let codex = find_on_augmented("codex").expect("live 环境要求 codex 可用");
    let out = run_version(
        &codex,
        &[
            "--profile".into(),
            "kaya".into(),
            "exec".into(),
            "--skip-git-repo-check".into(),
            "reply with exactly: ok".into(),
        ],
        Duration::from_secs(180),
    )
    .expect("codex --profile kaya exec 超时(180s)或被 kill");
    assert!(
        out.to_lowercase().contains("ok"),
        "codex profile exec 输出不符合预期: {out}"
    );
}

/// codex 的 CODEX_HOME 语义:配置目录本身(尊重 $CODEX_HOME,缺省 ~/.codex),
/// 与 agents/config.rs 的 codex_home 解析同规则的最小复刻 —— 只服务本套件
/// 的 profile 存在性检查,不复用私有实现以免测试与实现互相牵着走。
fn dirs_like_home() -> PathBuf {
    if let Some(p) = std::env::var_os("CODEX_HOME") {
        return PathBuf::from(p);
    }
    PathBuf::from(std::env::var_os("HOME").expect("HOME 已设置")).join(".codex")
}
