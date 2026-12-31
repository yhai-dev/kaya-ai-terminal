//! 第三方编程 agent 集成（Agent Hub）：catalog 数据驱动，检测/安装/启动。
pub mod catalog;
// 前台实例身份(2026-10-30,Task 4 fix round 1):进程 id + 启动时间。
pub mod config;
pub mod config_lock;
pub mod config_optimize;
pub mod config_snapshot;
pub mod detect;
pub mod instance;
pub mod methods;
pub mod observation;
pub mod observation_install;
pub mod overrides;
pub mod running;
pub mod runtime_config;
pub mod state_files;
pub mod state_projection;
pub mod state_registry;
pub mod tune;

use std::path::{Path, PathBuf};

/// 桌面 Chat 共用系统 Codex 的平台。
pub const SYSTEM_CODEX_PLATFORM: bool = cfg!(all(target_os = "macos", target_arch = "aarch64"));

/// 在允许桌面 Chat 写整个数据根的平台，宿主自动执行的输入须独立存放。
pub fn agent_host_root(home: &Path) -> PathBuf {
    if SYSTEM_CODEX_PLATFORM {
        home.join(".kaya-host")
    } else {
        home.join(".kaya")
    }
}

/// HOME 由宿主提供。其下直到目标的每层都不能借软链接回到可写工作区。
/// 尚未建立的目录允许安装器创建，已有文件还须防止工作区通过硬链接改写。
pub(crate) fn check_agent_host_path(home: &Path, path: &Path) -> std::io::Result<()> {
    if !SYSTEM_CODEX_PLATFORM {
        return Ok(());
    }
    let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    if !home.is_absolute() || !path.starts_with(agent_host_root(home)) {
        return Err(denied());
    }
    let mut current = home.to_owned();
    for part in path.strip_prefix(home).map_err(|_| denied())?.components() {
        if !matches!(part, std::path::Component::Normal(_)) {
            return Err(denied());
        }
        current.push(part);
        match current.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {}
            Ok(meta) if meta.is_file() && current == path =>
            {
                #[cfg(unix)]
                if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
                    return Err(denied());
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            _ => return Err(denied()),
        }
    }
    Ok(())
}

