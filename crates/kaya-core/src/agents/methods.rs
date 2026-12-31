//! 安装/更新方式的可用性判定 —— 后台引擎(src-tauri `prepare_action`)、
//! AgentsPanel 的 available/recommended 标记(`agents_list`)与 chat
//! agent_manage status 三方共用的单一来源。
//!
//! 背景(2026-08-22 review):此前 chat status 只看 npm/brew/curl 是否在
//! PATH,而引擎对 update 另有归属校验(select_npm_bin 的 sibling + 包归属、
//! brew_owns_package)—— 手动 dmg / script 装的 agent,chat 会向模型报告
//! 引擎必然拒绝的「可用更新途径」,面板的推荐标记同理可能指向点下去就落空
//! 的方式。判定收敛到 `ToolchainProbe`,三条路径同口径。

use std::path::{Path, PathBuf};

use super::catalog::{AgentEntry, InstallKind, InstallMethod};
use super::detect::{
    agent_path_candidates, brew_owns_package, brew_package_dirs, command_available, find_on_path,
    sibling_command,
};
use super::AgentActionKind;

/// 选择用来安装/更新该 agent 的 npm(2026-08-21,update 选错 npm 事故)。
///
/// 事故背景:此前直接用 PATH 上第一个 npm。用户机器上 /usr/local/bin 排在
/// nvm 前面时,拿到的是 root 所有的系统 npm —— 全局目录不可写(EACCES),
/// 即便可写也会装进另一个 prefix,detect 到的 agent 还是旧版。
///
/// 策略:
/// - agent 已安装(找到 bin):优先用 **bin 同目录的 npm**(npm 全局安装
///   的 CLI,它的 npm 一定在同一个 bin 目录)。update 额外要求该 npm 的
///   全局目录里确实装着这个包(npm_owns_package)——否则说明 agent 是
///   script/brew 装的,跑 `npm install -g` 只会装出第二份副本,此时返回
///   None 让方式选择落到 brew / script。
/// - agent 未安装:退回 PATH 上第一个 npm(与 detect 同一搜索 PATH)。
pub fn select_npm_bin(
    agent_bin: Option<&Path>,
    package: Option<&str>,
    action: AgentActionKind,
    path_fallback: Option<PathBuf>,
    windows: bool,
) -> Option<PathBuf> {
    // 未安装:没有「谁管理它」可言,退回 PATH 上第一个 npm
    let Some(bin) = agent_bin else {
        return path_fallback;
    };
    // 优先:bin 同目录的 npm(同一个全局布局,归属判定最可靠)。
    if let Some(npm) = sibling_command(bin, "npm") {
        // update / uninstall 都要求「是这个 npm 装的」:不归属就跑,
        // update 会装出第二份副本,uninstall 会误卸/报错 —— 语义同构。
        let owns = match (action, package) {
            (AgentActionKind::Update, Some(pkg)) | (AgentActionKind::Uninstall, Some(pkg)) => {
                super::detect::npm_owns_package(&npm, pkg)
            }
            _ => true,
        };
        return owns.then_some(npm);
    }
    // 2026-09-11(M1):bin 同目录无 npm 时的 fallback。Windows 默认 Node
    // 布局下 agent shim 在 `%APPDATA%\npm`,而 npm.cmd 在
    // `%ProgramFiles%\nodejs` —— sibling 找不到,旧实现直接判
    // update/uninstall 不可用。改用 PATH npm,归属校验改看 **agent bin
    // 所在全局 prefix**(Windows `bin/..` 即 prefix;unix `bin/../..`)的
    // node_modules:装在那里才说明是同一个 npm 全局布局。volta / yarn /
    // pnpm-global 等不会命中(它们的 prefix 下没有该 node_modules)→ 仍
    // 落到 brew/script,不误装第二份副本。
    let npm = path_fallback?;
    let owns = match (action, package) {
        (AgentActionKind::Update, Some(pkg)) | (AgentActionKind::Uninstall, Some(pkg)) => {
            agent_prefix_owns_package(bin, pkg, windows)
        }
        _ => true,
    };
    owns.then_some(npm)
}

/// agent bin 所在 npm 全局 prefix 的 `node_modules` 是否装着 `package`。
/// Windows: prefix = `bin/..`;unix: prefix = `bin/../..`。纯函数,macOS
/// host 可测 Windows 分支(M1,2026-09-11)。
fn agent_prefix_owns_package(bin: &Path, package: &str, windows: bool) -> bool {
    let prefix = if windows {
        bin.parent()
    } else {
        bin.parent().and_then(Path::parent)
    };
    prefix.is_some_and(|p| {
        let modules = if windows {
            p.join("node_modules")
        } else {
            p.join("lib").join("node_modules")
        };
        modules.join(package).is_dir()
    })
}

