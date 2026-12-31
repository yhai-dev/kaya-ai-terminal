use super::*;
use crate::agents::observation::identity::ExactVersionInvocation;
use sha2::{Digest, Sha256};
use std::sync::Arc;
struct Fixture {
    _temp: tempfile::TempDir,
    base: PathBuf,
    home: PathBuf,
    manager: ObservationInstaller,
}
/// 测试用校验器：只放行，不掩盖「未注入就不校验」的生产 fail-closed。
struct AcceptConfigValidator;
impl ConfigValidator for AcceptConfigValidator {
    fn validate(
        &self,
        _target: &ObservationTarget,
        _timeout: std::time::Duration,
    ) -> Result<(), String> {
        Ok(())
    }
}
/// 注入任意错误文本；安装必须把它压成固定短码。
struct RejectConfigValidator(String);
impl ConfigValidator for RejectConfigValidator {
    fn validate(
        &self,
        _target: &ObservationTarget,
        _timeout: std::time::Duration,
    ) -> Result<(), String> {
        Err(self.0.clone())
    }
}
fn fixture() -> Fixture {
    build_fixture(true)
}
/// 未注入校验器的安装器：Kimi 必须 `observation_config_validator_unavailable`。
fn unvalidated_fixture() -> Fixture {
    build_fixture(false)
}
fn build_fixture(validated: bool) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("user");
    let home = temp.path().join("kaya");
    std::fs::create_dir_all(&base).unwrap();
    let source_path = temp.path().join("helper");
    let bytes = b"test helper";
    std::fs::write(&source_path, bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&source_path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let manager = ObservationInstaller::new(
        &home,
        Some(HelperArtifact {
            source_path,
            sha256: format!("{:x}", Sha256::digest(bytes)),
            version: "1".into(),
        }),
    );
    let manager = if validated {
        manager.with_config_validator(Arc::new(AcceptConfigValidator))
    } else {
        manager
    };
    Fixture {
        _temp: temp,
        base,
        home,
        manager,
    }
}
fn rejecting(f: &Fixture, error: &str) -> ObservationInstaller {
    ObservationInstaller::new(&f.home, f.manager.helper.clone())
        .with_config_validator(Arc::new(RejectConfigValidator(error.into())))
}
// 不读取全局 CLAUDE_CONFIG_DIR / XDG_CONFIG_HOME，环境并行测试不能改变 fixture 的目标。
fn resolve_fixture(
    agent: &str,
    version: &str,
    base: &Path,
    home: &Path,
) -> Result<ObservationTarget, String> {
    let target =
        ObservationTarget::resolve_with_config_dirs(agent, version, base, home, None, None)?;
    assert!(
        target.config_path.starts_with(files::normalized(base)?),
        "fixture resolved outside its temporary root"
    );
    Ok(target)
}
fn target(f: &Fixture) -> ObservationTarget {
    resolve_fixture("claude-code", "2.1.318", &f.base, &f.home).unwrap()
}
#[test]
fn compatibility_depends_on_platform_descriptor_and_installation_not_version() {
    use crate::llm::policy::OsFlavor::{Macos, Windows};
    // 未登记/未来的 CLI 版本不再使安装不可用，版本只作诊断。
    assert_eq!(
        compatibility_for(Macos, "kimi-code", Some(true)),
        ObservationCompatibility::Experimental
    );
    assert_eq!(
        compatibility_for(Macos, "kimi-code", None),
        ObservationCompatibility::VersionUnknown
    );
    assert_eq!(
        compatibility_for(Windows, "kimi-code", Some(true)),
        ObservationCompatibility::PlatformUnsupported
    );
    assert_eq!(
        compatibility_for(Macos, "kimi-code", Some(false)),
        ObservationCompatibility::AgentNotDetected
    );
    assert_eq!(
        compatibility_for(Macos, "not-an-agent", Some(true)),
        ObservationCompatibility::AgentNotDetected
    );
    assert_eq!(known_good_versions("codex"), &["0.166.0"]);
}

#[test]
fn opencode_uses_the_injected_xdg_config_root() {
    let f = fixture();
    let xdg = f.base.join("custom-config");
    let target = ObservationTarget::resolve_with_config_dirs(
        "opencode",
        "1.19.5",
        &f.base,
        &f.home,
        None,
        Some(&xdg),
    )
    .unwrap();
    assert_eq!(
        target.config_path,
        files::normalized(&xdg)
            .unwrap()
            .join("opencode/plugins/kaya-observation.js")
    );
    let default = resolve_fixture("opencode", "1.19.5", &f.base, &f.home).unwrap();
    assert_eq!(
        default.config_path,
        files::normalized(&f.base)
            .unwrap()
            .join(".config/opencode/plugins/kaya-observation.js")
    );
}

#[test]
fn inspect_is_zero_write_and_never_claims_connected() {
    let f = fixture();
    let status = f.manager.inspect(&target(&f)).unwrap();
    assert_eq!(status.state, ObservationInstallState::NotEnabled);
    assert!(!f.home.exists());
    assert_eq!(std::fs::read_dir(&f.base).unwrap().count(), 0);
}
#[test]
fn install_preserves_third_party_order_and_disable_only_removes_owned_entries() {
    let f = fixture();
    let t = target(&f);
    std::fs::create_dir_all(t.config_path.parent().unwrap()).unwrap();
    std::fs::write(&t.config_path, r#"{"env":{"USER":"kept"},"hooks":{"Stop":[{"hooks":[{"type":"command","command":"user-first"}]},{"hooks":[{"type":"command","command":"user-second"}]}]}}"#).unwrap();
    let enabled = f.manager.enable(&t, "0").unwrap();
    assert_eq!(enabled.state, ObservationInstallState::Installed);
    let doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&t.config_path).unwrap()).unwrap();
    assert_eq!(doc["hooks"]["Stop"][0]["hooks"][0]["command"], "user-first");
    assert_eq!(
        doc["hooks"]["Stop"][1]["hooks"][0]["command"],
        "user-second"
    );
    assert_eq!(load_enabled_consent(&f.home).unwrap().len(), 1);
    let disabled = f.manager.disable(&t, &enabled.revision).unwrap();
    assert_eq!(disabled.state, ObservationInstallState::NotEnabled);
    let doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&t.config_path).unwrap()).unwrap();
    assert_eq!(doc["hooks"]["Stop"].as_array().unwrap().len(), 2);
    assert_eq!(doc["env"]["USER"], "kept");
    assert!(load_enabled_consent(&f.home).unwrap().is_empty());
}
#[test]
fn stale_revision_and_another_profile_cannot_modify_installation() {
    let f = fixture();
    let t = target(&f);
    let enabled = f.manager.enable(&t, "0").unwrap();
    assert!(f.manager.disable(&t, "0").is_err());
    let other = f._temp.path().join("other");
    let other_manager = ObservationInstaller::new(&other, f.manager.helper.clone());
    let other_target = resolve_fixture("claude-code", "2.1.318", &f.base, &other).unwrap();
    assert_eq!(
        other_manager.inspect(&other_target).unwrap().state,
        ObservationInstallState::Conflict
    );
    assert!(other_manager.enable(&other_target, "0").is_err());
    assert_eq!(f.manager.inspect(&t).unwrap().revision, enabled.revision);
}
#[test]
fn externally_modified_owned_entry_is_preserved_and_consent_is_revoked() {
    let f = fixture();
    let t = target(&f);
    let s = f.manager.enable(&t, "0").unwrap();
    let mut doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&t.config_path).unwrap()).unwrap();
    doc["hooks"]["Stop"][0]["extra"] = "user edit".into();
    std::fs::write(&t.config_path, serde_json::to_vec(&doc).unwrap()).unwrap();
    let disabled = f.manager.disable(&t, &s.revision).unwrap();
    assert_eq!(disabled.state, ObservationInstallState::Conflict);
    let doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&t.config_path).unwrap()).unwrap();
    assert_eq!(doc["hooks"]["Stop"][0]["extra"], "user edit");
    assert!(load_enabled_consent(&f.home).unwrap().is_empty());
}
#[cfg(unix)]
#[test]
fn symlink_config_is_refused_without_modifying_destination() {
    let f = fixture();
    let t = target(&f);
    let dest = f._temp.path().join("original");
    std::fs::write(&dest, b"{}").unwrap();
    std::fs::create_dir_all(t.config_path.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&dest, &t.config_path).unwrap();
    assert!(f.manager.enable(&t, "0").is_err());
    assert_eq!(std::fs::read(&dest).unwrap(), b"{}");
}

