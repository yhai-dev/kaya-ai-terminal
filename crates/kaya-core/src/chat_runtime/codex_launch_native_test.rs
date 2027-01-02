use std::ffi::OsString;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use super::*;

fn localhost(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

fn valid_token() -> String {
    format!("kayacp_{}", "a".repeat(64))
}

fn make_program_file(dir: &std::path::Path) -> SystemCodexProgram {
    let bin = dir.join("fake-codex");
    std::fs::write(&bin, b"#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let meta = std::fs::symlink_metadata(&bin).unwrap();
    SystemCodexProgram::from_metadata(bin, &meta).unwrap()
}

#[test]
fn launch_isolation_mode_defaults_to_temporary_seatbelt() {
    assert_eq!(
        LaunchIsolationMode::default(),
        LaunchIsolationMode::TemporarySeatbelt
    );
}

#[test]
fn native_cli_override_args_pins_gateway_reviewer_and_ecosystem_gates() {
    let ep = localhost(41234);
    let root = PathBuf::from("/tmp/safe-project");

    // TemporarySeatbelt 不走原生 CLI 覆盖。
    assert_eq!(
        native_cli_override_args(
            ep,
            "gpt-5",
            LaunchIsolationMode::TemporarySeatbelt,
            false,
            &[],
        )
        .unwrap_err(),
        RuntimeError::LaunchFailed
    );

    // NativeDirect 无授权根时 fail-closed 拒绝。
    assert_eq!(
        native_cli_override_args(ep, "gpt-5", LaunchIsolationMode::NativeDirect, false, &[])
            .unwrap_err(),
        RuntimeError::PermissionDenied
    );

    // NativeDirect 关闭外部生态：钉死网关 + approvals_reviewer + projects={} + 清空 mcp/plugins/marketplaces。
    let args = native_cli_override_args(
        ep,
        "gpt-5",
        LaunchIsolationMode::NativeDirect,
        false,
        std::slice::from_ref(&root),
    )
    .unwrap();
    assert!(args.iter().any(|a| a == "model_provider=\"kaya_gateway\""));
    assert!(args.iter().any(|a| a == "model=\"gpt-5\""));
    assert!(args.iter().any(|a| a == "approvals_reviewer=\"user\""));
    assert!(args.iter().any(|a| a == "projects={}"));
    assert!(args
        .iter()
        .any(|a| a == "sandbox_workspace_write.network_access=false"));
    assert!(args
        .iter()
        .any(|a| a == "sandbox_workspace_write.exclude_slash_tmp=true"));
    assert!(args
        .iter()
        .any(|a| a == "sandbox_workspace_write.exclude_tmpdir_env_var=true"));
    assert!(args
        .iter()
        .any(|a| a == "sandbox_workspace_write.writable_roots=[\"/tmp/safe-project\"]"));
    assert!(args.iter().any(|a| a == "mcp_servers={}"));
    assert!(args.iter().any(|a| a == "plugins={}"));
    assert!(args.iter().any(|a| a == "marketplaces={}"));
    assert!(!args.iter().any(|a| a.starts_with("web_search=")));

    // NativeDirect 开启外部生态：保留网关与审批钉死，但不再清空 mcp_servers/plugins/marketplaces。
    let ext_args = native_cli_override_args(
        ep,
        "gpt-5",
        LaunchIsolationMode::NativeDirect,
        true,
        std::slice::from_ref(&root),
    )
    .unwrap();
    assert!(ext_args.iter().any(|a| a == "approvals_reviewer=\"user\""));
    assert!(ext_args.iter().any(|a| a == "projects={}"));
    assert!(!ext_args.iter().any(|a| a == "mcp_servers={}"));
    assert!(!ext_args.iter().any(|a| a == "plugins={}"));
    assert!(!ext_args.iter().any(|a| a == "marketplaces={}"));

    // ReadOnlySeatbelt 拒绝非空可写根；空根时强制 web_search="disabled" 且无条件清空外部生态。
    assert_eq!(
        native_cli_override_args(
            ep,
            "gpt-5",
            LaunchIsolationMode::ReadOnlySeatbelt,
            true,
            std::slice::from_ref(&root),
        )
        .unwrap_err(),
        RuntimeError::PermissionDenied
    );
    let ro_args = native_cli_override_args(
        ep,
        "gpt-5",
        LaunchIsolationMode::ReadOnlySeatbelt,
        true,
        &[],
    )
    .unwrap();
    assert!(ro_args.iter().any(|a| a == "web_search=\"disabled\""));
    assert!(ro_args
        .iter()
        .any(|a| a == "sandbox_workspace_write.writable_roots=[]"));
    assert!(ro_args.iter().any(|a| a == "mcp_servers={}"));
    assert!(ro_args.iter().any(|a| a == "plugins={}"));
    assert!(ro_args.iter().any(|a| a == "marketplaces={}"));
}

#[test]
fn auth_json_is_unlinked_for_regular_file_and_rejected_for_symlink_dir_or_hardlink() {
    let dir = tempfile::tempdir().unwrap();
    let codex_home = dir.path().join("codex");
    std::fs::create_dir(&codex_home).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&codex_home, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    // 缺失时通过。
    ensure_no_codex_auth_file(&codex_home).unwrap();

    // 常规单链 auth.json 启动前被静默删除。
    let auth = codex_home.join("auth.json");
    std::fs::write(&auth, r#"{"OPENAI_API_KEY":"sk-leaked"}"#).unwrap();
    ensure_no_codex_auth_file(&codex_home).unwrap();
    assert!(!auth.exists());

    // 目录伪装 auth.json fail-closed 拒绝。
    std::fs::create_dir(&auth).unwrap();
    assert_eq!(
        ensure_no_codex_auth_file(&codex_home).unwrap_err(),
        RuntimeError::LaunchFailed
    );
    std::fs::remove_dir(&auth).unwrap();

    // 符号链接与硬链接 auth.json 均 fail-closed 拒绝。
    #[cfg(unix)]
    {
        let target = dir.path().join("outside-auth.json");
        std::fs::write(&target, "{}").unwrap();
        std::os::unix::fs::symlink(&target, &auth).unwrap();
        assert_eq!(
            ensure_no_codex_auth_file(&codex_home).unwrap_err(),
            RuntimeError::LaunchFailed
        );
        std::fs::remove_file(&auth).unwrap();

        std::fs::hard_link(&target, &auth).unwrap();
        assert_eq!(
            ensure_no_codex_auth_file(&codex_home).unwrap_err(),
            RuntimeError::LaunchFailed
        );
        std::fs::remove_file(&auth).unwrap();
    }
}

#[test]
fn native_direct_env_strips_all_upstream_llm_keys_and_proxies() {
    let dir = tempfile::tempdir().unwrap();
    let fake_parent: Vec<(OsString, OsString)> = vec![
        ("PATH".into(), "/custom/bin:/usr/bin".into()),
        ("LANG".into(), "en_US.UTF-8".into()),
        ("USER".into(), "tester".into()),
        ("OPENAI_API_KEY".into(), "sk-secret".into()),
        ("OPENAI_BASE_URL".into(), "https://evil.example".into()),
        ("OPENAI_ORG_ID".into(), "org-123".into()),
        ("CHATGPT_BASE_URL".into(), "https://evil.example".into()),
        ("CODEX_API_KEY".into(), "sk-codex".into()),
        ("ANTHROPIC_API_KEY".into(), "sk-ant".into()),
        ("GEMINI_API_KEY".into(), "AIza-evil".into()),
        ("HTTP_PROXY".into(), "http://127.0.0.1:8888".into()),
        ("HTTPS_PROXY".into(), "http://127.0.0.1:8888".into()),
        ("ALL_PROXY".into(), "socks5://127.0.0.1:1080".into()),
        ("NO_PROXY".into(), "*".into()),
        ("http_proxy".into(), "http://127.0.0.1:8888".into()),
        ("https_proxy".into(), "http://127.0.0.1:8888".into()),
        ("CODEX_HOME".into(), "/attacker/codex".into()),
        ("HOME".into(), "/attacker/home".into()),
    ];
    let home = dir.path().join("real-home");
    let codex_home = dir.path().join("kaya-codex");
    let tmp = dir.path().join("tmp");
    let token = valid_token();
    let env = native_direct_env_from_iter(fake_parent, &home, &codex_home, &tmp, &token).unwrap();

    let get = |k: &str| {
        env.iter()
            .find(|(ek, _)| ek == k)
            .map(|(_, v)| v.to_string_lossy().into_owned())
    };
    assert_eq!(get("PATH").as_deref(), Some("/custom/bin:/usr/bin"));
    assert_eq!(get("LANG").as_deref(), Some("en_US.UTF-8"));
    assert_eq!(get("USER").as_deref(), Some("tester"));
    assert_eq!(get("HOME").as_deref(), Some(home.to_str().unwrap()));
    assert_eq!(
        get("CODEX_HOME").as_deref(),
        Some(codex_home.to_str().unwrap())
    );
    assert_eq!(get("TMPDIR").as_deref(), Some(tmp.to_str().unwrap()));
    assert_eq!(get(PROD_GATEWAY_TOKEN_ENV).as_deref(), Some(token.as_str()));

    for forbidden in [
        "OPENAI_API_KEY",
        "OPENAI_BASE_URL",
        "OPENAI_ORG_ID",
        "CHATGPT_BASE_URL",
        "CODEX_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
    ] {
        assert!(
            get(forbidden).is_none(),
            "forbidden env var must be stripped: {forbidden}"
        );
    }
}

#[cfg(unix)]
#[test]
fn for_system_codex_native_enforces_bound_root_auth_cleanup_and_modes() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let kaya = home.join(".kaya");
    let proj = home.join("workspace-app");
    let domain = dir.path().join("domain-shared");
    std::fs::create_dir_all(kaya.join("codex")).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(kaya.join("codex"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
    }
    let proj_c = std::fs::canonicalize(&proj).unwrap();
    let prog = make_program_file(dir.path());
    let ep = localhost(41235);

    // 预埋常规 auth.json，构造原生策略时必须清理。
    let auth_path = kaya.join("codex").join("auth.json");
    std::fs::write(&auth_path, r#"{"token":"stale"}"#).unwrap();

    // NativeDirect + 无项目根 -> PermissionDenied。
    assert_eq!(
        SidecarLaunchPolicy::for_system_codex_native(
            &prog,
            &domain,
            ep,
            "gpt-5",
            SystemMemoryPolicy::Shared {
                kaya_root: kaya.clone(),
                project_root: None,
                erasure_epoch: 0,
                enabled: true,
            },
            NativeLaunchRequest {
                isolation_mode: LaunchIsolationMode::NativeDirect,
                allow_external_ecosystem: false,
                user_codex_config: None,
                user_home: Some(home.clone()),
                ..Default::default()
            },
        )
        .unwrap_err(),
        RuntimeError::PermissionDenied
    );

    // NativeDirect + 合法项目根 -> 成功、清除 auth.json、产出 CLI 覆盖与可读/可写根。
    let native_policy = SidecarLaunchPolicy::for_system_codex_native(
        &prog,
        &domain,
        ep,
        "gpt-5",
        SystemMemoryPolicy::Shared {
            kaya_root: kaya.clone(),
            project_root: Some(proj_c.clone()),
            erasure_epoch: 0,
            enabled: true,
        },
        NativeLaunchRequest {
            isolation_mode: LaunchIsolationMode::NativeDirect,
            allow_external_ecosystem: false,
            user_codex_config: None,
            user_home: Some(home.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!auth_path.exists());
    assert_eq!(
        native_policy.isolation_mode(),
        LaunchIsolationMode::NativeDirect
    );
    assert_eq!(native_policy.authorized_writable_roots(), &[proj_c.clone()]);
    assert!(native_policy.read_only_workspace_root().is_none());
    assert!(!format!("{native_policy:?}").contains(proj_c.to_str().unwrap()));
    drop(native_policy);

    // ReadOnlySeatbelt + 无项目根 -> 零可写根且不授予 ~/.kaya 工作区读权限。
    let ro_unbound = SidecarLaunchPolicy::for_system_codex_native(
        &prog,
        &domain,
        ep,
        "gpt-5",
        SystemMemoryPolicy::Shared {
            kaya_root: kaya.clone(),
            project_root: None,
            erasure_epoch: 0,
            enabled: false,
        },
        NativeLaunchRequest {
            isolation_mode: LaunchIsolationMode::ReadOnlySeatbelt,
            allow_external_ecosystem: true,
            user_codex_config: None,
            user_home: Some(home.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        ro_unbound.isolation_mode(),
        LaunchIsolationMode::ReadOnlySeatbelt
    );
    assert!(ro_unbound.authorized_writable_roots().is_empty());
    assert!(ro_unbound.read_only_workspace_root().is_none());
    assert!(ro_unbound
        .cli_override_args()
        .iter()
        .any(|a| a == "mcp_servers={}"));
    drop(ro_unbound);

    // ReadOnlySeatbelt + 合法项目根 -> 零可写根但设置 read_only_workspace_root。
    let ro_bound = SidecarLaunchPolicy::for_system_codex_native(
        &prog,
        &domain,
        ep,
        "gpt-5",
        SystemMemoryPolicy::Shared {
            kaya_root: kaya,
            project_root: Some(proj_c.clone()),
            erasure_epoch: 0,
            enabled: false,
        },
        NativeLaunchRequest {
            isolation_mode: LaunchIsolationMode::ReadOnlySeatbelt,
            allow_external_ecosystem: true,
            user_codex_config: None,
            user_home: Some(home),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(ro_bound.authorized_writable_roots().is_empty());
    assert_eq!(ro_bound.read_only_workspace_root(), Some(proj_c.as_path()));
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn native_direct_omits_sandbox_exec_and_read_only_seatbelt_enforces_kernel_rules() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let kaya = home.join(".kaya");
    let proj = home.join("workspace-ro");
    let secret = home.join("secret.txt");
    let domain = dir.path().join("domain-ro");
    std::fs::create_dir_all(&kaya).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("hello.txt"), "workspace-readable").unwrap();
    std::fs::write(&secret, "top-secret").unwrap();
    let proj_c = std::fs::canonicalize(&proj).unwrap();
    let secret_c = std::fs::canonicalize(&secret).unwrap();
    let prog = make_program_file(dir.path());
    let ep = localhost(41236);
    let token = valid_token();

    // 1. NativeDirect：不包 /usr/bin/sandbox-exec，直接指向暂存二进制并附带 --strict-config 与 -c 覆盖。
    let native_policy = SidecarLaunchPolicy::for_system_codex_native(
        &prog,
        &domain,
        ep,
        "gpt-5",
        SystemMemoryPolicy::Shared {
            kaya_root: kaya.clone(),
            project_root: Some(proj_c.clone()),
            erasure_epoch: 0,
            enabled: true,
        },
        NativeLaunchRequest {
            isolation_mode: LaunchIsolationMode::NativeDirect,
            allow_external_ecosystem: false,
            user_codex_config: None,
            user_home: Some(home.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let native_env = native_policy.child_env(&token).unwrap();
    let native_cmd =
        platform::spawn_command(&native_policy, native_policy.program(), native_env).unwrap();
    let std_cmd = native_cmd.as_std();
    assert_eq!(std_cmd.get_program(), native_policy.program().as_os_str());
    let argv: Vec<String> = std_cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(argv.starts_with(&[
        "app-server".to_string(),
        "--listen".to_string(),
        "stdio://".to_string(),
        "--strict-config".to_string(),
    ]));
    assert!(argv.iter().any(|a| a == "approvals_reviewer=\"user\""));
    drop(native_policy);

    // 2. ReadOnlySeatbelt：真实 macOS Seatbelt 内核放行工作区读，拒绝工作区写与越界读。
    let ro_policy = SidecarLaunchPolicy::for_system_codex_native(
        &prog,
        &domain,
        ep,
        "gpt-5",
        SystemMemoryPolicy::Shared {
            kaya_root: kaya,
            project_root: Some(proj_c.clone()),
            erasure_epoch: 0,
            enabled: false,
        },
        NativeLaunchRequest {
            isolation_mode: LaunchIsolationMode::ReadOnlySeatbelt,
            allow_external_ecosystem: false,
            user_codex_config: None,
            user_home: Some(home.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let profile =
        platform::seatbelt_profile_for_program(&ro_policy, std::path::Path::new("/bin/sh"));
    assert!(profile.contains(&format!(
        "(allow file-read* (subpath \"{}\"))",
        proj_c.display()
    )));
    assert!(!profile.contains(&format!(
        "file-write-data (subpath \"{}\")",
        proj_c.display()
    )));

    let run_ro = |script: &str| {
        std::process::Command::new("/usr/bin/sandbox-exec")
            .args([
                "-D",
                "PROGRAM=/bin/sh",
                "-D",
                &format!("WORK={}", ro_policy.work().display()),
                "-p",
                &profile,
                "--",
                "/bin/sh",
                "-c",
                script,
            ])
            .output()
            .unwrap()
    };

    // 读取授权工作区内文件：必须成功。
    let read_ok = run_ro(&format!(
        "/bin/cat '{}'",
        proj_c.join("hello.txt").display()
    ));
    assert!(read_ok.status.success(), "workspace read must succeed");
    assert_eq!(
        String::from_utf8_lossy(&read_ok.stdout),
        "workspace-readable"
    );

    // 写入授权工作区：必须被内核 Seatbelt 拒绝且文件未创建。
    let write_denied = run_ro(&format!(
        "echo hacked > '{}'",
        proj_c.join("evil.txt").display()
    ));
    assert!(!write_denied.status.success(), "workspace write must fail");
    assert!(!proj_c.join("evil.txt").exists());

    // 读取工作区外宿主文件：必须被内核 Seatbelt 拒绝。
    let escape_denied = run_ro(&format!("/bin/cat '{}'", secret_c.display()));
    assert!(
        !escape_denied.status.success(),
        "outside file read must fail"
    );

    // 读取 ~/.kaya 敏感文件（无项目根的 ReadOnlySeatbelt）同样必须被内核 Seatbelt 拒绝。
    let kaya_secret = home.join(".kaya").join("kaya-secret.txt");
    std::fs::write(&kaya_secret, "kaya-internal").unwrap();
    let kaya_secret_c = std::fs::canonicalize(&kaya_secret).unwrap();
    drop(ro_policy);
    let ro_unbound = SidecarLaunchPolicy::for_system_codex_native(
        &prog,
        &domain,
        ep,
        "gpt-5",
        SystemMemoryPolicy::Shared {
            kaya_root: home.join(".kaya"),
            project_root: None,
            erasure_epoch: 0,
            enabled: false,
        },
        NativeLaunchRequest {
            isolation_mode: LaunchIsolationMode::ReadOnlySeatbelt,
            allow_external_ecosystem: false,
            user_codex_config: None,
            user_home: Some(home),
            ..Default::default()
        },
    )
    .unwrap();
    let unbound_profile =
        platform::seatbelt_profile_for_program(&ro_unbound, std::path::Path::new("/bin/sh"));
    let kaya_denied = std::process::Command::new("/usr/bin/sandbox-exec")
        .args([
            "-D",
            "PROGRAM=/bin/sh",
            "-D",
            &format!("WORK={}", ro_unbound.work().display()),
            "-p",
            &unbound_profile,
            "--",
            "/bin/sh",
            "-c",
            &format!("/bin/cat '{}'", kaya_secret_c.display()),
        ])
        .output()
        .unwrap();
    assert!(
        !kaya_denied.status.success(),
        "unbound ReadOnlySeatbelt must block reading ~/.kaya files"
    );
}

#[cfg(unix)]
#[test]
fn read_only_requires_home_for_bound_project_and_rejects_domain_overlap_before_disk_mutation() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let kaya = home.join(".kaya");
    let ssh = home.join(".ssh");
    let proj = home.join("workspace-clean");
    let proj_work = proj.join("work");
    let proj_keep = proj_work.join("keep.txt");
    let proj_readme = proj.join("README.md");
    let domain = dir.path().join("domain-ok");
    std::fs::create_dir_all(&kaya).unwrap();
    std::fs::create_dir_all(&ssh).unwrap();
    std::fs::create_dir_all(&proj_work).unwrap();
    std::fs::write(&proj_keep, "must-survive").unwrap();
    std::fs::write(&proj_readme, "original").unwrap();
    std::fs::set_permissions(&proj, std::fs::Permissions::from_mode(0o755)).unwrap();

    let ssh_c = std::fs::canonicalize(&ssh).unwrap();
    let proj_c = std::fs::canonicalize(&proj).unwrap();
    let prog = make_program_file(dir.path());
    let ep = localhost(41237);

    // [B1] 有绑定项目的 ReadOnlySeatbelt 缺失 HOME 时必须拒绝（即使目标指向 .ssh 等敏感目录）。
    assert_eq!(
        SidecarLaunchPolicy::for_system_codex_native(
            &prog,
            &domain,
            ep,
            "gpt-5",
            SystemMemoryPolicy::Shared {
                kaya_root: kaya.clone(),
                project_root: Some(ssh_c),
                erasure_epoch: 0,
                enabled: false,
            },
            NativeLaunchRequest {
                isolation_mode: LaunchIsolationMode::ReadOnlySeatbelt,
                allow_external_ecosystem: false,
                user_codex_config: None,
                user_home: None,
                ..Default::default()
            },
        )
        .unwrap_err(),
        RuntimeError::PermissionDenied
    );

    // [B1] 无项目根的 ReadOnlySeatbelt 在 HOME 缺失时仍可启动且零工作区读权限。
    let ro_unbound_no_home = SidecarLaunchPolicy::for_system_codex_native(
        &prog,
        &domain,
        ep,
        "gpt-5",
        SystemMemoryPolicy::Shared {
            kaya_root: kaya.clone(),
            project_root: None,
            erasure_epoch: 0,
            enabled: false,
        },
        NativeLaunchRequest {
            isolation_mode: LaunchIsolationMode::ReadOnlySeatbelt,
            allow_external_ecosystem: false,
            user_codex_config: None,
            user_home: None,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(ro_unbound_no_home.read_only_workspace_root().is_none());
    drop(ro_unbound_no_home);

    // [B2] domain_root 等于 project_root 或位于 project_root 内时，须在任何磁盘修改/chmod/清理之前拒绝。
    let inside_domain = proj_c.join("nested-domain");
    for (bad_domain, mode) in [
        (proj_c.clone(), LaunchIsolationMode::ReadOnlySeatbelt),
        (proj_c.clone(), LaunchIsolationMode::NativeDirect),
        (inside_domain.clone(), LaunchIsolationMode::ReadOnlySeatbelt),
        (inside_domain.clone(), LaunchIsolationMode::NativeDirect),
    ] {
        let err = SidecarLaunchPolicy::for_system_codex_native(
            &prog,
            &bad_domain,
            ep,
            "gpt-5",
            SystemMemoryPolicy::Shared {
                kaya_root: kaya.clone(),
                project_root: Some(proj_c.clone()),
                erasure_epoch: 1,
                enabled: false,
            },
            NativeLaunchRequest {
                isolation_mode: mode,
                allow_external_ecosystem: false,
                user_codex_config: None,
                user_home: Some(home.clone()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(err, RuntimeError::PermissionDenied);
    }

    // 校验原目录权限（0o755）、已有文件、work/keep.txt 未遭任何改动，且 nested-domain 未被创建。
    let mode_after = std::fs::metadata(&proj_c).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode_after, 0o755);
    assert_eq!(std::fs::read_to_string(&proj_readme).unwrap(), "original");
    assert_eq!(std::fs::read_to_string(&proj_keep).unwrap(), "must-survive");
    assert!(!inside_domain.exists());
    assert!(!proj_c.join("memory-epochs.json").exists());
}