/// 本机工具链快照:probe 一次,判定该 agent 的全部安装/更新方式。
/// 字段公开(测试注入确定性快照,不依赖开发机真实盘面)。
#[derive(Debug, Clone, Default)]
pub struct ToolchainProbe {
    /// agent 自身 detect 命令的 PATH 命中(None = 未安装)
    pub agent_bin: Option<PathBuf>,
    /// PATH 上第一个 npm(select_npm_bin 在 agent 未安装时的回退项)
    pub path_npm: Option<PathBuf>,
    /// PATH 上的 brew。Codex 优先选拥有当前启动入口的 brew。
    pub path_brew: Option<PathBuf>,
    /// curl 是否可用(script 方式的前提)
    pub curl_available: bool,
    /// 是否 Windows 宿主(W3.2,2026-08-25):Script(sh -c)与 Brew 在
    /// Windows 不可执行,usable 据此门控。字段注入而不是 cfg! 直读,
    /// 保证 macOS host 可测 Windows 分支(显式 flavor 纯函数惯例)。
    pub windows_host: bool,
}

impl ToolchainProbe {
    /// 生产探测入口:走 augmented_path(与 detect、安装子进程 PATH 注入
    /// 同一搜索 PATH;纯 PATH 扫描,µs 级,可安全地在 spawn_blocking 外
    /// 每 agent 调一次)。
    pub fn probe(detect_command: &str) -> Self {
        Self {
            agent_bin: find_on_path(detect_command),
            path_npm: find_on_path("npm"),
            path_brew: find_on_path("brew"),
            curl_available: command_available("curl"),
            windows_host: cfg!(windows),
        }
    }

    /// Codex 的管理操作绑定实际启动入口（优先 runtime_path，查不到回退 augmented_path），其余 Agent 使用既有诊断顺序。
    pub fn probe_entry(entry: &AgentEntry) -> Self {
        if entry.id == "codex" {
            let rt = super::detect::runtime_path();
            let sp = super::detect::augmented_path();
            Self::probe_entry_with_paths(entry, Some(&rt), Some(&sp))
        } else {
            Self::probe_entry_with_paths(entry, None, None)
        }
    }

    #[cfg(test)]
    fn probe_entry_with_runtime_path(entry: &AgentEntry, codex_runtime_path: Option<&str>) -> Self {
        Self::probe_entry_with_paths(entry, codex_runtime_path, codex_runtime_path)
    }

    fn probe_entry_with_paths(
        entry: &AgentEntry,
        codex_runtime_path: Option<&str>,
        codex_search_path: Option<&str>,
    ) -> Self {
        let manager = |program| match codex_runtime_path {
            Some(rt) => super::detect::find_on_path_in(program, rt).or_else(|| {
                codex_search_path.and_then(|sp| super::detect::find_on_path_in(program, sp))
            }),
            None => find_on_path(program),
        };
        let agent_bin = match codex_runtime_path {
            Some(rt) => match super::detect::resolve_codex_launch_binary_in(
                entry,
                rt,
                codex_search_path.unwrap_or(rt),
            ) {
                super::detect::CodexBinaryResolution::Found(bin) => Some(bin),
                _ => None,
            },
            None => super::detect::find_agent_bin(entry),
        };
        let owning_brew = codex_runtime_path.and_then(|rt| {
            let binary = agent_bin.as_ref()?.canonicalize().ok()?;
            agent_path_candidates("brew", rt)
                .chain(
                    codex_search_path
                        .filter(|sp| *sp != rt)
                        .into_iter()
                        .flat_map(|sp| agent_path_candidates("brew", sp)),
                )
                .find(|brew| brew_owns_active_codex(brew, &binary))
        });
        Self {
            agent_bin,
            path_npm: manager("npm"),
            path_brew: owning_brew.or_else(|| manager("brew")),
            curl_available: command_available("curl"),
            windows_host: cfg!(windows),
        }
    }

