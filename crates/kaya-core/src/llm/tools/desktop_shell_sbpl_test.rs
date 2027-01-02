use std::collections::HashMap;

use super::*;

#[test]
fn bounded_output_buffer_handles_small_exact_and_head_tail_truncation() {
    let mut small = BoundedOutputBuffer::default();
    small.push(b"hello world");
    let (out, trunc) = small.finish();
    assert_eq!(out, "hello world");
    assert!(!trunc);

    // 精确等于 256 KiB 时不截断
    let mut exact = BoundedOutputBuffer::default();
    exact.push(&vec![b'X'; HEAD_CAP + TAIL_CAP]);
    let (out_exact, trunc_exact) = exact.finish();
    assert!(!trunc_exact);
    assert_eq!(out_exact.len(), HEAD_CAP + TAIL_CAP);

    // 超过 256 KiB 时保留头 64 KiB + 截断说明 + 尾 192 KiB
    let mut big = BoundedOutputBuffer::default();
    big.push(b"HEADER_ROW\n");
    big.push(&vec![b'A'; 100 * 1024]);
    big.push(&vec![b'B'; 250 * 1024]);
    big.push(b"\nFOOTER_ROW");
    let (out, trunc) = big.finish();
    assert!(trunc);
    assert!(out.starts_with("HEADER_ROW\n"));
    assert!(out.contains("output truncated:"));
    assert!(out.ends_with("\nFOOTER_ROW"));
}

#[test]
fn build_desktop_shell_env_merges_login_path_and_strips_gateway_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let home = std::fs::canonicalize(dir.path()).unwrap();
    let tmp = home.join("ext-tmp");
    std::fs::create_dir_all(&tmp).unwrap();

    let mut snap = HashMap::new();
    snap.insert("PATH".into(), "/custom/login/bin".into());
    snap.insert(
        PROD_GATEWAY_TOKEN_ENV.into(),
        format!("kayacp_{}", "e".repeat(64)),
    );
    snap.insert("kaya_codex_gateway_token".into(), "lowercase-secret".into());
    snap.insert("KAYA_CODEX_GATEWAY_EXTRA".into(), "extra-secret".into());
    snap.insert("CUSTOM_TOOL_FLAG".into(), "1".into());

    let env = build_desktop_shell_env(&snap, Some(&home), &tmp);
    assert!(!env.contains_key(PROD_GATEWAY_TOKEN_ENV));
    assert!(!env.contains_key("kaya_codex_gateway_token"));
    assert!(!env.contains_key("KAYA_CODEX_GATEWAY_EXTRA"));
    assert_eq!(env.get("CUSTOM_TOOL_FLAG").map(String::as_str), Some("1"));
    assert_eq!(
        env.get("HOME").map(String::as_str),
        Some(home.to_string_lossy().as_ref())
    );
    assert_eq!(
        env.get("TMPDIR").map(String::as_str),
        Some(tmp.to_string_lossy().as_ref())
    );
    let path = env.get("PATH").expect("PATH present");
    assert!(path.starts_with("/custom/login/bin:"));
    #[cfg(unix)]
    {
        assert!(path.contains("/usr/sbin"));
        assert!(path.contains("/sbin"));
    }
}