#[test]
fn crash_recovery_restores_each_committed_prefix_and_never_publishes_consent() {
    for completed in 0..=2 {
        let f = fixture();
        let t = target(&f);
        f.manager.enable(&t, "0").unwrap();
        let mut manifest = f.manager.manifest(&t).unwrap().unwrap();
        manifest.enabled = false;
        let path = f.base.join("second.json");
        std::fs::write(&path, b"original").unwrap();
        let changes = vec![
            Change {
                path: t.config_path.clone(),
                before: read(&t.config_path).unwrap(),
                after: Some(b"{}".to_vec()),
            },
            Change {
                path: path.clone(),
                before: Some(b"original".to_vec()),
                after: Some(b"changed".to_vec()),
            },
        ];
        f.manager
            .prepare_transaction(&t, &mut manifest, &changes)
            .unwrap();
        for change in changes.iter().take(completed) {
            files::replace(
                &change.path,
                change.before.as_deref(),
                change.after.as_deref(),
            )
            .unwrap();
        }
        assert!(load_enabled_consent(&f.home).unwrap().is_empty());
        f.manager.recover(&t).unwrap();
        for change in &changes {
            assert_eq!(read(&change.path).unwrap(), change.before);
        }
        assert!(load_enabled_consent(&f.home).unwrap().is_empty());
    }
}
#[test]
fn interrupted_install_preserves_external_edit_and_recovery_copy() {
    let f = fixture();
    let t = target(&f);
    f.manager.enable(&t, "0").unwrap();
    let mut manifest = f.manager.manifest(&t).unwrap().unwrap();
    manifest.enabled = false;
    let changes = vec![Change {
        path: t.config_path.clone(),
        before: read(&t.config_path).unwrap(),
        after: Some(b"{}".to_vec()),
    }];
    f.manager
        .prepare_transaction(&t, &mut manifest, &changes)
        .unwrap();
    std::fs::write(&t.config_path, b"{\"user\":true}").unwrap();
    let status = f.manager.recover(&t).unwrap();
    assert_eq!(status.state, ObservationInstallState::Conflict);
    assert_eq!(std::fs::read(&t.config_path).unwrap(), b"{\"user\":true}");
    let m = f.manager.manifest(&t).unwrap().unwrap();
    assert!(m.pending.unwrap().steps[0]
        .backup
        .as_ref()
        .unwrap()
        .exists());
}
#[test]
fn fixed_versions_use_official_config_shapes_without_notify_chaining() {
    for (agent, version) in [
        ("kimi-code", "2.4.1"),
        ("codex", "0.166.0"),
        ("opencode", "1.19.5"),
    ] {
        let f = fixture();
        let t = resolve_fixture(agent, version, &f.base, &f.home).unwrap();
        let s = f.manager.enable(&t, "0").unwrap();
        assert_eq!(s.state, ObservationInstallState::Installed);
        let bytes = read(&t.config_path).unwrap().unwrap();
        // Hook v2 固定 protocol 参数；不得再写入版本门禁参数。
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("--adapter-schema"));
        assert!(!text.contains("--agent-version"));
        if agent == "kimi-code" {
            let doc = configuration::parse(&t.config_path, Some(&bytes)).unwrap();
            for hook in doc["hooks"].as_array().unwrap() {
                assert_eq!(hook.as_object().unwrap().len(), 3);
                assert_eq!(hook["timeout"], 1);
            }
        }
        if agent == "codex" {
            assert_eq!(t.config_path.file_name().unwrap(), "hooks.json");
            assert!(serde_json::from_slice::<serde_json::Value>(&bytes)
                .unwrap()
                .get("notify")
                .is_none());
        }
        if agent == "opencode" {
            let body = String::from_utf8(bytes).unwrap();
            assert!(body.contains("KayaObservation"));
            assert!(!body.contains("process.env"));
            assert!(!body.contains("tool_input"));
        }
        f.manager.disable(&t, &s.revision).unwrap();
    }
}
#[test]
fn unknown_cli_version_can_enable_and_version_change_is_not_repair() {
    let f = fixture();
    let t = resolve_fixture("kimi-code", "2.99.0", &f.base, &f.home).unwrap();
    let installed = f.manager.enable(&t, "0").unwrap();
    assert_eq!(installed.state, ObservationInstallState::Installed);
    let upgraded = resolve_fixture("kimi-code", "2.100.0", &f.base, &f.home).unwrap();
    let inspected = f.manager.inspect(&upgraded).unwrap();
    assert_eq!(inspected.state, ObservationInstallState::Installed);
    assert_eq!(
        inspected.reason_code.as_deref(),
        Some("observation_waiting_new_session")
    );
    assert_eq!(inspected.revision, installed.revision);
}