    /// npm 方式实际会用的 npm bin(argv[0]);None = npm 方式不可用。
    pub fn npm_for(&self, m: &InstallMethod, action: AgentActionKind) -> Option<PathBuf> {
        if m.package.as_deref() == Some("@openai/codex")
            && action != AgentActionKind::Install
            && !self.windows_host
        {
            let prefix = self.codex_npm_prefix()?;
            if super::SYSTEM_CODEX_PLATFORM
                && action == AgentActionKind::Update
                && !codex_npm_can_update(&prefix)
            {
                return None;
            }
            let npm = prefix.join("bin/npm");
            return sibling_command(&npm, "npm").or_else(|| self.path_npm.clone());
        }
        select_npm_bin(
            self.agent_bin.as_deref(),
            m.package.as_deref(),
            action,
            self.path_npm.clone(),
            self.windows_host,
        )
    }

    /// npm 全局配置可能把操作指向另一份安装。由实际命中的 Codex shim 获取显式 prefix。
    pub fn codex_npm_prefix(&self) -> Option<PathBuf> {
        const SUFFIX: &str = "lib/node_modules/@openai/codex/bin/codex.js";
        let shim = self.agent_bin.as_ref()?.canonicalize().ok()?;
        if !shim.ends_with(SUFFIX) {
            return None;
        }
        shim.ancestors()
            .nth(Path::new(SUFFIX).components().count())
            .map(Path::to_owned)
    }

    pub fn owns_codex_cask(&self) -> bool {
        self.agent_bin
            .as_ref()
            .and_then(|path| path.canonicalize().ok())
            .is_some_and(|binary| {
                self.path_brew
                    .as_ref()
                    .is_some_and(|brew| brew_owns_active_codex(brew, &binary))
            })
    }

    /// 仅在当前 npm 安装归属不明确时阻止覆盖。
    pub fn codex_update_conflict(&self) -> bool {
        super::SYSTEM_CODEX_PLATFORM
            && !self.windows_host
            && self
                .codex_npm_prefix()
                .is_some_and(|prefix| !codex_npm_can_update(&prefix))
    }

    /// 某方式在该 action 下是否真正可执行 —— 后台引擎与 status/面板标记
    /// 的唯一判定入口。update / uninstall 额外要求归属校验通过
    /// (npm_owns_package / brew_owns_package):不是该管理器装的,update 跑了
    /// 只会装出第二份副本,uninstall 会误卸/报 not installed(2026-08-21
    /// 两起事故定下的规则;2026-08-27 uninstall 复用同一条)。
    pub fn usable(&self, m: &InstallMethod, action: AgentActionKind) -> bool {
        match m.kind {
            InstallKind::Brew if self.windows_host => false,
            InstallKind::Script if self.windows_host => false,
            InstallKind::Npm => self.npm_for(m, action).is_some(),
            InstallKind::Brew => match action {
                // install 不查归属(brew install 装的就是它)
                AgentActionKind::Install => self.path_brew.is_some(),
                // update / uninstall 都要求 brew 归属(2026-08-27 uninstall
                // 与 update 同构:不是 brew 装的不卸,防误删手动安装)。
                AgentActionKind::Update | AgentActionKind::Uninstall => {
                    if m.cask && m.formula.as_deref() == Some("codex") {
                        return self.owns_codex_cask();
                    }
                    self.path_brew.as_deref().is_some_and(|b| {
                        brew_owns_package(b, m.formula.as_deref().unwrap_or(""), m.cask)
                    })
                }
            },
            // script 装的没有反向操作(uninstall_command 返回 None,
            // usable_methods 已按 command_for 过滤;这里双保险)。
            InstallKind::Script => match action {
                AgentActionKind::Uninstall => false,
                _ => self.curl_available,
            },
        }
    }

    /// 过滤出「命令渲染得出 且 本机真正可执行」的方式,按 rank 升序
    /// (稳定排序,catalog 内同 rank 保持声明顺序)。调用方取首项即
    /// 引擎实际会选的方式。
    pub fn usable_methods<'a>(
        &self,
        entry: &'a AgentEntry,
        action: AgentActionKind,
    ) -> Vec<&'a InstallMethod> {
        // AGY 的原生更新在 CLI 内执行。安装脚本只用于安装动作。
        if entry.is_antigravity_cli() && action == AgentActionKind::Update {
            return Vec::new();
        }
        let mut ms: Vec<&InstallMethod> = entry
            .install
            .methods
            .iter()
            .filter(|m| m.command_for(action).is_some() && self.usable(m, action))
            .collect();
        ms.sort_by_key(|m| m.kind.rank());
        ms
    }
}

/// 只读当前入口所属的本地清单。版本缺失、格式不明时不猜测，也不运行安装脚本。
fn codex_npm_can_update(prefix: &Path) -> bool {
    let path = prefix.join("lib/node_modules/@openai/codex/package.json");
    let Ok(meta) = path.symlink_metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return false;
    }
    let Some(manifest) = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    else {
        return false;
    };
    manifest["name"] == "@openai/codex"
        && manifest["version"]
            .as_str()
            .is_some_and(|version| semver::Version::parse(version).is_ok())
}