#[cfg(target_os = "macos")]
#[test]
fn build_desktop_shell_sbpl_places_host_control_deny_strictly_last_and_resolves_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let home = base.join("home");
    let kaya = home.join(".kaya");
    let external_target = base.join("symlinked-codex-target");
    let ext_tmp = base.join("ext-tmp");
    for d in [&home, &kaya, &external_target, &ext_tmp] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::os::unix::fs::symlink(&external_target, kaya.join("codex")).unwrap();

    // 1. ReadOnly 轮廓：仅允许 /dev/null 等特殊设备写，全局拒绝 file-link/file-clone 且绝不重放行，末尾追加全部宿主控制面 deny 与祖先 unlink 保护
    let ro = build_desktop_shell_sbpl(None, &ext_tmp, &kaya, Some(&home));
    assert!(ro.starts_with(
        "(version 1)\n(allow default)\n(deny file-write* (with no-log))\n(deny file-link file-clone (with no-log))"
    ));
    assert!(!ro.contains("(allow file-link file-clone"));
    assert!(!ro.contains(&format!("(subpath \"{}\")", home.display())));
    assert!(ro.contains(&format!(
        "(subpath \"{}\")",
        home.join(".kaya-host").display()
    )));
    assert!(ro.contains(&format!("(subpath \"{}\")", external_target.display())));
    for sub in HOST_CONTROL_KAYA_SUBPATHS {
        assert!(
            ro.contains(&format!("(subpath \"{}\")", kaya.join(sub).display())),
            "missing deny for {sub} in RO SBPL"
        );
    }

    // 2. WorkspaceWrite 轮廓：allow file-write* 与 allow file-link file-clone 包含 $HOME、/private/tmp、ext_tmp，
    //    且宿主控制面 deny（含 file-link/file-clone）与祖先 file-write-unlink 严格位于其后（last-match-wins）
    let ws = build_desktop_shell_sbpl(Some(&home), &ext_tmp, &kaya, None);
    let allow_write_pos = ws.find("(allow file-write*").expect("allow file-write*");
    let allow_link_pos = ws
        .find("(allow file-link file-clone")
        .expect("allow file-link file-clone");
    let deny_pos = ws
        .find("(deny file-read* file-write* file-link file-clone file-map-executable process-exec")
        .expect("trailing host control deny");
    let unlink_pos = ws
        .find("(deny file-write-unlink (with no-log)")
        .expect("trailing ancestor unlink deny");
    assert!(
        allow_link_pos > allow_write_pos && deny_pos > allow_link_pos && unlink_pos > deny_pos,
        "rules MUST be ordered: allow file-write* < allow file-link/clone < trailing deny < unlink deny"
    );
    assert!(
        ws[allow_write_pos..allow_link_pos].contains(&format!("(subpath \"{}\")", home.display()))
    );
    assert!(ws[allow_write_pos..allow_link_pos].contains("(subpath \"/private/tmp\")"));
    assert!(ws[allow_write_pos..allow_link_pos]
        .contains(&format!("(subpath \"{}\")", ext_tmp.display())));
    assert!(ws[allow_link_pos..deny_pos].contains(&format!("(subpath \"{}\")", home.display())));
    assert!(ws[allow_link_pos..deny_pos].contains("(subpath \"/private/tmp\")"));
    assert!(ws[allow_link_pos..deny_pos].contains(&format!("(subpath \"{}\")", ext_tmp.display())));
    // 即使 user_home == None，也必须从 ~/.kaya 反推拦截 ~/.kaya-host 与全部受控子路径
    assert!(ws[deny_pos..unlink_pos].contains(&format!(
        "(subpath \"{}\")",
        home.join(".kaya-host").display()
    )));
    assert!(
        ws[deny_pos..unlink_pos].contains(&format!("(subpath \"{}\")", external_target.display()))
    );
    assert!(ws[unlink_pos..].contains(&format!("(literal \"{}\")", kaya.display())));
    assert!(ws[unlink_pos..].contains(&format!("(literal \"{}\")", home.display())));
    assert!(!ws[unlink_pos..].contains("(literal \"/\")"));
}