#[test]
fn bad_helper_hash_cannot_create_config() {
    let f = fixture();
    let mut helper = f.manager.helper.clone().unwrap();
    helper.sha256 = "wrong".into();
    let manager = ObservationInstaller::new(&f.home, Some(helper));
    let t = target(&f);
    assert!(manager.enable(&t, "0").is_err());
    assert!(!t.config_path.exists());
}
#[test]
fn repair_of_missing_config_reinstates_exact_owned_entries() {
    let f = fixture();
    let t = target(&f);
    let s = f.manager.enable(&t, "0").unwrap();
    std::fs::remove_file(&t.config_path).unwrap();
    let repaired = f.manager.repair(&t, &s.revision).unwrap();
    assert_eq!(repaired.state, ObservationInstallState::Installed);
    assert_ne!(repaired.revision, s.revision);
}
#[test]
fn repair_of_one_missing_hook_preserves_third_party_hooks() {
    let f = fixture();
    let t = target(&f);
    let s = f.manager.enable(&t, "0").unwrap();
    let mut doc =
        configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref()).unwrap();
    let third_party = serde_json::json!({"hooks":[{"type":"command","command":"user-stop"}]});
    doc["hooks"]["Stop"] = serde_json::json!([third_party.clone()]);
    std::fs::write(&t.config_path, serde_json::to_vec(&doc).unwrap()).unwrap();
    assert_eq!(
        f.manager.inspect(&t).unwrap().state,
        ObservationInstallState::NeedsRepair
    );
    let repaired = f.manager.repair(&t, &s.revision).unwrap();
    assert_eq!(repaired.state, ObservationInstallState::Installed);
    let doc =
        configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref()).unwrap();
    assert_eq!(doc["hooks"]["Stop"][0], third_party);
    assert_eq!(doc["hooks"]["Stop"].as_array().unwrap().len(), 2);
}
#[test]
fn disable_after_one_missing_hook_releases_remaining_ownership() {
    let f = fixture();
    let t = target(&f);
    let s = f.manager.enable(&t, "0").unwrap();
    let mut doc =
        configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref()).unwrap();
    let third_party = serde_json::json!({"hooks":[{"type":"command","command":"user-stop"}]});
    doc["hooks"]["Stop"] = serde_json::json!([third_party.clone()]);
    std::fs::write(&t.config_path, serde_json::to_vec(&doc).unwrap()).unwrap();
    let disabled = f.manager.disable(&t, &s.revision).unwrap();
    assert_eq!(disabled.state, ObservationInstallState::NotEnabled);
    let doc =
        configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref()).unwrap();
    assert_eq!(doc["hooks"]["Stop"], serde_json::json!([third_party]));
    assert!(f.manager.manifest(&t).unwrap().unwrap().entries.is_empty());
    assert!(!t.owner_path().exists());
    assert!(load_enabled_consent(&f.home).unwrap().is_empty());
}
#[test]
fn disable_conflict_retains_only_modified_entry_and_retry_converges_after_removal() {
    let f = fixture();
    let t = target(&f);
    let s = f.manager.enable(&t, "0").unwrap();
    let mut doc =
        configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref()).unwrap();
    doc["hooks"]["Stop"][0]["extra"] = "user edit".into();
    std::fs::write(&t.config_path, serde_json::to_vec(&doc).unwrap()).unwrap();
    assert_eq!(
        f.manager.repair(&t, &s.revision).unwrap_err(),
        "observation_external_edit"
    );
    let disabled = f.manager.disable(&t, &s.revision).unwrap();
    assert_eq!(disabled.state, ObservationInstallState::Conflict);
    let retained = f.manager.manifest(&t).unwrap().unwrap().entries;
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].slot, vec!["hooks", "Stop"]);
    let mut doc =
        configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref()).unwrap();
    assert_eq!(doc["hooks"]["Stop"][0]["extra"], "user edit");
    doc["hooks"]["Stop"] = serde_json::json!([]);
    std::fs::write(&t.config_path, serde_json::to_vec(&doc).unwrap()).unwrap();
    let disabled = f.manager.disable(&t, &disabled.revision).unwrap();
    assert_eq!(disabled.state, ObservationInstallState::NotEnabled);
    assert!(f.manager.manifest(&t).unwrap().unwrap().entries.is_empty());
    assert!(!t.owner_path().exists());
}
#[test]
fn legacy_claude_migration_preserves_statusline_and_removes_only_exact_old_hooks() {
    let f = fixture();
    let t = target(&f);
    let scripts = t.kaya_home.join("agent-tune");
    std::fs::create_dir_all(&scripts).unwrap();
    for (name, body) in [
        (
            "claude-hook.sh",
            include_str!("../tune_scripts/claude-hook.sh"),
        ),
        (
            "claude-statusline.sh",
            include_str!("legacy/claude-statusline.sh"),
        ),
        (
            "kaya_tune_state.py",
            include_str!("legacy/kaya_tune_state.py"),
        ),
    ] {
        std::fs::write(scripts.join(name), body).unwrap();
    }
    let mut doc = serde_json::json!({"statusLine":{"type":"command","command":format!("\"{}\"",scripts.join("claude-statusline.sh").display())},"hooks":{}});
    for event in ["SessionStart", "UserPromptSubmit", "Stop", "Notification"] {
        doc["hooks"][event] = serde_json::json!([{"hooks":[{"type":"command","command":format!("\"{}\" {}",scripts.join("claude-hook.sh").display(),event)}]}]);
    }
    std::fs::create_dir_all(t.config_path.parent().unwrap()).unwrap();
    std::fs::write(&t.config_path, serde_json::to_vec(&doc).unwrap()).unwrap();
    let s = f.manager.enable(&t, "0").unwrap();
    let current =
        configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref()).unwrap();
    assert_eq!(current["statusLine"], doc["statusLine"]);
    assert_eq!(current["hooks"]["Notification"], serde_json::json!([]));
    assert!(
        std::fs::read_to_string(scripts.join("claude-statusline.sh"))
            .unwrap()
            .contains("render-only")
    );
    f.manager.disable(&t, &s.revision).unwrap();
    let current =
        configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref()).unwrap();
    assert_eq!(current["statusLine"], doc["statusLine"]);
}
#[test]
fn persisted_target_survives_current_config_root_change() {
    let f = fixture();
    let t = target(&f);
    let s = f.manager.enable(&t, "0").unwrap();
    let targets = f.manager.installed_targets().unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].config_path, t.config_path);
    f.manager.disable(&targets[0], &s.revision).unwrap();
}
#[cfg(unix)]
#[test]
fn control_directories_and_backups_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    let t = target(&f);
    f.manager.enable(&t, "0").unwrap();
    assert_eq!(
        std::fs::metadata(f.manager.root().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(f.manager.manifest_path(&t).unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}
#[test]
fn recovery_of_existing_install_keeps_verified_ownership_for_later_disable() {
    let f = fixture();
    let t = target(&f);
    let s = f.manager.enable(&t, "0").unwrap();
    let mut manifest = f.manager.manifest(&t).unwrap().unwrap();
    manifest.enabled = false;
    let changes = vec![Change {
        path: t.config_path.clone(),
        before: read(&t.config_path).unwrap(),
        after: Some(b"{}".to_vec()),
    }];
    f.manager
        .prepare_transaction(&t, &mut manifest, &changes)
        .unwrap();
    files::replace(&t.config_path, changes[0].before.as_deref(), Some(b"{}")).unwrap();
    f.manager.recover(&t).unwrap();
    f.manager.disable(&t, &s.revision).unwrap();
    let current =
        configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref()).unwrap();
    assert!(current["hooks"]
        .as_object()
        .unwrap()
        .values()
        .all(|v| v.as_array().unwrap().is_empty()));
}
#[test]
fn capability_display_uses_actual_fixed_categories_and_unknown_has_none() {
    let f = fixture();
    let t = resolve_fixture("opencode", "1.19.5", &f.base, &f.home).unwrap();
    let s = f.manager.inspect(&t).unwrap();
    assert_eq!(
        s.capabilities,
        vec![
            "start",
            "permission_request",
            "permission_resolution",
            "input_request",
            "turn_failure"
        ]
    );
    let t = resolve_fixture("claude-code", "2.1.318", &f.base, &f.home).unwrap();
    let s = f.manager.inspect(&t).unwrap();
    assert!(s.capabilities.contains(&"tools".into()));
    assert!(!s.capabilities.contains(&"interruption".into()));
    // 版本不再是能力前提：未登记版本仍展示真实类别；只有未知 descriptor 为空。
    let t = resolve_fixture("codex", "9.9.9", &f.base, &f.home).unwrap();
    assert!(!f.manager.inspect(&t).unwrap().capabilities.is_empty());
    assert!(!configuration::display_capabilities("codex").is_empty());
    assert!(configuration::display_capabilities("not-an-agent").is_empty());
}
#[test]
fn new_bundled_helper_only_reports_update_until_explicit_repair() {
    fn snapshot(root: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
        fn walk(
            root: &Path,
            path: &Path,
            out: &mut std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>,
        ) {
            for entry in std::fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                let relative = path.strip_prefix(root).unwrap().to_path_buf();
                if path.is_dir() {
                    out.insert(relative, None);
                    walk(root, &path, out);
                } else {
                    out.insert(relative, Some(std::fs::read(path).unwrap()));
                }
            }
        }
        let mut out = std::collections::BTreeMap::new();
        walk(root, root, &mut out);
        out
    }
    let f = fixture();
    let t = target(&f);
    let installed = f.manager.enable(&t, "0").unwrap();
    let old = f.manager.manifest(&t).unwrap().unwrap().consent;
    let mut bundled = f.manager.helper.clone().unwrap();
    let new_bytes = b"new bundled helper";
    std::fs::write(&bundled.source_path, new_bytes).unwrap();
    bundled.sha256 = hash(new_bytes);
    let updated = ObservationInstaller::new(&f.home, Some(bundled));
    let new_path = updated.helper().unwrap().0;
    assert_ne!(new_path, old.helper_path);
    assert!(!new_path.exists());
    let before = snapshot(f._temp.path());
    let status = updated.inspect(&t).unwrap();
    assert_eq!(status.state, ObservationInstallState::NeedsRepair);
    assert_eq!(
        status.reason_code.as_deref(),
        Some("observation_helper_update_available")
    );
    assert_eq!(status.revision, installed.revision);
    assert_eq!(
        snapshot(f._temp.path()),
        before,
        "inspection must not write or install the new helper"
    );
    assert_eq!(
        load_enabled_consent(&f.home).unwrap()[0].helper_sha256,
        old.helper_sha256
    );
    let repaired = updated.repair(&t, &status.revision).unwrap();
    assert_eq!(repaired.state, ObservationInstallState::Installed);
    assert_ne!(repaired.revision, installed.revision);
    let consent = load_enabled_consent(&f.home).unwrap().remove(0);
    assert_eq!(consent.helper_path, new_path);
    assert_eq!(consent.helper_sha256, hash(new_bytes));
    assert_eq!(std::fs::read(&new_path).unwrap(), new_bytes);
    assert_eq!(std::fs::read(&old.helper_path).unwrap(), b"test helper");
}

