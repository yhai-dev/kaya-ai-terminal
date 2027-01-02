use std::collections::HashMap;
use std::ffi::OsString;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use super::*;
use crate::chat_runtime::codex_ecosystem_config::is_protected_host_control_path;
use crate::chat_runtime::codex_native_guard::TrustIsolationTier;

fn ep(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

fn valid_token() -> String {
    format!("kayacp_{}", "a".repeat(64))
}

#[test]
fn native_cli_override_args_for_tier_supports_trusted_read_only_and_writable_and_locks_gateway() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();

    // TrustedNativeDirect + ReadOnly（空 roots）+ 开放外部生态
    let ro = native_cli_override_args_for_tier(
        ep(43201),
        "gpt-5",
        LaunchIsolationMode::NativeDirect,
        TrustIsolationTier::TrustedNativeDirect,
        true,
        &[],
    )
    .expect("TrustedNativeDirect ReadOnly with empty roots must succeed");
    assert!(ro.iter().any(|a| a == "model_provider=\"kaya_gateway\""));
    assert!(ro
        .iter()
        .any(|a| a == "sandbox_workspace_write.network_access=true"));
    assert!(ro
        .iter()
        .any(|a| a == "sandbox_workspace_write.exclude_slash_tmp=false"));
    assert!(ro
        .iter()
        .any(|a| a == "sandbox_workspace_write.exclude_tmpdir_env_var=false"));
    assert!(ro
        .iter()
        .any(|a| a == "sandbox_workspace_write.writable_roots=[]"));
    assert!(!ro.iter().any(|a| a.starts_with("web_search=")));
    assert!(!ro.iter().any(|a| a == "mcp_servers={}"));

    // TrustedNativeDirect + allow_ext=false 时必须清空外部生态
    let no_ext = native_cli_override_args_for_tier(
        ep(43201),
        "gpt-5",
        LaunchIsolationMode::NativeDirect,
        TrustIsolationTier::TrustedNativeDirect,
        false,
        std::slice::from_ref(&root),
    )
    .unwrap();
    assert!(no_ext.iter().any(|a| a == "mcp_servers={}"));
    assert!(no_ext.iter().any(|a| a == "plugins={}"));
    assert!(no_ext.iter().any(|a| a == "marketplaces={}"));

    // 反态：TrustedNativeDirect 拒绝 ReadOnlySeatbelt/TemporarySeatbelt 与相对路径
    assert_eq!(
        native_cli_override_args_for_tier(
            ep(43201),
            "gpt-5",
            LaunchIsolationMode::ReadOnlySeatbelt,
            TrustIsolationTier::TrustedNativeDirect,
            true,
            &[],
        ),
        Err(RuntimeError::PermissionDenied)
    );
    assert_eq!(
        native_cli_override_args_for_tier(
            ep(43201),
            "gpt-5",
            LaunchIsolationMode::NativeDirect,
            TrustIsolationTier::TrustedNativeDirect,
            true,
            &[PathBuf::from("relative/root")],
        ),
        Err(RuntimeError::PermissionDenied)
    );

    // UntrustedIsolatedSeatbelt 维持旧 ReadOnlySeatbelt 严锁行为
    let iso = native_cli_override_args_for_tier(
        ep(43201),
        "gpt-5",
        LaunchIsolationMode::ReadOnlySeatbelt,
        TrustIsolationTier::UntrustedIsolatedSeatbelt,
        true,
        &[],
    )
    .unwrap();
    assert!(iso.iter().any(|a| a == "web_search=\"disabled\""));
    assert!(iso
        .iter()
        .any(|a| a == "sandbox_workspace_write.network_access=false"));
    assert!(iso.iter().any(|a| a == "mcp_servers={}"));
}