fn brew_owns_active_codex(brew: &Path, canonical_binary: &Path) -> bool {
    brew_package_dirs(brew, "codex", true)
        .filter_map(|dir| dir.canonicalize().ok())
        .any(|dir| canonical_binary.starts_with(dir))
}

/// npm 官方 registry 直连失败时的镜像(W3.3,2026-08-25):失败驱动
/// 重试,不做地区判断(镜像对海外用户同样无害)。
pub const NPM_MIRROR_REGISTRY: &str = "https://registry.npmmirror.com";

/// 判定 npm 失败输出是否为网络类(可镜像重试)。纯函数;只认 npm
/// 自己的错误前缀与 errno,业务错误(EACCES / 404 / 版本不存在)
/// 不重试 —— 重试必败的错误不该多烧一轮时间。
pub fn is_npm_network_failure(text: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "ECONNRESET",
        "ETIMEDOUT",
        "EAI_AGAIN",
        "ENETUNREACH",
        "ECONNREFUSED",
        "ECONNABORTED",
        "socket hang up",
        "npm error network",
    ];
    NEEDLES.iter().any(|n| text.contains(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_uses_the_official_installer_on_unix_and_manual_update() {
        let catalog = super::super::catalog::load_catalog_from(None);
        let entry = catalog
            .agents
            .iter()
            .find(|entry| entry.is_antigravity_cli())
            .unwrap();
        let mut probe = ToolchainProbe {
            curl_available: true,
            ..Default::default()
        };
        let install = probe.usable_methods(entry, AgentActionKind::Install);
        assert_eq!(install.len(), 1);
        assert_eq!(
            install[0].command().as_deref(),
            Some("curl -fsSL https://antigravity.google/cli/install.sh | bash")
        );
        assert!(probe
            .usable_methods(entry, AgentActionKind::Update)
            .is_empty());
        probe.windows_host = true;
        assert!(probe
            .usable_methods(entry, AgentActionKind::Install)
            .is_empty());
        assert!(probe
            .usable_methods(entry, AgentActionKind::Update)
            .is_empty());
    }

    fn method(
        kind: InstallKind,
        package: Option<&str>,
        formula: Option<&str>,
        cask: bool,
    ) -> InstallMethod {
        InstallMethod {
            kind,
            formula: formula.map(String::from),
            cask,
            package: package.map(String::from),
            url: None,
        }
    }

    // ─── select_npm_bin(2026-08-21 update 选错 npm 事故,自 agents_tauri 迁入)───

    #[cfg(unix)]
    fn make_exec(p: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(p, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// 造一个 nvm 式 prefix:bin/{claude,npm} + lib/node_modules/<pkg>(可选)。
    #[cfg(unix)]
    fn fake_npm_prefix(dir: &tempfile::TempDir, pkg: Option<&str>) -> std::path::PathBuf {
        let prefix = dir.path().join("v22.16.0");
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        make_exec(&prefix.join("bin/claude"));
        make_exec(&prefix.join("bin/npm"));
        if let Some(pkg) = pkg {
            std::fs::create_dir_all(prefix.join("lib/node_modules").join(pkg)).unwrap();
        }
        prefix
    }

    #[test]
    fn codex_npm_owner_accepts_valid_prereleases_and_rejects_unrelated_packages() {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("lib/node_modules/@openai/codex");
        std::fs::create_dir_all(&package).unwrap();
        for (name, version, accepted) in [
            ("@openai/codex", "0.178.0-alpha.1", true),
            ("@openai/codex", "1.2.3+build.1", true),
            ("@openai/codex", "1.2.3-", false),
            ("other", "0.178.0-alpha.1", false),
        ] {
            std::fs::write(
                package.join("package.json"),
                serde_json::json!({"name": name, "version": version}).to_string(),
            )
            .unwrap();
            assert_eq!(
                codex_npm_can_update(dir.path()),
                accepted,
                "{name}@{version}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn codex_update_and_uninstall_follow_the_effective_launcher() {
        use std::os::unix::fs::symlink;

        let _home = super::super::detect::test_home_guard();
        let dir = tempfile::tempdir().unwrap();
        let mut entry = super::super::catalog::load_catalog_from(None)
            .agents
            .into_iter()
            .find(|entry| entry.id == "codex")
            .unwrap();
        entry.extra_commands = vec!["cx".into()];
        let executable = |prefix: &Path| {
            let path = prefix.join("lib/node_modules/@openai/codex/bin/codex.js");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            make_exec(&path);
            std::fs::write(
                prefix.join("lib/node_modules/@openai/codex/package.json"),
                r#"{"name":"@openai/codex","version":"0.177.0"}"#,
            )
            .unwrap();
            path
        };
        let inactive_prefix = dir.path().join("inactive");
        let active_prefix = dir.path().join("active");
        let path_bin = dir.path().join("bin");
        std::fs::create_dir(&path_bin).unwrap();
        make_exec(&path_bin.join("npm"));
        symlink(executable(&inactive_prefix), path_bin.join("codex")).unwrap();
        let runtime_path = path_bin.to_str().unwrap();
        let probe = ToolchainProbe::probe_entry_with_runtime_path(&entry, Some(runtime_path));
        assert!(probe.agent_bin.is_none());
        for action in [AgentActionKind::Update, AgentActionKind::Uninstall] {
            assert!(probe.usable_methods(&entry, action).is_empty());
        }

        symlink(executable(&active_prefix), path_bin.join("cx")).unwrap();
        let probe = ToolchainProbe::probe_entry_with_runtime_path(&entry, Some(runtime_path));
        assert_eq!(
            probe.agent_bin.as_deref(),
            Some(path_bin.join("cx").as_path())
        );
        assert_eq!(
            probe.codex_npm_prefix(),
            Some(active_prefix.canonicalize().unwrap())
        );
        for action in [AgentActionKind::Update, AgentActionKind::Uninstall] {
            assert_eq!(probe.usable_methods(&entry, action).len(), 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn codex_probe_falls_back_to_search_path_when_runtime_path_misses() {
        use std::os::unix::fs::symlink;
        let _home = super::super::detect::test_home_guard();
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().join("npm-global");
        let bin_dir = prefix.join("bin");
        let shim = prefix.join("lib/node_modules/@openai/codex/bin/codex.js");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(shim.parent().unwrap()).unwrap();
        make_exec(&shim);
        make_exec(&bin_dir.join("npm"));
        std::fs::write(
            prefix.join("lib/node_modules/@openai/codex/package.json"),
            r#"{"name":"@openai/codex","version":"0.177.0"}"#,
        )
        .unwrap();
        symlink(&shim, bin_dir.join("codex")).unwrap();

        let empty_rt = dir.path().join("empty-rt");
        std::fs::create_dir(&empty_rt).unwrap();
        let entry = super::super::catalog::load_catalog_from(None)
            .agents
            .into_iter()
            .find(|entry| entry.id == "codex")
            .unwrap();

        let probe =
            ToolchainProbe::probe_entry_with_paths(&entry, empty_rt.to_str(), bin_dir.to_str());
        assert_eq!(
            probe.agent_bin.as_deref(),
            Some(bin_dir.join("codex").as_path())
        );
        assert_eq!(
            probe.codex_npm_prefix(),
            Some(prefix.canonicalize().unwrap())
        );
        assert_eq!(
            probe.path_npm.as_deref(),
            Some(bin_dir.join("npm").as_path())
        );
        for action in [AgentActionKind::Update, AgentActionKind::Uninstall] {
            assert_eq!(
                probe.usable_methods(&entry, action)[0].kind,
                InstallKind::Npm
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn select_npm_bin_update_prefers_sibling_npm_that_owns_package() {
        let _home = super::super::detect::test_home_guard();
        let dir = tempfile::tempdir().unwrap();
        let prefix = fake_npm_prefix(&dir, Some("@anthropic-ai/claude-code"));
        let agent_bin = prefix.join("bin/claude");
        let fallback = std::path::PathBuf::from("/usr/local/bin/npm");
        let picked = select_npm_bin(
            Some(agent_bin.as_path()),
            Some("@anthropic-ai/claude-code"),
            AgentActionKind::Update,
            Some(fallback),
            false,
        );
        assert_eq!(picked, Some(prefix.join("bin/npm")));
    }

    #[cfg(unix)]
    #[test]
    fn select_npm_bin_update_rejects_npm_when_package_not_owned() {
        let _home = super::super::detect::test_home_guard();
        // script 装的 agent:bin 旁边的 npm 全局目录里没这个包 ——
        // npm install -g 会装出第二份副本,update 不得选 npm。
        let dir = tempfile::tempdir().unwrap();
        let prefix = fake_npm_prefix(&dir, None);
        let agent_bin = prefix.join("bin/claude");
        let picked = select_npm_bin(
            Some(agent_bin.as_path()),
            Some("@anthropic-ai/claude-code"),
            AgentActionKind::Update,
            Some(std::path::PathBuf::from("/usr/local/bin/npm")),
            false,
        );
        assert_eq!(picked, None);
    }

    #[cfg(unix)]
    #[test]
    fn select_npm_bin_update_rejects_npm_when_no_sibling() {
        let _home = super::super::detect::test_home_guard();
        // brew cask / script 安装:bin 目录里没有 npm → npm 不可用。
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("homebrew/bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        make_exec(&bin_dir.join("claude"));
        let picked = select_npm_bin(
            Some(bin_dir.join("claude").as_path()),
            Some("@anthropic-ai/claude-code"),
            AgentActionKind::Update,
            Some(std::path::PathBuf::from("/usr/local/bin/npm")),
            false,
        );
        assert_eq!(picked, None);
    }

    #[cfg(unix)]
    #[test]
    fn select_npm_bin_install_uses_sibling_without_ownership_check() {
        let _home = super::super::detect::test_home_guard();
        // install 场景(重装已存在的 bin)不要求包归属。
        let dir = tempfile::tempdir().unwrap();
        let prefix = fake_npm_prefix(&dir, None);
        let agent_bin = prefix.join("bin/claude");
        let picked = select_npm_bin(
            Some(agent_bin.as_path()),
            Some("@anthropic-ai/claude-code"),
            AgentActionKind::Install,
            None,
            false,
        );
        assert_eq!(picked, Some(prefix.join("bin/npm")));
    }

    #[cfg(unix)]
    #[test]
    fn select_npm_bin_update_skips_ownership_when_package_unknown() {
        let _home = super::super::detect::test_home_guard();
        // catalog 里 npm 方法没写 package 时,update 不误拒同目录 npm
        // (无包可查,`_ => true` 分支;宁可照跑也不掉进 brew/script)。
        let dir = tempfile::tempdir().unwrap();
        let prefix = fake_npm_prefix(&dir, None);
        let agent_bin = prefix.join("bin/claude");
        let picked = select_npm_bin(
            Some(agent_bin.as_path()),
            None,
            AgentActionKind::Update,
            Some(std::path::PathBuf::from("/usr/local/bin/npm")),
            false,
        );
        assert_eq!(picked, Some(prefix.join("bin/npm")));
    }

    #[test]
    fn select_npm_bin_falls_back_to_path_when_agent_not_installed() {
        let fallback = std::path::PathBuf::from("/usr/local/bin/npm");
        let picked = select_npm_bin(
            None,
            Some("@anthropic-ai/claude-code"),
            AgentActionKind::Install,
            Some(fallback.clone()),
            false,
        );
        assert_eq!(picked, Some(fallback));
        // PATH 上也没有 → None(npm 方式不可用)
        assert_eq!(
            select_npm_bin(None, Some("x"), AgentActionKind::Install, None, false),
            None
        );
    }

    #[test]
    fn select_npm_bin_windows_default_layout_falls_back_to_path_npm() {
        // 2026-09-11(M1):agent shim 在 `%APPDATA%\npm`(带 node_modules),
        // 而 npm.cmd 在 `%ProgramFiles%\nodejs` —— sibling 找不到,旧实现
        // 直接判 update 不可用。fallback 用 PATH npm + agent prefix 归属
        // 校验(Windows 注入, mac host 可测)。
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().join("AppData/Roaming/npm");
        std::fs::create_dir_all(prefix.join("node_modules/@moonshot-ai/kimi-code")).unwrap();
        std::fs::write(prefix.join("kimi.cmd"), "@echo off\n").unwrap();
        let path_npm = dir.path().join("Program Files/nodejs/npm.cmd");
        let picked = select_npm_bin(
            Some(&prefix.join("kimi.cmd")),
            Some("@moonshot-ai/kimi-code"),
            AgentActionKind::Update,
            Some(path_npm.clone()),
            true,
        );
        assert_eq!(picked, Some(path_npm));
        // 包不在 agent prefix(volta / yarn 等)→ 不认领,继续落到别的方式。
        let picked2 = select_npm_bin(
            Some(&prefix.join("kimi.cmd")),
            Some("@anthropic-ai/claude-code"),
            AgentActionKind::Update,
            Some(dir.path().join("Program Files/nodejs/npm.cmd")),
            true,
        );
        assert_eq!(picked2, None);
    }

    // ─── ToolchainProbe.usable / usable_methods ────────────────────────────

    #[cfg(unix)]
    #[test]
    fn usable_npm_install_ok_but_update_requires_ownership() {
        let _home = super::super::detect::test_home_guard();
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        make_exec(&bin_dir.join("my-agent"));
        make_exec(&bin_dir.join("npm"));
        // 全局目录里【没有】这个包(script 装的场景)
        let probe = ToolchainProbe {
            agent_bin: Some(bin_dir.join("my-agent")),
            path_npm: Some(bin_dir.join("npm")),
            path_brew: None,
            curl_available: false,
            windows_host: false,
        };
        let npm = method(InstallKind::Npm, Some("@x/my-agent"), None, false);
        assert!(
            probe.usable(&npm, AgentActionKind::Install),
            "install 不查归属"
        );
        assert!(
            !probe.usable(&npm, AgentActionKind::Update),
            "update 必须要求 npm 归属"
        );
        assert!(
            !probe.usable(&npm, AgentActionKind::Uninstall),
            "uninstall 同样必须要求 npm 归属(2026-08-27,防误卸手动安装)"
        );

        // 归属补上后 update / uninstall 放行
        std::fs::create_dir_all(dir.path().join("lib/node_modules/@x/my-agent")).unwrap();
        assert!(probe.usable(&npm, AgentActionKind::Update));
        assert!(probe.usable(&npm, AgentActionKind::Uninstall));
    }

    #[cfg(unix)]
    #[test]
    fn usable_brew_update_requires_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let brew = dir.path().join("bin/brew");
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        make_exec(&brew);
        let cask = method(InstallKind::Brew, None, Some("some-cask"), true);
        // brew 在但没有 Caskroom/some-cask:update 拒绝,install 放行
        let probe = ToolchainProbe {
            agent_bin: None,
            path_npm: None,
            path_brew: Some(brew.clone()),
            curl_available: false,
            windows_host: false,
        };
        assert!(!probe.usable(&cask, AgentActionKind::Update));
        assert!(!probe.usable(&cask, AgentActionKind::Uninstall));
        assert!(probe.usable(&cask, AgentActionKind::Install));
        // 补上归属后 update / uninstall 放行
        std::fs::create_dir_all(dir.path().join("Caskroom/some-cask")).unwrap();
        assert!(probe.usable(&cask, AgentActionKind::Update));
        assert!(probe.usable(&cask, AgentActionKind::Uninstall));
    }

    #[cfg(unix)]
    #[test]
    fn codex_brew_management_targets_the_selected_installation() {
        use std::os::unix::fs::symlink;

        let _home = super::super::detect::test_home_guard();
        let dir = tempfile::tempdir().unwrap();
        let install_cask = |name: &str| {
            let prefix = dir.path().join(name);
            let bin = prefix.join("bin");
            let program = prefix.join("Caskroom/codex/0.177.1/bin/codex");
            std::fs::create_dir_all(program.parent().unwrap()).unwrap();
            std::fs::create_dir(&bin).unwrap();
            make_exec(&program);
            make_exec(&bin.join("brew"));
            symlink(program, bin.join("codex")).unwrap();
            bin
        };
        let first = install_cask("first");
        let owner = install_cask("owner");
        let shortcut = dir.path().join("shortcut");
        std::fs::create_dir(&shortcut).unwrap();
        symlink(owner.join("codex"), shortcut.join("codex")).unwrap();
        let entry = super::super::catalog::load_catalog_from(None)
            .agents
            .into_iter()
            .find(|entry| entry.id == "codex")
            .unwrap();
        let path = std::env::join_paths([&shortcut, &first, &owner]).unwrap();
        let probe = ToolchainProbe::probe_entry_with_runtime_path(&entry, path.to_str());
        assert_eq!(probe.agent_bin, Some(shortcut.join("codex")));
        assert_eq!(probe.path_brew, Some(owner.join("brew")));
        let without_owner = std::env::join_paths([&shortcut, &first]).unwrap();
        let unavailable =
            ToolchainProbe::probe_entry_with_runtime_path(&entry, without_owner.to_str());
        for action in [AgentActionKind::Update, AgentActionKind::Uninstall] {
            assert!(!probe.codex_update_conflict());
            assert_eq!(
                probe.usable_methods(&entry, action)[0].kind,
                InstallKind::Brew
            );
            assert!(unavailable.usable_methods(&entry, action).is_empty());
        }
    }

    /// script 方式不支持卸载(2026-08-27):curl|bash 装的没有反向操作,
    /// 即使 curl 可用 usable 也恒 false。
    #[test]
    fn usable_script_uninstall_never_available() {
        let probe = ToolchainProbe {
            agent_bin: None,
            path_npm: None,
            path_brew: None,
            curl_available: true,
            windows_host: false,
        };
        let script = InstallMethod {
            kind: InstallKind::Script,
            formula: None,
            cask: false,
            package: None,
            url: Some("https://x.ai/install.sh".into()),
        };
        assert!(probe.usable(&script, AgentActionKind::Install));
        assert!(!probe.usable(&script, AgentActionKind::Uninstall));
    }

    #[test]
    fn usable_methods_sorts_by_rank_and_filters_unrenderable() {
        use crate::agents::catalog::{AgentEntry, DetectSpec, InstallSpec, LaunchSpec};
        let mut entry = AgentEntry {
            id: "t".into(),
            display_name: "T".into(),
            homepage: None,
            collaborative: false,
            interaction_patterns: Vec::new(),
            idle_patterns: Vec::new(),
            busy_patterns: Vec::new(),
            status_patterns: None,
            status_dimensions: Default::default(),
            detect: DetectSpec {
                command: "t".into(),
                aliases: Vec::new(),
                version_args: vec!["--version".into()],
                version_regex: None,
                app_bundle: None,
            },
            install: InstallSpec {
                methods: vec![
                    method(InstallKind::Script, None, None, false), // 无 url → 渲染不出,被滤掉
                    method(InstallKind::Npm, Some("t"), None, false),
                    method(InstallKind::Brew, None, Some("t"), false),
                ],
            },
            launch: LaunchSpec {
                command: "t".into(),
                resume_command: None,
            },
            extra_commands: Vec::new(),
        };
        // 未装 agent + PATH 有 npm 回退 → 只有 npm 可用(script 渲染不出,brew 不在)
        let probe = ToolchainProbe {
            agent_bin: None,
            path_npm: Some(PathBuf::from("/fake/npm")),
            path_brew: None,
            curl_available: false,
            windows_host: false,
        };
        let ms = probe.usable_methods(&entry, AgentActionKind::Install);
        assert_eq!(ms.len(), 1);
        assert_eq!(ms[0].kind, InstallKind::Npm);

        // npm/brew/curl 全可用 → 按 rank 升序:npm 在前(catalog 里声明顺序相反也稳)
        let mut probe_all = probe.clone();
        probe_all.path_brew = Some(PathBuf::from("/fake/brew"));
        probe_all.curl_available = true;
        entry.install.methods[0].url = Some("https://example.com/install.sh".into());
        let ms = probe_all.usable_methods(&entry, AgentActionKind::Install);
        let kinds: Vec<InstallKind> = ms.iter().map(|m| m.kind).collect();
        assert_eq!(
            kinds,
            vec![InstallKind::Npm, InstallKind::Brew, InstallKind::Script]
        );
        // 取首项即引擎实际会选的方式
        assert_eq!(ms.first().copied().map(|m| m.kind), Some(InstallKind::Npm));
    }

    // ─── usable 的 Windows 门控(W3.2,2026-08-25)——

    #[test]
    fn usable_windows_disables_script_and_brew_keeps_npm() {
        let probe = ToolchainProbe {
            agent_bin: None,
            path_npm: Some(PathBuf::from(r"C:\Program Files\nodejs\npm.cmd")),
            path_brew: Some(PathBuf::from("/fake/brew")),
            curl_available: true, // Win10+ 系统目录有 curl.exe
            windows_host: true,
        };
        let npm = method(InstallKind::Npm, Some("@x/a"), None, false);
        let brew = method(InstallKind::Brew, None, Some("a"), false);
        let script = method(InstallKind::Script, None, None, false);
        assert!(probe.usable(&npm, AgentActionKind::Install));
        assert!(
            !probe.usable(&brew, AgentActionKind::Install),
            "Windows 无 brew"
        );
        assert!(
            !probe.usable(&script, AgentActionKind::Install),
            "script 走 sh -c,Windows 无 sh"
        );
    }

    #[test]
    fn is_npm_network_failure_matches_npm_error_lines() {
        assert!(is_npm_network_failure("npm error code ECONNRESET"));
        assert!(is_npm_network_failure("npm error network request to https://registry.npmjs.org/x failed, reason: read ECONNRESET"));
        assert!(is_npm_network_failure("npm error code ETIMEDOUT"));
        assert!(is_npm_network_failure("npm error code EAI_AGAIN"));
        assert!(!is_npm_network_failure("npm error code EACCES"));
        assert!(!is_npm_network_failure("npm error 404 Not Found"));
    }
}