/// 旧安装（schema=1 / Hook v1）的真实形状：固定 `--agent-version`，没有协议号。
fn quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}
fn legacy_manifest_fixture(
    f: &Fixture,
    t: &ObservationTarget,
    installation_id: &str,
    revision: u64,
) -> (ObservationConsent, Vec<OwnedEntry>) {
    let endpoint = f.home.join("agent-observation/collector.json");
    let artifact = f.manager.helper.as_ref().unwrap();
    let consent = ObservationConsent {
        installation_id: installation_id.into(),
        target_id: t.target_id.clone(),
        agent_id: t.agent_id.clone(),
        agent_version: t.agent_version.clone(),
        adapter_schema: 1,
        contract_revision: 0,
        revision,
        helper_path: artifact.source_path.clone(),
        helper_sha256: artifact.sha256.clone(),
    };
    let entries = configuration::events(&t.agent_id)
        .iter()
        .map(|event| {
            let argv = vec![
                consent.helper_path.display().to_string(),
                "--agent".into(),
                t.agent_id.clone(),
                "--agent-version".into(),
                t.agent_version.clone(),
                "--installation".into(),
                consent.installation_id.clone(),
                "--revision".into(),
                consent.revision.to_string(),
                "--endpoint".into(),
                endpoint.display().to_string(),
                "--event".into(),
                event.to_string(),
            ];
            let command = argv
                .iter()
                .map(|arg| quote(arg))
                .collect::<Vec<_>>()
                .join(" ");
            let (slot, value) = if t.agent_id == "kimi-code" {
                (
                    vec!["hooks".into()],
                    serde_json::json!({"event":event,"command":command,"timeout":1}),
                )
            } else {
                (
                    vec!["hooks".into(), event.to_string()],
                    serde_json::json!({"hooks":[{"type":"command","command":command,"timeout":1}]}),
                )
            };
            OwnedEntry {
                path: t.config_path.clone(),
                slot,
                value,
            }
        })
        .collect();
    (consent, entries)
}
/// 事件名只从形状安全的 slot 读取；Kimi 的 flat hooks 没有第二段。
fn legacy_event(entry: &OwnedEntry) -> Option<&str> {
    entry.slot.get(1).map(String::as_str)
}
fn legacy_user_commands(doc: &serde_json::Value, entry: &OwnedEntry) -> Vec<String> {
    let values: Vec<serde_json::Value> = match legacy_event(entry) {
        Some(event) => doc["hooks"][event].as_array().cloned().unwrap_or_default(),
        None => {
            let event = entry.value["event"].as_str().unwrap_or_default();
            doc["hooks"]
                .as_array()
                .map(|hooks| {
                    hooks
                        .iter()
                        .filter(|hook| hook["event"].as_str() == Some(event))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        }
    };
    values
        .iter()
        .filter(|value| **value != entry.value)
        .filter_map(|value| {
            value["command"]
                .as_str()
                .or_else(|| value["hooks"][0]["command"].as_str())
                .map(str::to_owned)
        })
        .collect()
}
/// 手工写入真实 v1 manifest（consent 缺协议字段）与交错的用户 hooks。
fn install_legacy_fixture(
    f: &Fixture,
    t: &ObservationTarget,
    installation_id: &str,
    revision: u64,
) -> (ObservationConsent, Vec<OwnedEntry>) {
    let (consent, entries) = legacy_manifest_fixture(f, t, installation_id, revision);
    let kimi = t.agent_id == "kimi-code";
    let mut doc = if kimi {
        serde_json::json!({"env":{"USER":"kept"},"hooks":[]})
    } else {
        serde_json::json!({"env":{"USER":"kept"},"hooks":{}})
    };
    for entry in &entries {
        if let Some(event) = legacy_event(entry) {
            doc["hooks"][event] = serde_json::json!([
                {"hooks":[{"type":"command","command":format!("user-before-{event}")}]},
                entry.value.clone(),
                {"hooks":[{"type":"command","command":format!("user-after-{event}")}]}
            ]);
        } else {
            // Kimi 共用同一个 hooks 数组，按 event 区分并在两侧插入用户条目。
            let event = entry.value["event"].as_str().unwrap_or_default();
            let hooks = doc["hooks"].as_array_mut().unwrap();
            hooks.push(serde_json::json!({"event":event,"command":format!("user-before-{event}"),"timeout":1}));
            hooks.push(entry.value.clone());
            hooks.push(serde_json::json!({"event":event,"command":format!("user-after-{event}"),"timeout":1}));
        }
    }
    std::fs::create_dir_all(t.config_path.parent().unwrap()).unwrap();
    std::fs::write(
        &t.config_path,
        configuration::encode(&t.config_path, &doc).unwrap(),
    )
    .unwrap();
    files::write_json(&t.owner_path(), &t.owner()).unwrap();
    files::write_json(
        &f.manager.manifest_path(t).unwrap(),
        &serde_json::json!({
            "schema": 1, "config_path": t.config_path,
            "consent": {
                "installation_id": consent.installation_id,
                "target_id": consent.target_id,
                "agent_id": consent.agent_id,
                "agent_version": consent.agent_version,
                "revision": consent.revision,
                "helper_path": consent.helper_path,
                "helper_sha256": consent.helper_sha256
            },
            "enabled": true, "conflict": false, "entries": entries,
            "artifact": null, "pending": null
        }),
    )
    .unwrap();
    (consent, entries)
}

#[test]
fn v1_installation_keeps_enabled_consent_but_requires_explicit_protocol_repair() {
    let f = fixture();
    let t = target(&f);
    let (legacy, legacy_entries) = install_legacy_fixture(&f, &t, "legacy-install", 3);
    // 自动写限制必须继续看到这条已启用同意，且缺省为 v1 协议。
    let consent = load_enabled_consent(&f.home).unwrap().remove(0);
    assert_eq!(consent.installation_id, "legacy-install");
    assert_eq!(consent.adapter_schema, 1);
    assert_eq!(consent.contract_revision, 0);
    assert!(!consent.is_v2());
    assert_eq!(consent.revision, legacy.revision);
    // 只读 inspect：协议升级需求，但绝不显示 Installed，也不改盘。
    let manifest_path = f.manager.manifest_path(&t).unwrap();
    let before_manifest = read(&manifest_path).unwrap();
    let before_config = read(&t.config_path).unwrap();
    let inspected = f.manager.inspect(&t).unwrap();
    assert_eq!(inspected.state, ObservationInstallState::NeedsRepair);
    assert_eq!(
        inspected.reason_code.as_deref(),
        Some("observation_protocol_upgrade_required")
    );
    assert_eq!(read(&manifest_path).unwrap(), before_manifest);
    assert_eq!(read(&t.config_path).unwrap(), before_config);
    // 显式修复必须沿用期望 revision；陈旧请求零写入。
    assert_eq!(
        f.manager.repair(&t, "2").unwrap_err(),
        "observation_stale_revision"
    );
    assert_eq!(read(&manifest_path).unwrap(), before_manifest);
    // 显式修复：复用 installation id、删除全部旧自有条目、只写 v2 协议参数。
    let repaired = f.manager.repair(&t, "3").unwrap();
    assert_eq!(repaired.state, ObservationInstallState::Installed);
    assert_eq!(repaired.revision, "4");
    let manifest = f.manager.manifest(&t).unwrap().unwrap();
    assert_eq!(manifest.schema, 2);
    assert_eq!(manifest.consent.installation_id, "legacy-install");
    assert_eq!(manifest.consent.adapter_schema, 2);
    assert_eq!(manifest.consent.contract_revision, 1);
    assert!(manifest.consent.is_v2());
    assert_eq!(manifest.entries.len(), legacy_entries.len());
    let doc =
        configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref()).unwrap();
    for entry in &manifest.entries {
        let event = legacy_event(entry).expect("claude-code entries are event-keyed");
        let hooks = doc["hooks"][event].as_array().unwrap();
        // 用户 hooks 顺序保持不变，Kaya 条目追加在尾部。
        assert_eq!(
            hooks[0]["hooks"][0]["command"],
            format!("user-before-{event}")
        );
        assert_eq!(
            hooks[1]["hooks"][0]["command"],
            format!("user-after-{event}")
        );
        assert_eq!(hooks.len(), 3);
        let command = hooks[2]["hooks"][0]["command"].as_str().unwrap();
        assert!(command.contains("--adapter-schema"));
        assert!(!command.contains("--agent-version"));
    }
    assert_eq!(doc["env"]["USER"], "kept");
    let consent = load_enabled_consent(&f.home).unwrap().remove(0);
    assert!(consent.is_v2());
    assert_eq!(consent.installation_id, "legacy-install");
    // 所有权记录逐字保留，后续 disable 仍可识别原 profile。
    assert!(t.owner_path().exists());
    assert!(f.manager.owned(&t).unwrap());
    // 修复事务的旧配置备份仍保留。
    let backups = std::fs::read_dir(f.home.join("agent-observation/backups")).unwrap();
    assert!(backups.count() > 0);
}

#[test]
fn unknown_manifest_schema_fails_closed_without_writes() {
    let f = fixture();
    let t = target(&f);
    let installed = f.manager.enable(&t, "0").unwrap();
    let path = f.manager.manifest_path(&t).unwrap();
    let mut json: serde_json::Value =
        serde_json::from_slice(&read(&path).unwrap().unwrap()).unwrap();
    json["schema"] = 3.into();
    files::write_json(&path, &json).unwrap();
    let before_config = read(&t.config_path).unwrap();
    let before_manifest = read(&path).unwrap();
    assert_eq!(
        load_enabled_consent(&f.home).unwrap_err(),
        "observation_manifest_invalid"
    );
    assert_eq!(
        f.manager.inspect(&t).unwrap_err(),
        "observation_manifest_invalid"
    );
    assert_eq!(
        f.manager.installed_targets().unwrap_err(),
        "observation_manifest_invalid"
    );
    assert_eq!(
        f.manager.disable(&t, &installed.revision).unwrap_err(),
        "observation_manifest_invalid"
    );
    assert_eq!(read(&t.config_path).unwrap(), before_config);
    assert_eq!(read(&path).unwrap(), before_manifest);
}

#[test]
fn v1_installation_can_be_disabled_without_touching_user_hooks() {
    let f = fixture();
    let t = target(&f);
    let (_, legacy_entries) = install_legacy_fixture(&f, &t, "legacy-install", 2);
    let disabled = f.manager.disable(&t, "2").unwrap();
    assert_eq!(disabled.state, ObservationInstallState::NotEnabled);
    let doc =
        configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref()).unwrap();
    for entry in &legacy_entries {
        let event = legacy_event(entry)
            .or_else(|| entry.value["event"].as_str())
            .unwrap();
        assert_eq!(
            legacy_user_commands(&doc, entry),
            vec![
                format!("user-before-{event}"),
                format!("user-after-{event}")
            ],
            "-- 只移除 Kaya 自有的 v1 条目"
        );
    }
    assert_eq!(doc["env"]["USER"], "kept");
    assert!(load_enabled_consent(&f.home).unwrap().is_empty());
    assert!(!t.owner_path().exists());
    // disable 不是迁移：manifest 仍为 schema 1，consent 仍是 v1 协议号。
    let manifest = f.manager.manifest(&t).unwrap().unwrap();
    assert_eq!(manifest.schema, 1);
    assert_eq!(manifest.consent.adapter_schema, 1);
    assert_eq!(manifest.consent.contract_revision, 0);
    assert!(!manifest.consent.is_v2());
}