#[test]
fn desktop_env_snapshot_merges_login_path_and_strips_upstream_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let home = std::fs::canonicalize(dir.path()).unwrap();
    let codex_home = home.join(".kaya/codex");
    let tmp = home.join("tmp");
    std::fs::create_dir_all(&codex_home).unwrap();
    std::fs::create_dir_all(&tmp).unwrap();

    let parent = vec![
        (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
        (OsString::from("LANG"), OsString::from("C")),
        (
            OsString::from("OPENAI_API_KEY"),
            OsString::from("sk-parent-secret"),
        ),
        (
            OsString::from("HTTP_PROXY"),
            OsString::from("http://127.0.0.1:9999"),
        ),
    ];
    let mut snap = HashMap::new();
    snap.insert("PATH".into(), "/custom/nvm/bin:/opt/homebrew/bin".into());
    snap.insert("LANG".into(), "zh_CN.UTF-8".into());
    snap.insert("ANTHROPIC_API_KEY".into(), "sk-ant-snap-secret".into());
    snap.insert("HTTPS_PROXY".into(), "http://evil:8080".into());

    let env = native_direct_env_with_snapshot(
        parent,
        Some(&snap),
        &home,
        &codex_home,
        &tmp,
        &valid_token(),
    )
    .unwrap();
    let map: HashMap<String, String> = env
        .into_iter()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();

    let path = map.get("PATH").expect("PATH present");
    assert!(path.starts_with("/custom/nvm/bin:/opt/homebrew/bin:"));
    assert!(path.contains("/opt/homebrew/sbin"));
    assert!(path.contains("/usr/sbin"));
    assert!(path.contains("/sbin"));
    assert_eq!(map.get("LANG").map(String::as_str), Some("zh_CN.UTF-8"));
    assert_eq!(
        map.get("HOME").map(String::as_str),
        Some(home.to_string_lossy().as_ref())
    );
    assert_eq!(
        map.get("TMPDIR").map(String::as_str),
        Some(tmp.to_string_lossy().as_ref())
    );
    assert!(!map.contains_key("OPENAI_API_KEY"));
    assert!(!map.contains_key("ANTHROPIC_API_KEY"));
    assert!(!map.contains_key("HTTP_PROXY"));
    assert!(!map.contains_key("HTTPS_PROXY"));
}

