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

    // 1. ReadOnly 轮廓：仅允许 /dev/null 等特殊设备写，不允许写 $HOME 或 /private/tmp，末尾追加全部宿主控制面 deny
    let ro = build_desktop_shell_sbpl(None, &ext_tmp, &kaya, Some(&home));
    assert!(ro.starts_with("(version 1)\n(allow default)\n(deny file-write* (with no-log))"));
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

    // 2. WorkspaceWrite 轮廓：allow file-write* 包含 $HOME、/private/tmp、ext_tmp，且宿主控制面 deny 严格位于其后（last-match-wins）
    let ws = build_desktop_shell_sbpl(Some(&home), &ext_tmp, &kaya, None);
    let allow_pos = ws.find("(allow file-write*").expect("allow file-write*");
    let deny_pos = ws
        .find("(deny file-read* file-write* file-map-executable process-exec")
        .expect("trailing host control deny");
    assert!(
        deny_pos > allow_pos,
        "host control deny MUST come strictly after allow file-write*"
    );
    assert!(ws[allow_pos..deny_pos].contains(&format!("(subpath \"{}\")", home.display())));
    assert!(ws[allow_pos..deny_pos].contains("(subpath \"/private/tmp\")"));
    assert!(ws[allow_pos..deny_pos].contains(&format!("(subpath \"{}\")", ext_tmp.display())));
    // 即使 user_home == None，也必须从 ~/.kaya 反推拦截 ~/.kaya-host 与全部受控子路径
    assert!(ws[deny_pos..].contains(&format!(
        "(subpath \"{}\")",
        home.join(".kaya-host").display()
    )));
    assert!(ws[deny_pos..].contains(&format!("(subpath \"{}\")", external_target.display())));
}