#[test]
fn v1_kimi_installation_disable_keeps_schema_and_user_hooks() {
    let f = fixture();
    let t = resolve_fixture("kimi-code", "2.4.1", &f.base, &f.home).unwrap();
    let (_, legacy_entries) = install_legacy_fixture(&f, &t, "legacy-kimi", 5);
    assert_eq!(load_enabled_consent(&f.home).unwrap().len(), 1);
    let disabled = f.manager.disable(&t, "5").unwrap();
    assert_eq!(disabled.state, ObservationInstallState::NotEnabled);
    let doc =
        configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref()).unwrap();
    for entry in &legacy_entries {
        let event = entry.value["event"].as_str().unwrap();
        assert_eq!(
            legacy_user_commands(&doc, entry),
            vec![
                format!("user-before-{event}"),
                format!("user-after-{event}")
            ]
        );
    }
    assert!(load_enabled_consent(&f.home).unwrap().is_empty());
    let manifest = f.manager.manifest(&t).unwrap().unwrap();
    assert_eq!(manifest.schema, 1);
    assert_eq!(manifest.consent.adapter_schema, 1);
    assert_eq!(manifest.consent.contract_revision, 0);
}

/// 旧 reader 只懂 schema=1；读到 v2 manifest 时必须 fail-closed。
#[derive(serde::Deserialize)]
struct LegacyReaderManifest {
    schema: u32,
}
fn legacy_reader_read(path: &Path) -> Result<(), String> {
    let manifest: LegacyReaderManifest =
        files::read_json(path)?.ok_or("observation_manifest_unavailable")?;
    if manifest.schema != 1 {
        return Err("observation_manifest_invalid".into());
    }
    Ok(())
}

#[test]
fn legacy_reader_rejects_v2_manifest_and_preserves_config_and_paused_scopes() {
    use crate::agents::observation::{
        AutomaticContinuationFence, AutomationScopeState, FenceReason, InitialScopeState,
        ScopeIdentity,
    };
    let f = fixture();
    let t = target(&f);
    f.manager.enable(&t, "0").unwrap();
    let manifest_path = f.manager.manifest_path(&t).unwrap();
    let before_config = read(&t.config_path).unwrap();
    let before_manifest = read(&manifest_path).unwrap();
    // 真实 paused scope 文件：旧 reader 不得清除暂停。
    let scope_path = f.home.join("agent-observation/automation-scopes.json");
    let fence = AutomaticContinuationFence::load(&scope_path, "epoch");
    let scope = fence
        .register(
            ScopeIdentity::new(
                "device",
                "boot",
                "install",
                4242,
                777,
                "pane",
                "generation",
                "writer",
                "pty",
            )
            .unwrap(),
            InitialScopeState::Open,
        )
        .unwrap();
    let paused = fence
        .pause(&scope.scope_id, FenceReason::NativeInterrupt)
        .unwrap();
    let before_scopes = std::fs::read(&scope_path).unwrap();
    // 旧 reader 回滚夹具：必须 Err，且不触碰配置、manifest 或 scope。
    assert_eq!(
        legacy_reader_read(&manifest_path).unwrap_err(),
        "observation_manifest_invalid"
    );
    assert_eq!(read(&t.config_path).unwrap(), before_config);
    assert_eq!(read(&manifest_path).unwrap(), before_manifest);
    assert_eq!(std::fs::read(&scope_path).unwrap(), before_scopes);
    // 新 reader 仍能读同一条 v2 安装，旧 reader 的失败不代表协议被撤回。
    assert_eq!(load_enabled_consent(&f.home).unwrap().len(), 1);
    assert_eq!(f.manager.installed_targets().unwrap().len(), 1);
    let reopened = AutomaticContinuationFence::load(&scope_path, "epoch-2");
    let snapshot = reopened
        .snapshots()
        .into_iter()
        .find(|current| current.scope_id == scope.scope_id)
        .expect("暂停 scope 必须保留");
    assert_eq!(snapshot.state, AutomationScopeState::Paused);
    assert_eq!(snapshot.revision, paused.revision);
}

const THIRD_PARTY_CLAUDE: &str = r#"{"env":{"USER":"kept"},"hooks":{"Stop":[{"hooks":[{"type":"command","command":"user-first"}]}]}}"#;

/// 校验失败只回滚本次 Kaya 事务：第三方配置逐字保留、本次新建 helper 删除、manifest 不 enabled。
#[test]
fn validator_failure_rolls_back_only_kaya_changes() {
    let f = fixture();
    let t = target(&f);
    std::fs::create_dir_all(t.config_path.parent().unwrap()).unwrap();
    std::fs::write(&t.config_path, THIRD_PARTY_CLAUDE).unwrap();
    let helper_path = f.manager.helper().unwrap().0;
    assert!(!helper_path.exists());
    let installer = rejecting(&f, "observation_config_validation_failed");
    assert_eq!(
        installer.enable(&t, "0").unwrap_err(),
        "observation_config_validation_failed"
    );
    assert!(
        !helper_path.exists(),
        "a helper created by this transaction must not survive rollback"
    );
    assert_eq!(
        std::fs::read(&t.config_path).unwrap(),
        THIRD_PARTY_CLAUDE.as_bytes(),
        "third-party config must be restored verbatim"
    );
    let manifest = f.manager.manifest(&t).unwrap().unwrap();
    assert!(!manifest.enabled);
    assert!(!manifest.conflict);
    assert!(manifest.entries.is_empty());
    assert!(
        manifest.pending.is_none(),
        "recovery must close the transaction"
    );
    assert!(!t.owner_path().exists());
    assert!(load_enabled_consent(&f.home).unwrap().is_empty());
    // 现有恢复流程可重复收口且零写入。
    let before = read(&t.config_path).unwrap();
    f.manager.recover(&t).unwrap();
    assert_eq!(
        f.manager.inspect(&t).unwrap().state,
        ObservationInstallState::NotEnabled
    );
    assert_eq!(read(&t.config_path).unwrap(), before);
    assert!(!helper_path.exists());
}

/// 已有 helper 不属于本次事务：校验失败绝不删除。
#[test]
fn validator_failure_keeps_preexisting_helper() {
    let f = fixture();
    let t = target(&f);
    let (helper_path, helper_bytes, _) = f.manager.helper().unwrap();
    files::mkdir(helper_path.parent().unwrap()).unwrap();
    files::exclusive(&helper_path, &helper_bytes, true).unwrap();
    let installer = rejecting(&f, "observation_config_validation_failed");
    assert_eq!(
        installer.enable(&t, "0").unwrap_err(),
        "observation_config_validation_failed"
    );
    assert_eq!(std::fs::read(&helper_path).unwrap(), helper_bytes);
    assert_eq!(
        f.manager.inspect(&t).unwrap().state,
        ObservationInstallState::NotEnabled
    );
}