#[test]
fn trusted_native_policy_allows_home_empty_roots_and_migrates_tmpdir_and_cwd_out_of_kaya_host() {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let home = base.join("home");
    let kaya = home.join(".kaya");
    let domain = home.join(".kaya-host/codex-memory/domains/shared");
    let bin = base.join("fake-codex");
    std::fs::create_dir_all(&kaya).unwrap();
    std::fs::create_dir_all(&domain).unwrap();
    std::fs::write(&bin, b"#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let meta = std::fs::symlink_metadata(&bin).unwrap();
    let program = SystemCodexProgram::from_metadata(bin.clone(), &meta).unwrap();

    let mut snap = HashMap::new();
    snap.insert("PATH".into(), "/custom/tools/bin".into());

    // 1. ReadOnly（空 writable_roots）+ effective_cwd = $HOME 合法构建，不崩溃
    let ro_policy = SidecarLaunchPolicy::for_system_codex_native(
        &program,
        &domain,
        ep(43202),
        "gpt-5",
        SystemMemoryPolicy::Shared {
            kaya_root: kaya.clone(),
            project_root: Some(home.clone()),
            erasure_epoch: 1,
            enabled: true,
        },
        NativeLaunchRequest {
            isolation_mode: LaunchIsolationMode::NativeDirect,
            trusted_native_direct: true,
            writable_native_mode: false,
            allow_external_ecosystem: true,
            user_codex_config: None,
            user_home: Some(home.clone()),
            desktop_env_snapshot: Some(Arc::new(snap.clone())),
        },
    )
    .expect("TrustedNativeDirect ReadOnly on $HOME must succeed");
    assert!(ro_policy.is_trusted_native_direct());
    assert_eq!(
        ro_policy.isolation_mode(),
        LaunchIsolationMode::NativeDirect
    );
    assert_eq!(ro_policy.thread_cwd(), home.as_path());
    assert!(ro_policy.authorized_writable_roots().is_empty());

    let env = ro_policy.child_env(&valid_token()).unwrap();
    let tmp_val = env
        .iter()
        .find(|(k, _)| k == "TMPDIR")
        .map(|(_, v)| PathBuf::from(v))
        .expect("TMPDIR present");
    assert!(
        !tmp_val.starts_with(&domain)
            && !is_protected_host_control_path(&tmp_val, &kaya, Some(&home)),
        "NativeDirect TMPDIR must be outside ~/.kaya-host: {}",
        tmp_val.display()
    );
    let path_val = env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.to_string_lossy().into_owned())
        .unwrap();
    assert!(path_val.contains("/custom/tools/bin"));
    assert!(path_val.contains("/usr/sbin"));

    #[cfg(target_os = "macos")]
    {
        let cmd = codex_launch_macos::spawn_command(&ro_policy, &bin, env).expect(
            "macOS spawn_command must accept TrustedNativeDirect ReadOnly with empty roots",
        );
        assert_eq!(cmd.as_std().get_current_dir(), Some(home.as_path()));
    }
    drop(ro_policy);

    // 2. Writable ($HOME) 同样合法放行（单向域重叠允许 $HOME 祖先目录）
    let rw_policy = SidecarLaunchPolicy::for_system_codex_native(
        &program,
        &domain,
        ep(43202),
        "gpt-5",
        SystemMemoryPolicy::Shared {
            kaya_root: kaya.clone(),
            project_root: Some(home.clone()),
            erasure_epoch: 1,
            enabled: true,
        },
        NativeLaunchRequest {
            isolation_mode: LaunchIsolationMode::NativeDirect,
            trusted_native_direct: true,
            writable_native_mode: true,
            allow_external_ecosystem: true,
            user_codex_config: None,
            user_home: Some(home.clone()),
            desktop_env_snapshot: None,
        },
    )
    .expect("TrustedNativeDirect Writable on $HOME must succeed");
    assert_eq!(rw_policy.authorized_writable_roots(), &[home.clone()]);
    drop(rw_policy);

    // 3. 反态：禁止将 ~/.kaya/codex 或 ~/.kaya-host 作为 effective_cwd，禁止 TrustedNativeDirect + ReadOnlySeatbelt
    assert!(SidecarLaunchPolicy::for_system_codex_native(
        &program,
        &domain,
        ep(43202),
        "gpt-5",
        SystemMemoryPolicy::Shared {
            kaya_root: kaya.clone(),
            project_root: Some(domain.clone()),
            erasure_epoch: 1,
            enabled: true,
        },
        NativeLaunchRequest {
            isolation_mode: LaunchIsolationMode::NativeDirect,
            trusted_native_direct: true,
            writable_native_mode: true,
            allow_external_ecosystem: true,
            user_codex_config: None,
            user_home: Some(home.clone()),
            desktop_env_snapshot: None,
        },
    )
    .is_err());
    assert_eq!(
        SidecarLaunchPolicy::for_system_codex_native(
            &program,
            &domain,
            ep(43202),
            "gpt-5",
            SystemMemoryPolicy::Shared {
                kaya_root: kaya.clone(),
                project_root: Some(home.clone()),
                erasure_epoch: 1,
                enabled: true,
            },
            NativeLaunchRequest {
                isolation_mode: LaunchIsolationMode::ReadOnlySeatbelt,
                trusted_native_direct: true,
                writable_native_mode: false,
                allow_external_ecosystem: true,
                user_codex_config: None,
                user_home: Some(home.clone()),
                desktop_env_snapshot: None,
            },
        )
        .unwrap_err(),
        RuntimeError::PermissionDenied
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn reclaim_tree_with_timeouts_desktop_shell_budget_reaps_sigterm_ignoring_child_under_3s() {
    use std::time::Instant;
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.args(["-c", "trap '' TERM; sleep 30"]);
    cmd.process_group(0);
    let mut child = cmd.spawn().expect("spawn stubborn shell");
    let pid = child.id().expect("pid") as i32;
    let started_at = identity_started_at(pid);
    assert_ne!(started_at, 0);
    let anchor = ProcessIdentity { pid, started_at };
    let mut known = vec![anchor];

    let start = Instant::now();
    reclaim_tree_with_timeouts(
        anchor,
        &mut known,
        &mut child,
        None,
        false,
        ReclaimTimeouts::DESKTOP_SHELL,
    )
    .await
    .expect("reclaim_tree_with_timeouts must SIGKILL and reap stubborn child");
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "desktop_shell reclaim must complete under 3s (below TOOL_SETTLE_TIMEOUT=5s), took {elapsed:?}"
    );
}
