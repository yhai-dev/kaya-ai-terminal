use super::*;
use crate::llm::tool_registry::{dummy_abort_rx, DeniedStage};
use std::fs;
use tempfile::tempdir;

fn scrub_mutex(level: ScrubLevel) -> std::sync::Arc<tokio::sync::Mutex<ScrubLevel>> {
    std::sync::Arc::new(tokio::sync::Mutex::new(level))
}

#[tokio::test]
async fn policy_list_dir_legacy_vs_desktop_native_dual_state() {
    let root = tempdir().unwrap();
    let home = root.path().join("home");
    let kaya = home.join(".kaya");
    let kaya_work = kaya.join("work");
    let kaya_codex = kaya.join("codex");
    let kaya_gateway = kaya.join("gateway");
    let kaya_auth = kaya.join("auth");
    let kaya_host = home.join(".kaya-host");
    let ssh = home.join(".ssh");
    let gnupg = home.join(".gnupg");
    let aws = home.join(".aws");
    let kube = home.join(".kube");
    let external = root.path().join("external-diag");
    for d in [
        &kaya_work,
        &kaya_codex,
        &kaya_gateway,
        &kaya_auth,
        &kaya_host,
        &ssh,
        &gnupg,
        &aws,
        &kube,
        &external,
    ] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(external.join("metrics.log"), "ok").unwrap();
    fs::write(kaya_work.join("notes.txt"), "ok").unwrap();
    let fake_key = format!("sk-ant-{}", "4znSFX46".repeat(5));
    fs::write(external.join(format!("leak-{fake_key}.txt")), "").unwrap();

    // LegacySandbox：拒绝允许根之外的 external 目录
    let legacy = PolicyListDirTool {
        policy: ListDirAccessPolicy::LegacySandbox(PolicyContext {
            cwd: home.to_string_lossy().into_owned(),
            home: home.to_string_lossy().into_owned(),
            trusted_root: kaya.to_string_lossy().into_owned(),
            restrict_sensitive_reads: true,
        }),
        scrub_level: scrub_mutex(ScrubLevel::Strict),
    };
    assert!(matches!(
        legacy
            .execute(json!({"path": external}), dummy_abort_rx(), Locale::En)
            .await,
        Err(ToolError::Execution(_))
    ));

    // DesktopNative：允许 external、$HOME、~/.kaya/work，同时阻断全部控制面与凭证目录
    let desktop = PolicyListDirTool {
        policy: ListDirAccessPolicy::DesktopNative {
            kaya_root: kaya.clone(),
            user_home: Some(home.clone()),
        },
        scrub_level: scrub_mutex(ScrubLevel::Strict),
    };
    let ext_res = desktop
        .execute(json!({"path": external}), dummy_abort_rx(), Locale::En)
        .await
        .expect("DesktopNative must allow external diagnostic directories");
    assert!(ext_res.output.contains("metrics.log"));
    assert!(!ext_res.output.contains(&fake_key));
    assert!(ext_res.output.contains("[REDACTED:"));

    let work_res = desktop
        .execute(json!({"path": kaya_work}), dummy_abort_rx(), Locale::En)
        .await
        .expect("DesktopNative must allow ~/.kaya/work");
    assert!(work_res.output.contains("notes.txt"));

    assert!(desktop
        .execute(json!({"path": home}), dummy_abort_rx(), Locale::En)
        .await
        .is_ok());

    for blocked in [
        &kaya_codex,
        &kaya_gateway,
        &kaya_auth,
        &kaya_host,
        &ssh,
        &gnupg,
        &aws,
        &kube,
    ] {
        let err = desktop
            .execute(json!({"path": blocked}), dummy_abort_rx(), Locale::En)
            .await
            .expect_err("DesktopNative must block host control and credential dirs");
        assert!(
            matches!(
                err,
                ToolError::Denied {
                    stage: DeniedStage::Policy,
                    ..
                }
            ),
            "expected Policy denial for {}: {err:?}",
            blocked.display()
        );
    }

    // 相对路径与控制字符被 InvalidArgs 拒绝
    assert!(matches!(
        desktop
            .execute(
                json!({"path": "relative/dir"}),
                dummy_abort_rx(),
                Locale::En
            )
            .await,
        Err(ToolError::InvalidArgs(_))
    ));
    assert!(matches!(
        desktop
            .execute(
                json!({"path": "/tmp/bad\npath"}),
                dummy_abort_rx(),
                Locale::En
            )
            .await,
        Err(ToolError::InvalidArgs(_))
    ));

    // 指向控制面与凭证目录的符号链接同样必须被阻断
    #[cfg(unix)]
    {
        for (name, target) in [
            ("link-codex", &kaya_codex),
            ("link-host", &kaya_host),
            ("link-ssh", &ssh),
        ] {
            let link = external.join(name);
            std::os::unix::fs::symlink(target, &link).unwrap();
            let err = desktop
                .execute(json!({"path": link}), dummy_abort_rx(), Locale::En)
                .await
                .expect_err("symlink into protected dir must be denied");
            assert!(matches!(
                err,
                ToolError::Denied {
                    stage: DeniedStage::Policy,
                    ..
                }
            ));
        }
    }

    // user_home == None 时仍可从 ~/.kaya 反推拦截 ~/.kaya-host 与 ~/.ssh
    let desktop_no_home = PolicyListDirTool {
        policy: ListDirAccessPolicy::DesktopNative {
            kaya_root: kaya.clone(),
            user_home: None,
        },
        scrub_level: scrub_mutex(ScrubLevel::Minimal),
    };
    for blocked in [&kaya_host, &ssh] {
        assert!(matches!(
            desktop_no_home
                .execute(json!({"path": blocked}), dummy_abort_rx(), Locale::En)
                .await,
            Err(ToolError::Denied {
                stage: DeniedStage::Policy,
                ..
            })
        ));
    }
}