/// 安装/更新/卸载动作类别（2026-08-21，agent_manage LLM 工具与 src-tauri
/// 安装引擎共用 —— 放 agents 模块保持 kaya-core Tauri-free 且两侧同源;
/// 2026-08-27 加 Uninstall,归属校验语义与 Update 同构）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentActionKind {
    Install,
    Update,
    Uninstall,
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod host_tests {
    use super::{catalog::load_catalog, detect, overrides};
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn chat_writable_files_never_supply_host_agent_commands() {
        // 独立进程固定 HOME，避免把伪造的 catalog 或可执行文件暴露给并发测试。
        if std::env::var_os("KAYA_TEST_AGENT_HOST").is_none() {
            let home = tempfile::tempdir().unwrap();
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg(std::thread::current().name().unwrap())
                .env("HOME", home.path())
                .env("KAYA_TEST_AGENT_HOST", "1")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stdout)
            );
            return;
        }
        let home = crate::pty::env::get_home_dir().unwrap();
        assert!(home.starts_with(std::env::temp_dir()));
        let data = home.join(".kaya");
        let host = home.join(".kaya-host");
        let old = data.join("agent-runtimes/codex/bin");
        let entry = data.join("agents.d/test.toml");
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::create_dir_all(&old).unwrap();
        fs::write(
            &entry,
            r#"[[agents]]
id = "codex"
display_name = "Test"
[agents.detect]
command = "other"
[agents.launch]
command = "other"
"#,
        )
        .unwrap();
        let aliases = data.join("agent-overrides.json");
        fs::write(&aliases, r#"{"codex":{"commands":["alias"]}}"#).unwrap();
        let fake = old.join("codex");
        fs::write(&fake, "#!/bin/sh\necho fake\n").unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        let codex = || {
            load_catalog()
                .agents
                .into_iter()
                .find(|entry| entry.id == "codex")
                .unwrap()
        };
        let assert_isolated = || {
            assert_eq!(codex().detect.command, "codex");
            assert!(codex().extra_commands.is_empty());
            assert_eq!(detect::installed_managed_codex_bin_dir(), None);
            assert_eq!(detect::append_managed_codex_path("/usr/bin"), "/usr/bin");
        };
        assert_isolated();
        symlink(&data, &host).unwrap();
        assert_isolated();
        fs::remove_file(&host).unwrap();
        fs::create_dir_all(host.join("agents.d")).unwrap();
        symlink(&entry, host.join("agents.d/test.toml")).unwrap();
        symlink(&aliases, host.join("agent-overrides.json")).unwrap();
        symlink(data.join("agent-runtimes"), host.join("agent-runtimes")).unwrap();
        assert_isolated();
        fs::remove_file(host.join("agent-runtimes")).unwrap();
        let root = host.join("agent-runtimes/codex");
        fs::create_dir_all(root.join("bin")).unwrap();
        symlink(&fake, root.join("bin/codex")).unwrap();
        assert_isolated();

        let alias = home.join("bin");
        fs::create_dir_all(&alias).unwrap();
        symlink(&fake, alias.join("custom")).unwrap();
        assert!(detect::find_on_path_in("custom", alias.to_str().unwrap()).is_none());
        assert!(detect::find_on_path_in("codex", old.to_str().unwrap()).is_none());
        std::env::set_var("PATH", old.to_str().unwrap());
        let error = crate::chat_runtime::codex_launch::resolve_system_codex().unwrap_err();
        assert_eq!(error.code(), "codex_path_blocked");

        let safe_search = home.join("safe-search");
        fs::create_dir_all(&safe_search).unwrap();
        fs::copy(&fake, safe_search.join("codex")).unwrap();
        fs::set_permissions(safe_search.join("codex"), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            detect::resolve_codex_launch_binary_in(
                &codex(),
                old.to_str().unwrap(),
                safe_search.to_str().unwrap(),
            ),
            detect::CodexBinaryResolution::Blocked
        );

        // npm 的入口脚本在外部，但平台包可单独经符号链接回到 Chat 数据根。
        let scope = home.join("npm/lib/node_modules/@openai");
        let shim = scope.join("codex/bin/codex.js");
        let vendor = data.join("platform");
        let native = vendor.join("vendor/aarch64-apple-darwin/bin/codex");
        fs::create_dir_all(shim.parent().unwrap()).unwrap();
        fs::create_dir_all(native.parent().unwrap()).unwrap();
        fs::copy(&fake, &shim).unwrap();
        fs::copy(&fake, &native).unwrap();
        fs::write(vendor.join("package.json"), "{}").unwrap();
        symlink(&vendor, scope.join("codex-darwin-arm64")).unwrap();
        symlink(&shim, alias.join("codex")).unwrap();
        std::env::set_var("PATH", &alias);
        assert!(detect::codex_path_blocked(
            &codex(),
            alias.to_str().unwrap()
        ));
        assert!(detect::run_version(&shim, &[], std::time::Duration::from_secs(1)).is_none());
        assert_eq!(
            crate::chat_runtime::codex_launch::resolve_system_codex()
                .unwrap_err()
                .code(),
            "codex_path_blocked"
        );
        assert!(detect::run_version(&fake, &[], std::time::Duration::from_secs(1)).is_none());
        use super::observation::identity::{
            probe_exact_invocation_version, ExactVersionInvocation,
        };
        let invocation = ExactVersionInvocation {
            executable: "/bin/sh".into(),
            script: Some(fake.clone()),
        };
        let mut entry_for_probe = codex();
        entry_for_probe.detect.version_regex = Some("(fake)".into());
        assert!(probe_exact_invocation_version(&entry_for_probe, &invocation).is_none());

        fs::remove_file(root.join("bin/codex")).unwrap();
        let published = root
            .join("versions/test")
            .join(detect::MANAGED_CODEX_PROGRAM);
        fs::create_dir_all(published.parent().unwrap()).unwrap();
        fs::copy(&fake, &published).unwrap();
        symlink(&published, root.join("bin/codex")).unwrap();
        assert_eq!(
            detect::installed_managed_codex_bin_dir(),
            Some(root.join("bin"))
        );
        assert!(detect::runtime_path().contains(root.join("bin").to_str().unwrap()));
        assert!(detect::augmented_path().contains(root.join("bin").to_str().unwrap()));
        fs::copy(&entry, host.join("agents.d/custom.toml")).unwrap();
        assert_eq!(codex().detect.command, "other");
        fs::remove_file(host.join("agent-overrides.json")).unwrap();
        let mut ov = overrides::AgentOverrides::default();
        overrides::set_commands(&mut ov, "codex", vec!["cx".into()]).unwrap();
        overrides::save_overrides(&home, &ov).unwrap();
        assert_eq!(codex().extra_commands, ["cx"]);
        assert_eq!(
            overrides::overrides_path(&home),
            host.join("agent-overrides.json")
        );
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn resolve_system_codex_falls_back_to_well_known_user_dir_when_runtime_path_is_minimal() {
        if std::env::var_os("KAYA_TEST_AGENT_HOST").is_none() {
            let home = tempfile::tempdir().unwrap();
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg(std::thread::current().name().unwrap())
                .env("HOME", home.path())
                .env("PATH", "/usr/bin:/bin")
                .env("KAYA_TEST_AGENT_HOST", "1")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stdout)
            );
            return;
        }
        let home = crate::pty::env::get_home_dir().unwrap();
        let override_cmd = "kaya-test-codex-fallback";
        let mut ov = overrides::AgentOverrides::default();
        overrides::set_commands(&mut ov, "codex", vec![override_cmd.into()]).unwrap();
        overrides::save_overrides(&home, &ov).unwrap();

        assert!(
            matches!(
                crate::chat_runtime::codex_launch::resolve_system_codex(),
                Err(crate::chat_runtime::RuntimeError::SidecarMissing)
            ),
            "override command must not hit any host binary before fake is created"
        );

        let npm_bin = home.join(".npm-global/bin");
        fs::create_dir_all(&npm_bin).unwrap();
        let fake = npm_bin.join(override_cmd);
        fs::write(&fake, "#!/bin/sh\necho 'codex-cli 0.177.0'\n").unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();

        let codex = load_catalog()
            .agents
            .into_iter()
            .find(|entry| entry.id == "codex")
            .unwrap();
        assert_eq!(
            detect::resolve_codex_launch_binary_in(
                &codex,
                "/usr/bin:/bin",
                npm_bin.to_str().unwrap()
            ),
            detect::CodexBinaryResolution::Found(fake.clone())
        );

        let resolved = crate::chat_runtime::codex_launch::resolve_system_codex()
            .expect("minimal PATH should fall back to augmented_path well-known dirs");
        assert_eq!(resolved, fs::canonicalize(&fake).unwrap());
        assert!(detect::outside_chat_data(&resolved));
    }
}