/// 校验期间出现外部编辑 → 恢复冲突，本次新建 helper 也保留（不删除无法证明归属的文件）。
#[test]
fn validator_failure_preserves_helper_when_recovery_conflicts() {
    struct EditingReject {
        path: PathBuf,
        bytes: Vec<u8>,
    }
    impl ConfigValidator for EditingReject {
        fn validate(
            &self,
            _target: &ObservationTarget,
            _timeout: std::time::Duration,
        ) -> Result<(), String> {
            std::fs::write(&self.path, &self.bytes).unwrap();
            Err("observation_config_validation_failed".into())
        }
    }
    let f = fixture();
    let t = target(&f);
    std::fs::create_dir_all(t.config_path.parent().unwrap()).unwrap();
    std::fs::write(&t.config_path, THIRD_PARTY_CLAUDE).unwrap();
    let edited = br#"{"env":{"USER":"editor"},"hooks":{}}"#.to_vec();
    let installer = ObservationInstaller::new(&f.home, f.manager.helper.clone())
        .with_config_validator(Arc::new(EditingReject {
            path: t.config_path.clone(),
            bytes: edited.clone(),
        }));
    assert_eq!(
        installer.enable(&t, "0").unwrap_err(),
        "observation_config_validation_failed"
    );
    let manifest = f.manager.manifest(&t).unwrap().unwrap();
    assert!(
        manifest.conflict,
        "external edit must be reported as conflict"
    );
    assert!(!manifest.enabled);
    assert_eq!(
        std::fs::read(&t.config_path).unwrap(),
        edited,
        "external edit is never overwritten"
    );
    assert!(
        f.manager.helper().unwrap().0.exists(),
        "a helper cannot be deleted while recovery is unresolved"
    );
    assert!(load_enabled_consent(&f.home).unwrap().is_empty());
}

/// 未注入精确入口的 Kimi 安装必须 fail-closed；其他 Agent 不需要校验器。
/// 上界是刻意选的：低于配置写入共用的 2s `config_lock` 等待，且仍 fail-closed。
#[test]
fn validation_timeout_stays_below_the_shared_config_lock_wait() {
    assert_eq!(
        validation::VALIDATION_TIMEOUT,
        std::time::Duration::from_millis(1500)
    );
    assert!(validation::VALIDATION_TIMEOUT < std::time::Duration::from_secs(2));
}

#[test]
fn kimi_install_without_precise_validator_fails_closed() {
    let f = unvalidated_fixture();
    let t = resolve_fixture("kimi-code", "2.6.1", &f.base, &f.home).unwrap();
    let helper_path = f.manager.helper().unwrap().0;
    assert_eq!(
        f.manager.enable(&t, "0").unwrap_err(),
        "observation_config_validator_unavailable"
    );
    // 预检早于任何写入：不建 kaya 状态目录、不写 manifest、不碰用户配置。
    assert!(
        !f.home.exists(),
        "unavailable validator must not create kaya state"
    );
    assert!(f.manager.manifest(&t).unwrap().is_none());
    assert!(!t.config_path.exists());
    assert!(!helper_path.exists());
    assert!(load_enabled_consent(&f.home).unwrap().is_empty());
    // repair 走同一预检，不能静默 Noop。
    let accepting = ObservationInstaller::new(&f.home, f.manager.helper.clone())
        .with_config_validator(Arc::new(AcceptConfigValidator));
    let rolled_back = f.manager.inspect(&t).unwrap();
    assert_eq!(rolled_back.state, ObservationInstallState::NotEnabled);
    let installed = accepting.enable(&t, &rolled_back.revision).unwrap();
    assert_eq!(installed.state, ObservationInstallState::Installed);
    // 模拟丢失一个 Kaya 条目（repair 的真实入口），再断言失败时逐字还原。
    let mut doc =
        configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref()).unwrap();
    doc["hooks"].as_array_mut().unwrap().remove(0);
    std::fs::write(
        &t.config_path,
        configuration::encode(&t.config_path, &doc).unwrap(),
    )
    .unwrap();
    let before = read(&t.config_path).unwrap();
    let manifest_path = f.manager.manifest_path(&t).unwrap();
    let before_manifest = read(&manifest_path).unwrap();
    assert_eq!(
        f.manager.repair(&t, &installed.revision).unwrap_err(),
        "observation_config_validator_unavailable"
    );
    assert_eq!(
        read(&t.config_path).unwrap(),
        before,
        "unavailable validator must not touch the config at all"
    );
    assert_eq!(
        read(&manifest_path).unwrap(),
        before_manifest,
        "zero-write preflight leaves the existing installation untouched"
    );
    assert_eq!(
        load_enabled_consent(&f.home).unwrap().len(),
        1,
        "a repair that never started must not revoke the existing consent"
    );
    // 其他 Agent 没有官方校验器，也不需要精确入口。
    let claude = resolve_fixture("claude-code", "2.1.318", &f.base, &f.home).unwrap();
    assert_eq!(
        f.manager.enable(&claude, "0").unwrap().state,
        ObservationInstallState::Installed
    );
}

/// 注入的超时、stdout/stderr 文本或路径只能变成固定短码。
#[test]
fn validator_errors_are_fixed_short_codes_without_output_or_paths() {
    for leaked in [
        "SECRET stdout token",
        "stderr /Users/alice/.kimi-code/config.toml failed",
        "timeout after 1s",
    ] {
        let f = fixture();
        let t = resolve_fixture("kimi-code", "2.6.1", &f.base, &f.home).unwrap();
        let error = rejecting(&f, leaked).enable(&t, "0").unwrap_err();
        assert_eq!(error, "observation_config_validation_failed");
        assert!(!error.contains("SECRET"));
        assert!(!error.contains("/Users/"));
    }
}

#[cfg(unix)]
fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// 官方校验器使用精确入口、固定 argv、目标 `KIMI_CODE_HOME`，且丢弃输出。
#[cfg(unix)]
#[test]
fn official_validator_uses_exact_executable_argv_and_target_home() {
    let f = unvalidated_fixture();
    let t = resolve_fixture("kimi-code", "2.6.1", &f.base, &f.home).unwrap();
    std::fs::create_dir_all(t.config_path.parent().unwrap()).unwrap();
    let argv_log = f._temp.path().join("argv");
    let home_log = f._temp.path().join("home");
    let script = f._temp.path().join("kimi-exact");
    write_executable(
        &script,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s\\n' \"$KIMI_CODE_HOME\" > '{}'\nexit 0\n",
            argv_log.display(),
            home_log.display()
        ),
    );
    OfficialConfigValidator::new(ExactVersionInvocation {
        executable: script.clone(),
        script: None,
    })
    .validate(&t, std::time::Duration::from_secs(10))
    .unwrap();
    let argv: Vec<String> = std::fs::read_to_string(&argv_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(argv, vec!["doctor".to_owned(), "config".to_owned()]);
    assert_eq!(
        std::fs::read_to_string(&home_log).unwrap().trim(),
        t.config_path.parent().unwrap().to_str().unwrap()
    );
    // node 形态：script 作为 argv0 传入，绝不换程序。
    let entry = f._temp.path().join("kimi.js");
    std::fs::write(&entry, "// entry").unwrap();
    let argv_log = f._temp.path().join("argv-script");
    write_executable(
        &script,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 0\n",
            argv_log.display()
        ),
    );
    OfficialConfigValidator::new(ExactVersionInvocation {
        executable: script,
        script: Some(entry.clone()),
    })
    .validate(&t, std::time::Duration::from_secs(10))
    .unwrap();
    let argv: Vec<String> = std::fs::read_to_string(&argv_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        argv,
        vec![
            entry.display().to_string(),
            "doctor".to_owned(),
            "config".to_owned()
        ]
    );
}

/// 非零退出与输出内容都只得到固定短码；不读 stdout/stderr。
#[cfg(unix)]
#[test]
fn official_validator_failure_is_a_fixed_code_without_output() {
    let f = unvalidated_fixture();
    let t = resolve_fixture("kimi-code", "2.6.1", &f.base, &f.home).unwrap();
    let script = f._temp.path().join("kimi-fail");
    write_executable(
        &script,
        "#!/bin/sh\nprintf 'SECRET stdout\\n'\nprintf 'SECRET stderr %s\\n' \"$KIMI_CODE_HOME\" >&2\nexit 3\n",
    );
    let error = OfficialConfigValidator::new(ExactVersionInvocation {
        executable: script,
        script: None,
    })
    .validate(&t, std::time::Duration::from_secs(1))
    .unwrap_err();
    assert_eq!(error, "observation_config_validation_failed");
    assert!(!error.contains("SECRET"));
}

/// 超过绝对上限必须 kill 并返回固定短码，不能挂住安装。
#[cfg(unix)]
#[test]
fn official_validator_timeout_is_a_fixed_code() {
    let f = unvalidated_fixture();
    let t = resolve_fixture("kimi-code", "2.6.1", &f.base, &f.home).unwrap();
    let script = f._temp.path().join("kimi-hang");
    write_executable(&script, "#!/bin/sh\nexec sleep 5\n");
    let error = OfficialConfigValidator::new(ExactVersionInvocation {
        executable: script,
        script: None,
    })
    .validate(&t, std::time::Duration::from_millis(150))
    .unwrap_err();
    assert_eq!(error, "observation_config_validation_failed");
}