#[cfg(target_os = "macos")]
#[test]
fn build_desktop_shell_sbpl_blocks_symlinked_kaya_unlink_and_link_clone_in_seatbelt() {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let home = base.join("home");
    let real_kaya = base.join("external-kaya-store");
    let kaya_link = home.join(".kaya");
    let ext_tmp = base.join("ext-tmp");
    for d in [
        &home,
        &real_kaya,
        &real_kaya.join("codex"),
        &real_kaya.join("work"),
        &ext_tmp,
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::os::unix::fs::symlink(&real_kaya, &kaya_link).unwrap();
    std::fs::write(real_kaya.join("proxy.json"), "{\"secret\":true}").unwrap();
    std::fs::write(home.join("normal.txt"), "ok").unwrap();
    std::fs::write(home.join("ro_src.txt"), "ro").unwrap();

    let ro = build_desktop_shell_sbpl(None, &ext_tmp, &kaya_link, Some(&home));
    let ws = build_desktop_shell_sbpl(Some(&home), &ext_tmp, &kaya_link, Some(&home));

    // 两套根（词法软链入口 kaya_link 与规范化真实目录 real_kaya）下的全部受控子路径都必须进入尾部 deny
    let deny_pos = ws
        .find("(deny file-read* file-write* file-link file-clone file-map-executable process-exec")
        .expect("trailing deny");
    let unlink_pos = ws
        .find("(deny file-write-unlink (with no-log)")
        .expect("trailing unlink deny");
    for sub in HOST_CONTROL_KAYA_SUBPATHS {
        assert!(
            ws[deny_pos..unlink_pos]
                .contains(&format!("(subpath \"{}\")", kaya_link.join(sub).display())),
            "missing lexical .kaya subpath {sub}"
        );
        assert!(
            ws[deny_pos..unlink_pos]
                .contains(&format!("(subpath \"{}\")", real_kaya.join(sub).display())),
            "missing canonical .kaya subpath {sub}"
        );
    }
    // 祖先 unlink 保护同时锁死软链入口 kaya_link 与真实目录 real_kaya，禁止 mv/rm 替换
    assert!(ws[unlink_pos..].contains(&format!("(literal \"{}\")", kaya_link.display())));
    assert!(ws[unlink_pos..].contains(&format!("(literal \"{}\")", real_kaya.display())));
    assert!(ws[unlink_pos..].contains(&format!("(literal \"{}\")", home.display())));

    // 验证真实 macOS libsandbox 语法编译通过（退出码严禁为 65，兼容嵌套外层沙箱的 71）
    for (label, profile) in [("ro", &ro), ("ws", &ws)] {
        let status = std::process::Command::new("/usr/bin/sandbox-exec")
            .args(["-p", profile, "/usr/bin/true"])
            .status()
            .expect("invoke sandbox-exec");
        assert_ne!(
            status.code(),
            Some(65),
            "invalid SBPL syntax for {label} profile"
        );
    }

    // 若当前宿主机允许执行 sandbox-exec（非嵌套外层沙箱返回 0），进一步在内核级实测拦截与放行行为
    let probe = std::process::Command::new("/usr/bin/sandbox-exec")
        .args(["-p", &ws, "/usr/bin/true"])
        .status()
        .unwrap();
    if probe.success() {
        let run_in = |profile: &str, cmd: &str| {
            std::process::Command::new("/usr/bin/sandbox-exec")
                .args(["-p", profile, "/bin/sh", "-c", cmd])
                .output()
                .unwrap()
        };
        let mv_kaya = run_in(
            &ws,
            &format!("mv '{}' '{}.bak'", kaya_link.display(), kaya_link.display()),
        );
        assert!(!mv_kaya.status.success(), "mv symlinked .kaya MUST fail");
        assert!(kaya_link.symlink_metadata().is_ok());

        let rm_kaya = run_in(&ws, &format!("rm '{}'", kaya_link.display()));
        assert!(!rm_kaya.status.success(), "rm symlinked .kaya MUST fail");
        assert!(kaya_link.symlink_metadata().is_ok());

        let ln_secret = run_in(
            &ws,
            &format!(
                "ln '{}' '{}'",
                real_kaya.join("proxy.json").display(),
                home.join("hardlink.json").display()
            ),
        );
        assert!(
            !ln_secret.status.success(),
            "hardlinking proxy.json MUST fail"
        );

        let clone_secret = run_in(
            &ws,
            &format!(
                "cp -c '{}' '{}'",
                real_kaya.join("proxy.json").display(),
                home.join("clone.json").display()
            ),
        );
        assert!(
            !clone_secret.status.success(),
            "clonefile proxy.json MUST fail"
        );

        let normal_ops = run_in(
            &ws,
            &format!(
                "ln '{0}' '{1}' && rm '{1}' && mv '{0}' '{2}' && rm '{2}'",
                home.join("normal.txt").display(),
                home.join("normal_link.txt").display(),
                home.join("renamed.txt").display()
            ),
        );
        assert!(
            normal_ops.status.success(),
            "normal file link/rename/unlink in $HOME must still succeed: {:?}",
            String::from_utf8_lossy(&normal_ops.stderr)
        );

        let ro_link = run_in(
            &ro,
            &format!(
                "ln '{}' '{}'",
                home.join("ro_src.txt").display(),
                home.join("ro_dst.txt").display()
            ),
        );
        assert!(!ro_link.status.success(), "ReadOnly MUST block file-link");
    }
}