/// 其他三家没有已确认的官方校验器：即使入口不存在也不臆造命令。
#[test]
fn official_validator_never_invents_commands_for_other_agents() {
    let f = unvalidated_fixture();
    let missing = f._temp.path().join("missing-kimi");
    for agent in ["claude-code", "codex", "opencode"] {
        let t = resolve_fixture(agent, "1.0.0", &f.base, &f.home).unwrap();
        assert_eq!(
            OfficialConfigValidator::new(ExactVersionInvocation {
                executable: missing.clone(),
                script: None,
            })
            .validate(&t, std::time::Duration::from_secs(1)),
            Ok(())
        );
    }
}

// ---- 阶段验收矩阵：未登记版本 enable+repair、v1 显式迁移/disable ----

const MATRIX_AGENTS: [&str; 4] = ["claude-code", "codex", "kimi-code", "opencode"];

fn matrix_user_plugin(t: &ObservationTarget) -> PathBuf {
    t.config_path.with_file_name("user-plugin.js")
}

/// 第三方配置：JSON 三家写同结构 hooks，Kimi 走 TOML 的 flat hooks 数组。
fn write_third_party_config(t: &ObservationTarget) {
    std::fs::create_dir_all(t.config_path.parent().unwrap()).unwrap();
    if t.agent_id == "opencode" {
        std::fs::write(matrix_user_plugin(t), b"// user plugin\n").unwrap();
        return;
    }
    let doc = if t.agent_id == "kimi-code" {
        serde_json::json!({
            "env":{"USER":"kept"},
            "hooks":[{"event":"Stop","command":"user-stop","timeout":1}]
        })
    } else {
        serde_json::json!({
            "env":{"USER":"kept"},
            "hooks":{"Stop":[{"hooks":[{"type":"command","command":"user-stop"}]}]}
        })
    };
    std::fs::write(
        &t.config_path,
        configuration::encode(&t.config_path, &doc).unwrap(),
    )
    .unwrap();
}

/// 第三方内容逐字保留（env + 指定用户 hook / 用户插件）。
fn assert_third_party_kept(t: &ObservationTarget, markers: &[&str]) {
    if t.agent_id == "opencode" {
        assert_eq!(
            read(&matrix_user_plugin(t)).unwrap().as_deref(),
            Some(b"// user plugin\n".as_slice()),
            "OpenCode 用户插件必须逐字保留"
        );
        return;
    }
    let doc =
        configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref()).unwrap();
    assert_eq!(doc["env"]["USER"], "kept");
    let hooks = serde_json::to_string(&doc["hooks"]).unwrap();
    for marker in markers {
        assert!(
            hooks.contains(marker),
            "第三方 hook 必须保留: {marker} in {hooks}"
        );
    }
}

/// 精确统计 slot 中与 value 逐字相等的条目数（不走「过滤后」计数）。
fn entry_count(doc: &serde_json::Value, entry: &OwnedEntry) -> usize {
    let mut value = doc;
    for key in &entry.slot {
        let Some(next) = value.get(key) else {
            return 0;
        };
        value = next;
    }
    value
        .as_array()
        .map(|array| array.iter().filter(|item| **item == entry.value).count())
        .unwrap_or(0)
}

fn assert_entry_absent(doc: &serde_json::Value, entry: &OwnedEntry) {
    assert_eq!(
        entry_count(doc, entry),
        0,
        "旧 Kaya 条目必须被精确删除: {:?}",
        entry.slot
    );
}

fn assert_entry_present_once(doc: &serde_json::Value, entry: &OwnedEntry) {
    assert_eq!(
        entry_count(doc, entry),
        1,
        "Kaya 条目必须恰好存在一次: {:?}",
        entry.slot
    );
}

/// v2 enable / repair 的第三方结构快照：JSON 三家记 env 与用户 hook 节点，
/// OpenCode 记用户插件字节。只证明值与位置；v1 迁移由独立用例负责。
enum ThirdParty {
    UserPlugin(Vec<u8>),
    Doc {
        env: serde_json::Value,
        user_hook: serde_json::Value,
    },
}

fn capture_third_party(t: &ObservationTarget) -> ThirdParty {
    if t.agent_id == "opencode" {
        return ThirdParty::UserPlugin(std::fs::read(matrix_user_plugin(t)).unwrap());
    }
    let doc =
        configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref()).unwrap();
    let user_hook = if t.agent_id == "kimi-code" {
        doc["hooks"][0].clone()
    } else {
        doc["hooks"]["Stop"][0].clone()
    };
    ThirdParty::Doc {
        env: doc["env"].clone(),
        user_hook,
    }
}

fn assert_third_party_structurally_kept(t: &ObservationTarget, snapshot: &ThirdParty) {
    match snapshot {
        ThirdParty::UserPlugin(bytes) => assert_eq!(
            read(&matrix_user_plugin(t)).unwrap().as_deref(),
            Some(bytes.as_slice()),
            "OpenCode 用户插件必须逐字保留"
        ),
        ThirdParty::Doc { env, user_hook } => {
            let doc =
                configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref())
                    .unwrap();
            assert_eq!(&doc["env"], env, "第三方 env 必须逐字保留");
            let current = if t.agent_id == "kimi-code" {
                doc["hooks"][0].clone()
            } else {
                doc["hooks"]["Stop"][0].clone()
            };
            assert_eq!(
                &current, user_hook,
                "第三方 hook 的值与位置必须保持（新条目只能追加）"
            );
        }
    }
}

/// OpenCode 的 v1 安装是单一自有插件文件（`manifest.artifact`），不是 JSON hooks。
fn install_legacy_opencode(
    f: &Fixture,
    t: &ObservationTarget,
    installation_id: &str,
    revision: u64,
) -> (ObservationConsent, Vec<u8>) {
    let artifact = f.manager.helper.as_ref().unwrap();
    let consent = ObservationConsent {
        installation_id: installation_id.into(),
        target_id: t.target_id.clone(),
        agent_id: t.agent_id.clone(),
        agent_version: t.agent_version.clone(),
        adapter_schema: 1,
        contract_revision: 0,
        revision,
        helper_path: artifact.source_path.clone(),
        helper_sha256: artifact.sha256.clone(),
    };
    let plugin = b"// Kaya observation v1 plugin\n".to_vec();
    std::fs::create_dir_all(t.config_path.parent().unwrap()).unwrap();
    std::fs::write(&t.config_path, &plugin).unwrap();
    files::write_json(&t.owner_path(), &t.owner()).unwrap();
    files::write_json(
        &f.manager.manifest_path(t).unwrap(),
        &serde_json::json!({
            "schema": 1, "config_path": t.config_path,
            "consent": {
                "installation_id": consent.installation_id,
                "target_id": consent.target_id,
                "agent_id": consent.agent_id,
                "agent_version": consent.agent_version,
                "revision": consent.revision,
                "helper_path": consent.helper_path,
                "helper_sha256": consent.helper_sha256
            },
            "enabled": true, "conflict": false, "entries": [],
            "artifact": {"path": t.config_path, "sha256": hash(&plugin)},
            "pending": null
        }),
    )
    .unwrap();
    (consent, plugin)
}

/// 四家 Agent：未登记 CLI 版本仍可 v2 启用与修复；第三方 env / 用户 hook 的值与
/// 位置保持（OpenCode 用户插件逐字不变）。v1 替换证明由迁移用例负责。
#[test]
fn unknown_version_enable_and_repair_matrix_covers_all_four_agents() {
    for agent in MATRIX_AGENTS {
        let f = fixture();
        let t = resolve_fixture(agent, "9.9.9", &f.base, &f.home).unwrap();
        write_third_party_config(&t);
        let third_party = capture_third_party(&t);
        let installed = f.manager.enable(&t, "0").unwrap();
        assert_eq!(
            installed.state,
            ObservationInstallState::Installed,
            "{agent}: 未登记版本必须可启用"
        );
        assert_eq!(
            installed.compatibility,
            ObservationCompatibility::Experimental
        );
        let manifest = f.manager.manifest(&t).unwrap().unwrap();
        assert_eq!(manifest.schema, SCHEMA);
        assert!(manifest.consent.is_v2());
        assert_eq!(manifest.consent.agent_version, "9.9.9");
        if agent == "opencode" {
            let body = String::from_utf8(read(&t.config_path).unwrap().unwrap()).unwrap();
            assert!(body.contains("Kaya observation v2"));
            assert!(!body.contains("Kaya observation v1"));
            assert_eq!(
                hash(&std::fs::read(&t.config_path).unwrap()),
                manifest.artifact.as_ref().unwrap().sha256
            );
        } else {
            let doc =
                configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref())
                    .unwrap();
            for entry in &manifest.entries {
                assert_entry_present_once(&doc, entry);
            }
            let text = String::from_utf8(read(&t.config_path).unwrap().unwrap()).unwrap();
            assert!(text.contains("--adapter-schema"));
            assert!(!text.contains("--agent-version"));
        }
        assert_third_party_structurally_kept(&t, &third_party);

        // 丢失一项目有内容 → NeedsRepair；repair 必须恢复且不动第三方。
        if agent == "opencode" {
            std::fs::remove_file(&t.config_path).unwrap();
        } else {
            let mut doc =
                configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref())
                    .unwrap();
            let entry = manifest.entries[0].clone();
            let array = doc
                .get_mut("hooks")
                .and_then(|hooks| {
                    if entry.slot.len() == 1 {
                        hooks.as_array_mut()
                    } else {
                        hooks.get_mut(&entry.slot[1]).and_then(|v| v.as_array_mut())
                    }
                })
                .unwrap();
            array.retain(|item| *item != entry.value);
            std::fs::write(
                &t.config_path,
                configuration::encode(&t.config_path, &doc).unwrap(),
            )
            .unwrap();
        }
        assert_eq!(
            f.manager.inspect(&t).unwrap().state,
            ObservationInstallState::NeedsRepair,
            "{agent}: 缺失自有内容必须可修复"
        );
        let repaired = f.manager.repair(&t, &installed.revision).unwrap();
        assert_eq!(repaired.state, ObservationInstallState::Installed);
        assert_eq!(
            repaired.compatibility,
            ObservationCompatibility::Experimental
        );
        if agent == "opencode" {
            let body = String::from_utf8(read(&t.config_path).unwrap().unwrap()).unwrap();
            assert!(body.contains("Kaya observation v2"));
        } else {
            let doc =
                configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref())
                    .unwrap();
            for entry in &f.manager.manifest(&t).unwrap().unwrap().entries {
                assert_entry_present_once(&doc, entry);
            }
        }
        assert_third_party_structurally_kept(&t, &third_party);
        assert_eq!(load_enabled_consent(&f.home).unwrap().len(), 1);
    }
}

/// 四家 Agent：v1 安装只能显式迁移（repair）；旧自有条目精确删除、新 v2 条目
/// 恰好一次、第三方配置逐字保留；未迁移时零自动写入。
#[test]
fn v1_explicit_migration_matrix_covers_all_four_agents() {
    for agent in MATRIX_AGENTS {
        let f = fixture();
        let t = resolve_fixture(agent, "9.9.9", &f.base, &f.home).unwrap();
        let (legacy, legacy_entries, legacy_plugin) = if agent == "opencode" {
            let (consent, plugin) = install_legacy_opencode(&f, &t, "legacy-open", 3);
            std::fs::write(matrix_user_plugin(&t), b"// user plugin\n").unwrap();
            (consent, Vec::new(), Some(plugin))
        } else {
            let (consent, entries) = install_legacy_fixture(&f, &t, "legacy-install", 3);
            (consent, entries, None)
        };
        // 非空洞证明：迁移前旧内容确实存在。
        match &legacy_plugin {
            Some(plugin) => assert_eq!(
                read(&t.config_path).unwrap().as_deref(),
                Some(plugin.as_slice())
            ),
            None => {
                let doc =
                    configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref())
                        .unwrap();
                for entry in &legacy_entries {
                    assert_entry_present_once(&doc, entry);
                }
            }
        }
        let before_config = read(&t.config_path).unwrap();
        let inspected = f.manager.inspect(&t).unwrap();
        assert_eq!(inspected.state, ObservationInstallState::NeedsRepair);
        assert_eq!(
            inspected.reason_code.as_deref(),
            Some("observation_protocol_upgrade_required"),
            "{agent}: v1 必须要求显式迁移"
        );
        assert_eq!(
            read(&t.config_path).unwrap(),
            before_config,
            "inspect 零写入"
        );
        assert_eq!(
            f.manager.repair(&t, "2").unwrap_err(),
            "observation_stale_revision"
        );
        assert_eq!(read(&t.config_path).unwrap(), before_config);

        let repaired = f.manager.repair(&t, "3").unwrap();
        assert_eq!(repaired.state, ObservationInstallState::Installed);
        let manifest = f.manager.manifest(&t).unwrap().unwrap();
        assert_eq!(manifest.schema, SCHEMA);
        assert!(manifest.consent.is_v2());
        assert_eq!(manifest.consent.installation_id, legacy.installation_id);
        if agent == "opencode" {
            let body = String::from_utf8(read(&t.config_path).unwrap().unwrap()).unwrap();
            assert!(body.contains("Kaya observation v2"));
            assert!(
                !body.contains("Kaya observation v1 plugin"),
                "旧自有插件内容必须被替换"
            );
            assert_eq!(
                hash(&std::fs::read(&t.config_path).unwrap()),
                manifest.artifact.as_ref().unwrap().sha256
            );
        } else {
            let doc =
                configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref())
                    .unwrap();
            for entry in &legacy_entries {
                assert_entry_absent(&doc, entry);
            }
            for entry in &manifest.entries {
                assert_entry_present_once(&doc, entry);
            }
            let text = String::from_utf8(read(&t.config_path).unwrap().unwrap()).unwrap();
            assert!(text.contains("--adapter-schema"));
            assert!(!text.contains("--agent-version"));
        }
        assert_third_party_kept(&t, &["user-before-Stop", "user-after-Stop"]);
    }
}

/// 四家 Agent：未迁移的 v1 安装仍可显式 disable；旧 Kaya 条目/插件精确删除，
/// 第三方配置逐字保留，manifest 保持 schema 1（disable 不是迁移）。
#[test]
fn v1_disable_matrix_covers_all_four_agents_without_leaving_kaya_entries() {
    for agent in MATRIX_AGENTS {
        let f = fixture();
        let t = resolve_fixture(agent, "9.9.9", &f.base, &f.home).unwrap();
        let (legacy_entries, legacy_plugin) = if agent == "opencode" {
            let (_, plugin) = install_legacy_opencode(&f, &t, "legacy-open", 2);
            std::fs::write(matrix_user_plugin(&t), b"// user plugin\n").unwrap();
            (Vec::new(), Some(plugin))
        } else {
            (install_legacy_fixture(&f, &t, "legacy-install", 2).1, None)
        };
        // 非空洞证明：disable 前旧条目 / 插件确实存在，之后的不存在断言才有意义。
        match &legacy_plugin {
            Some(plugin) => assert_eq!(
                read(&t.config_path).unwrap().as_deref(),
                Some(plugin.as_slice())
            ),
            None => {
                let doc =
                    configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref())
                        .unwrap();
                assert!(!legacy_entries.is_empty());
                for entry in &legacy_entries {
                    assert_entry_present_once(&doc, entry);
                }
            }
        }
        let disabled = f.manager.disable(&t, "2").unwrap();
        assert_eq!(disabled.state, ObservationInstallState::NotEnabled);
        if agent == "opencode" {
            assert!(
                !t.config_path.exists(),
                "旧自有插件必须被删除，且不残留 v1 内容"
            );
            assert_eq!(read(&t.config_path).unwrap(), None);
        } else {
            let doc =
                configuration::parse(&t.config_path, read(&t.config_path).unwrap().as_deref())
                    .unwrap();
            for entry in &legacy_entries {
                assert_entry_absent(&doc, entry);
            }
            let text = String::from_utf8(read(&t.config_path).unwrap().unwrap()).unwrap();
            assert!(!text.contains("--agent-version"));
            assert!(!text.contains("--adapter-schema"));
        }
        assert_third_party_kept(&t, &["user-before-Stop", "user-after-Stop"]);
        assert!(load_enabled_consent(&f.home).unwrap().is_empty());
        assert!(!t.owner_path().exists());
        let manifest = f.manager.manifest(&t).unwrap().unwrap();
        assert_eq!(manifest.schema, LEGACY_SCHEMA, "disable 不是迁移");
        assert_eq!(manifest.consent.adapter_schema, 1);
        assert_eq!(manifest.consent.contract_revision, 0);
        assert!(!manifest.consent.is_v2());
        assert!(
            manifest.entries.is_empty(),
            "disable 后不得保留任何 owned entry"
        );
        assert!(manifest.artifact.is_none());
    }
}
