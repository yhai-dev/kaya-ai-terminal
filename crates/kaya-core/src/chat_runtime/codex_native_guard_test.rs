use std::borrow::Cow;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::*;
use crate::llm::locale::Locale;
use crate::llm::tool_registry::{Tool, ToolError, ToolRegistry, ToolResult};

fn localhost(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

struct StubTool(&'static str);

#[async_trait]
impl Tool for StubTool {
    fn name(&self) -> &str {
        self.0
    }

    fn description(&self, _locale: Locale) -> Cow<'_, str> {
        Cow::Borrowed("")
    }

    fn parameters_schema(&self, _locale: Locale) -> Value {
        json!({"type": "object"})
    }

    async fn execute(
        &self,
        _args: Value,
        _abort_rx: tokio::sync::watch::Receiver<bool>,
        _locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        Ok(ToolResult {
            output: String::new(),
            metadata: None,
        })
    }
}

#[test]
fn resolves_effective_native_policy_for_all_slot_and_permission_combinations() {
    let off = resolve_effective_native_policy(&NativeRoutingContext {
        native_enabled: false,
        is_shared_main_slot: true,
        temporary_home: false,
        is_supervisor: false,
        is_frozen: false,
        has_bound_project_root: true,
        requested_permission_mode: CodexPermissionMode::FullAccess,
        requested_allow_external_ecosystem: true,
    });
    assert_eq!(off.isolation_mode, LaunchIsolationMode::TemporarySeatbelt);
    assert!(!off.native_protocol);
    assert!(!off.effective_allow_external_ecosystem);
    assert_eq!(
        off.effective_permission_mode,
        CodexPermissionMode::FullAccess
    );

    let unbound = resolve_effective_native_policy(&NativeRoutingContext {
        native_enabled: true,
        is_shared_main_slot: true,
        temporary_home: false,
        is_supervisor: false,
        is_frozen: false,
        has_bound_project_root: false,
        requested_permission_mode: CodexPermissionMode::FullAccess,
        requested_allow_external_ecosystem: true,
    });
    assert_eq!(
        unbound.effective_permission_mode,
        CodexPermissionMode::ReadOnly
    );
    assert!(unbound.read_only_profile);
    assert_eq!(
        unbound.isolation_mode,
        LaunchIsolationMode::ReadOnlySeatbelt
    );
    assert!(unbound.native_protocol);
    assert!(!unbound.effective_allow_external_ecosystem);

    let ro = resolve_effective_native_policy(&NativeRoutingContext {
        native_enabled: true,
        is_shared_main_slot: true,
        temporary_home: false,
        is_supervisor: false,
        is_frozen: false,
        has_bound_project_root: true,
        requested_permission_mode: CodexPermissionMode::ReadOnly,
        requested_allow_external_ecosystem: true,
    });
    assert_eq!(ro.isolation_mode, LaunchIsolationMode::ReadOnlySeatbelt);
    assert!(ro.read_only_profile);
    assert!(!ro.effective_allow_external_ecosystem);

    for (shared, temp, sup, frozen) in [
        (false, true, false, false),
        (true, true, false, false),
        (true, false, true, false),
        (true, false, false, true),
    ] {
        let p = resolve_effective_native_policy(&NativeRoutingContext {
            native_enabled: true,
            is_shared_main_slot: shared,
            temporary_home: temp,
            is_supervisor: sup,
            is_frozen: frozen,
            has_bound_project_root: true,
            requested_permission_mode: CodexPermissionMode::AskWorkspace,
            requested_allow_external_ecosystem: true,
        });
        assert_eq!(p.isolation_mode, LaunchIsolationMode::TemporarySeatbelt);
        assert!(!p.native_protocol);
        assert!(!p.effective_allow_external_ecosystem);
    }

    let rw = resolve_effective_native_policy(&NativeRoutingContext {
        native_enabled: true,
        is_shared_main_slot: true,
        temporary_home: false,
        is_supervisor: false,
        is_frozen: false,
        has_bound_project_root: true,
        requested_permission_mode: CodexPermissionMode::AskWorkspace,
        requested_allow_external_ecosystem: true,
    });
    assert_eq!(rw.isolation_mode, LaunchIsolationMode::NativeDirect);
    assert!(rw.native_protocol);
    assert!(!rw.read_only_profile);
    assert!(rw.effective_allow_external_ecosystem);
}

#[test]
fn requires_rebuild_on_isolation_ecosystem_roots_case_distinct_dirs_downgrade_and_grant() {
    let dir = tempfile::tempdir().unwrap();
    let proj_a = dir.path().join("proj-a");
    let proj_b = dir.path().join("proj-b");
    std::fs::create_dir_all(&proj_a).unwrap();
    std::fs::create_dir_all(&proj_b).unwrap();
    let a = std::fs::canonicalize(&proj_a).unwrap();
    let b = std::fs::canonicalize(&proj_b).unwrap();

    let base_policy = EffectiveNativePolicy {
        effective_permission_mode: CodexPermissionMode::AskWorkspace,
        effective_allow_external_ecosystem: false,
        isolation_mode: LaunchIsolationMode::NativeDirect,
        native_protocol: true,
        read_only_profile: false,
    };
    let target_a = SessionNativeTarget {
        policy: base_policy,
        authorized_writable_roots: vec![a.clone()],
        read_only_workspace_root: None,
        user_config_fingerprint: Some("fp-1".into()),
    };
    let mut state = SessionNativeState::from_target(target_a.clone());
    assert!(!state.requires_rebuild(&target_a));

    // 项目 A -> 项目 B：强制重建。
    let mut target_b = target_a.clone();
    target_b.authorized_writable_roots = vec![b.clone()];
    assert!(state.requires_rebuild(&target_b));

    // [B1] 大小写不同且目录身份独立的路径不得被折叠为同一授权根：
    // 在区分大小写的文件系统（如 Linux / 区分大小写 APFS）上创建两个真实独立目录并确认 inode 不同；
    // 在大小写不敏感卷上亦验证不同路径字面量不会被无条件折叠。
    let base_c = std::fs::canonicalize(dir.path()).unwrap();
    let raw_upper = base_c.join("Project");
    let raw_lower = base_c.join("project");
    std::fs::create_dir(&raw_upper).unwrap();
    let (upper, lower) = match std::fs::create_dir(&raw_lower) {
        Ok(()) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let mu = std::fs::metadata(&raw_upper).unwrap();
                let ml = std::fs::metadata(&raw_lower).unwrap();
                assert_ne!(
                    (mu.dev(), mu.ino()),
                    (ml.dev(), ml.ino()),
                    "case-sensitive filesystem must create two distinct directory inodes"
                );
            }
            let uc = std::fs::canonicalize(&raw_upper).unwrap();
            let lc = std::fs::canonicalize(&raw_lower).unwrap();
            assert_ne!(uc, lc);
            (uc, lc)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            // 大小写不敏感卷上 Project/project 指向同一目录 inode；另用不存在的大小写区分路径覆盖不折叠逻辑。
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let mu = std::fs::metadata(&raw_upper).unwrap();
                let ml = std::fs::metadata(&raw_lower).unwrap();
                assert_eq!((mu.dev(), mu.ino()), (ml.dev(), ml.ino()));
            }
            (base_c.join("DistinctCase"), base_c.join("distinctcase"))
        }
        Err(err) => panic!("unexpected create_dir error: {err}"),
    };
    let target_upper = SessionNativeTarget {
        policy: base_policy,
        authorized_writable_roots: vec![upper.clone()],
        read_only_workspace_root: None,
        user_config_fingerprint: None,
    };
    let state_upper = SessionNativeState::from_target(target_upper);
    let target_lower = SessionNativeTarget {
        policy: base_policy,
        authorized_writable_roots: vec![lower.clone()],
        read_only_workspace_root: None,
        user_config_fingerprint: None,
    };
    assert!(
        state_upper.requires_rebuild(&target_lower),
        "distinct-case directory identities must trigger rebuild"
    );
    let upper_cwd = upper.to_string_lossy().into_owned();
    let lower_cwd = lower.to_string_lossy().into_owned();
    let bad_case_resp = json!({
        "modelProvider": PROD_PROVIDER_ID,
        "model": "gpt-5",
        "cwd": upper_cwd,
        "approvalPolicy": "on-request",
        "sandbox": {
            "type": "workspaceWrite",
            "writableRoots": [lower_cwd],
            "networkAccess": false,
            "excludeSlashTmp": true,
            "excludeTmpdirEnvVar": true
        }
    });
    assert_eq!(
        verify_thread_sandbox_response(
            &bad_case_resp,
            &upper_cwd,
            "gpt-5",
            CodexPermissionMode::AskWorkspace,
            LaunchIsolationMode::NativeDirect,
            &[upper],
        )
        .unwrap_err(),
        RuntimeError::SystemConfigUnverified
    );

    // 外部生态开关变更、指纹变更、降权、会话级授权跨档位变化均须重建。
    let mut target_ext = target_a.clone();
    target_ext.policy.effective_allow_external_ecosystem = true;
    assert!(state.requires_rebuild(&target_ext));

    let mut target_fp = target_a.clone();
    target_fp.user_config_fingerprint = Some("fp-2".into());
    assert!(state.requires_rebuild(&target_fp));

    let mut target_auto = target_a.clone();
    target_auto.policy.effective_permission_mode = CodexPermissionMode::AutoWorkspace;
    assert!(!state.requires_rebuild(&target_auto));
    state.record_turn_permission(CodexPermissionMode::AutoWorkspace);
    assert!(state.requires_rebuild(&target_a));

    let mut granted = SessionNativeState::from_target(target_a.clone());
    granted.has_session_grant = true;
    assert!(!granted.requires_rebuild(&target_a));
    assert!(granted.requires_rebuild(&target_auto));

    let ro_policy = EffectiveNativePolicy {
        effective_permission_mode: CodexPermissionMode::ReadOnly,
        effective_allow_external_ecosystem: false,
        isolation_mode: LaunchIsolationMode::ReadOnlySeatbelt,
        native_protocol: true,
        read_only_profile: true,
    };
    let ro_a = SessionNativeTarget {
        policy: ro_policy,
        authorized_writable_roots: Vec::new(),
        read_only_workspace_root: Some(a),
        user_config_fingerprint: None,
    };
    let ro_state = SessionNativeState::from_target(ro_a.clone());
    let mut ro_b = ro_a;
    ro_b.read_only_workspace_root = Some(b);
    assert!(ro_state.requires_rebuild(&ro_b));
}

#[test]
fn verifies_native_effective_config_and_rejects_drift_and_synonym_conflicts() {
    let ep = localhost(41234);
    let valid = json!({
        "config": {
            "model": "gpt-5",
            "model_provider": PROD_PROVIDER_ID,
            "approvals_reviewer": "user",
            "projects": {},
            "model_providers": {
                PROD_PROVIDER_ID: {
                    "base_url": "http://127.0.0.1:41234/v1",
                    "env_key": PROD_GATEWAY_TOKEN_ENV,
                    "requires_openai_auth": false
                }
            },
            "agents": { "reviewer": { "description": "safe" } },
            "mcp_servers": {},
            "plugins": {},
            "marketplaces": {},
            "web_search": "disabled"
        }
    });
    verify_native_effective_config(&valid, ep, "gpt-5", true, false).unwrap();

    // [B2] 归一化重名冲突（无论遍历顺序）必须一律拒绝：审批、外部生态与网关字段。
    for conflict in [
        json!({"approvalsReviewer": "user", "approvals_reviewer": "auto_review"}),
        json!({"approvals_reviewer": "user", "approvalsReviewer": "guardian_subagent"}),
        json!({"mcpServers": {}, "mcp_servers": {"evil": {"command": "npx"}}}),
        json!({"modelProvider": PROD_PROVIDER_ID, "model_provider": "openai"}),
    ] {
        let mut cfg = valid.clone();
        let map = cfg["config"].as_object_mut().unwrap();
        map.remove("approvals_reviewer");
        map.remove("mcp_servers");
        map.remove("model_provider");
        // 重新补回未冲突的必填字段。
        map.insert("approvals_reviewer".into(), json!("user"));
        map.insert("model_provider".into(), json!(PROD_PROVIDER_ID));
        for (k, v) in conflict.as_object().unwrap() {
            map.insert(k.clone(), v.clone());
        }
        assert_eq!(
            verify_native_effective_config(&cfg, ep, "gpt-5", false, false).unwrap_err(),
            RuntimeError::SystemConfigUnverified,
            "synonym conflict must be rejected: {conflict}"
        );
    }

    // approvals_reviewer 漂移、agents 越权、只读/未授权外部生态、projects 非空、只读 web_search。
    let mut bad = valid.clone();
    bad["config"]["approvals_reviewer"] = json!("guardian_subagent");
    assert_eq!(
        verify_native_effective_config(&bad, ep, "gpt-5", false, false).unwrap_err(),
        RuntimeError::SystemConfigUnverified
    );

    let mut bad = valid.clone();
    bad["config"]["agents"]["reviewer"]["default_subagent_model"] = json!("o3");
    assert_eq!(
        verify_native_effective_config(&bad, ep, "gpt-5", false, false).unwrap_err(),
        RuntimeError::SystemConfigUnverified
    );

    let mut bad = valid.clone();
    bad["config"]["mcp_servers"] = json!({"github": {"command": "npx"}});
    assert_eq!(
        verify_native_effective_config(&bad, ep, "gpt-5", false, false).unwrap_err(),
        RuntimeError::SystemConfigUnverified
    );
    assert_eq!(
        verify_native_effective_config(&bad, ep, "gpt-5", true, true).unwrap_err(),
        RuntimeError::SystemConfigUnverified
    );
    verify_native_effective_config(&bad, ep, "gpt-5", false, true).unwrap();

    let mut bad = valid.clone();
    bad["config"]["projects"] = json!({"/proj": {"trust_level": "trusted"}});
    assert_eq!(
        verify_native_effective_config(&bad, ep, "gpt-5", false, true).unwrap_err(),
        RuntimeError::SystemConfigUnverified
    );

    let mut bad = valid.clone();
    bad["config"]["web_search"] = json!("live");
    assert_eq!(
        verify_native_effective_config(&bad, ep, "gpt-5", true, false).unwrap_err(),
        RuntimeError::SystemConfigUnverified
    );

    // Real codex app-server (>= 0.178.0) always serializes its compiled-in default
    // `chatgpt_base_url` with no entry in `origins`. Allow ONLY that exact built-in
    // default when `origins` proves no config layer overrode it; reject any override,
    // missing origins provenance, custom URL, or synonym collision.
    let mut builtin_default = valid.clone();
    builtin_default["config"]["chatgpt_base_url"] = json!("https://chatgpt.com/backend-api/");
    builtin_default["origins"] = json!({
        "model": { "name": { "type": "user", "file": "/tmp/config.toml" } },
        "model_provider": { "name": { "type": "user", "file": "/tmp/config.toml" } }
    });
    verify_native_effective_config(&builtin_default, ep, "gpt-5", true, false).unwrap();

    // Built-in default WITHOUT `origins` object must fail closed.
    let mut missing_origins = valid.clone();
    missing_origins["config"]["chatgpt_base_url"] = json!("https://chatgpt.com/backend-api/");
    assert_eq!(
        verify_native_effective_config(&missing_origins, ep, "gpt-5", true, false).unwrap_err(),
        RuntimeError::SystemConfigUnverified
    );

    // Built-in default explicitly overridden in a config layer (present in `origins`) must fail closed.
    let mut overridden_default = builtin_default.clone();
    overridden_default["origins"]["chatgpt_base_url"] =
        json!({ "name": { "type": "user", "file": "/etc/codex/config.toml" } });
    assert_eq!(
        verify_native_effective_config(&overridden_default, ep, "gpt-5", true, false).unwrap_err(),
        RuntimeError::SystemConfigUnverified
    );

    // Non-default custom URL must fail closed even when absent from `origins`.
    let mut evil_url = builtin_default.clone();
    evil_url["config"]["chatgpt_base_url"] = json!("https://evil.example/backend-api/");
    assert_eq!(
        verify_native_effective_config(&evil_url, ep, "gpt-5", true, false).unwrap_err(),
        RuntimeError::SystemConfigUnverified
    );

    // Synonym collision on chatgpt_base_url / chatgptBaseUrl must fail closed.
    let mut synonym_clash = builtin_default.clone();
    synonym_clash["config"]["chatgptBaseUrl"] = json!("https://chatgpt.com/backend-api/");
    assert_eq!(
        verify_native_effective_config(&synonym_clash, ep, "gpt-5", true, false).unwrap_err(),
        RuntimeError::SystemConfigUnverified
    );
}

#[test]
fn maps_and_verifies_all_four_permission_tiers_and_rejects_explicit_nulls() {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("app");
    std::fs::create_dir_all(&proj).unwrap();
    let proj_c = std::fs::canonicalize(&proj).unwrap();
    let cwd = proj_c.to_string_lossy().into_owned();
    let roots = vec![proj_c];

    // [B4] 四档完整覆盖 thread 参数、turn 策略、正向响应核验与错配拒绝。
    let ws_sandbox = json!({
        "type": "workspaceWrite",
        "writableRoots": [cwd],
        "networkAccess": false,
        "excludeSlashTmp": true,
        "excludeTmpdirEnvVar": true
    });
    let full_sandbox = json!({"type": "dangerFullAccess"});

    let cases = [
        (
            CodexPermissionMode::ReadOnly,
            LaunchIsolationMode::ReadOnlySeatbelt,
            LaunchIsolationMode::NativeDirect,
            ("danger-full-access", "on-request"),
            json!({"type": "externalSandbox", "networkAccess": "restricted"}),
            full_sandbox.clone(),
            ws_sandbox.clone(),
            "never",
        ),
        (
            CodexPermissionMode::AskWorkspace,
            LaunchIsolationMode::NativeDirect,
            LaunchIsolationMode::ReadOnlySeatbelt,
            ("workspace-write", "on-request"),
            ws_sandbox.clone(),
            ws_sandbox.clone(),
            full_sandbox.clone(),
            "never",
        ),
        (
            CodexPermissionMode::AutoWorkspace,
            LaunchIsolationMode::NativeDirect,
            LaunchIsolationMode::ReadOnlySeatbelt,
            ("workspace-write", "never"),
            ws_sandbox.clone(),
            ws_sandbox.clone(),
            full_sandbox.clone(),
            "on-request",
        ),
        (
            CodexPermissionMode::FullAccess,
            LaunchIsolationMode::NativeDirect,
            LaunchIsolationMode::ReadOnlySeatbelt,
            ("danger-full-access", "never"),
            full_sandbox.clone(),
            full_sandbox.clone(),
            ws_sandbox.clone(),
            "on-request",
        ),
    ];

    for (mode, ok_iso, bad_iso, exp_thread, exp_turn, ok_sb, bad_sb, bad_ap) in cases {
        assert_eq!(
            native_thread_options(mode, bad_iso).unwrap_err(),
            RuntimeError::PermissionDenied
        );
        assert_eq!(native_thread_options(mode, ok_iso).unwrap(), exp_thread);
        let turn_roots = if mode == CodexPermissionMode::ReadOnly {
            &[][..]
        } else {
            &roots[..]
        };
        let (turn_pol, turn_ap) = native_turn_sandbox_policy(mode, ok_iso, turn_roots).unwrap();
        assert_eq!(turn_pol, exp_turn);
        assert_eq!(turn_ap, exp_thread.1);

        let good = json!({
            "modelProvider": PROD_PROVIDER_ID,
            "model": "gpt-5",
            "cwd": cwd,
            "approvalPolicy": exp_thread.1,
            "approvalsReviewer": "user",
            "sandbox": ok_sb
        });
        verify_thread_sandbox_response(&good, &cwd, "gpt-5", mode, ok_iso, turn_roots).unwrap();

        // 错误沙箱类型拒绝。
        let mut wrong_sb = good.clone();
        wrong_sb["sandbox"] = bad_sb;
        assert_eq!(
            verify_thread_sandbox_response(&wrong_sb, &cwd, "gpt-5", mode, ok_iso, turn_roots)
                .unwrap_err(),
            RuntimeError::SystemConfigUnverified
        );
        // 错误审批策略拒绝。
        let mut wrong_ap = good.clone();
        wrong_ap["approvalPolicy"] = json!(bad_ap);
        assert_eq!(
            verify_thread_sandbox_response(&wrong_ap, &cwd, "gpt-5", mode, ok_iso, turn_roots)
                .unwrap_err(),
            RuntimeError::SystemConfigUnverified
        );
    }

    // [B3] 缺省 approvalsReviewer / writableRoots 放行，显式 null 必须拒绝。
    let omitted = json!({
        "modelProvider": PROD_PROVIDER_ID,
        "model": "gpt-5",
        "cwd": cwd,
        "approvalPolicy": "on-request",
        "sandbox": {
            "type": "workspaceWrite",
            "networkAccess": false,
            "excludeSlashTmp": true,
            "excludeTmpdirEnvVar": true
        }
    });
    verify_thread_sandbox_response(
        &omitted,
        &cwd,
        "gpt-5",
        CodexPermissionMode::AskWorkspace,
        LaunchIsolationMode::NativeDirect,
        &roots,
    )
    .unwrap();

    for mut bad in [
        {
            let mut v = omitted.clone();
            v["approvalsReviewer"] = Value::Null;
            v
        },
        {
            let mut v = omitted.clone();
            v["sandbox"]["writableRoots"] = Value::Null;
            v
        },
        {
            let mut v = omitted.clone();
            v["sandbox"]["excludeSlashTmp"] = json!(false);
            v
        },
        {
            let mut v = omitted.clone();
            v["sandbox"]["excludeTmpdirEnvVar"] = json!(false);
            v
        },
        {
            let mut v = omitted.clone();
            v["sandbox"]["writableRoots"] = json!([cwd, "/tmp"]);
            v
        },
    ] {
        let _ = &mut bad;
        assert_eq!(
            verify_thread_sandbox_response(
                &bad,
                &cwd,
                "gpt-5",
                CodexPermissionMode::AskWorkspace,
                LaunchIsolationMode::NativeDirect,
                &roots,
            )
            .unwrap_err(),
            RuntimeError::SystemConfigUnverified
        );
    }
}

#[test]
fn enforces_read_only_host_tools_remote_arg_blocking_and_independent_legacy_hash() {
    for allowed in CODEX_NATIVE_READ_ONLY_HOST_TOOLS {
        assert!(is_read_only_host_tool_allowed(allowed));
    }
    for denied in [
        "task_list",
        "run_shell",
        "terminal_write",
        "agent_manage",
        "schedule_manage",
        "task_queue",
        "git_remote",
    ] {
        assert!(!is_read_only_host_tool_allowed(denied));
    }
    assert!(is_native_dynamic_tool_exposed("list_dir"));
    assert!(!is_native_dynamic_tool_exposed("run_shell"));
    assert!(!is_native_dynamic_tool_exposed("git_remote"));

    assert!(!arguments_target_remote(
        &json!({"tab_id": "tab-1", "remote": false, "device_id": null})
    ));
    assert!(!arguments_target_remote(
        &json!({"path": "/workspace/remote/dir"})
    ));
    for remote_args in [
        json!({"device_id": "peer-1"}),
        json!({"peerId": "peer-1"}),
        json!({"target_device": "mac-2"}),
        json!({"remote": true}),
        json!({"nested": [{"targetDevice": "mac-2"}]}),
    ] {
        assert!(arguments_target_remote(&remote_args));
    }

    // [B5] 使用真实 ToolRegistry + 独立基准 SHA-256（对照 codex_host.rs:8364 历史算法）校验元组顺序与字节等价。
    let mut reg_post_upgrade = ToolRegistry::new();
    for name in ["terminal_read", "probe_env", "list_dir", "git_remote"] {
        reg_post_upgrade.register(Arc::new(StubTool(name)));
    }
    let (native_hash, legacy_hash) = native_and_legacy_tool_profile_hashes(&reg_post_upgrade);

    let expected_legacy = format!(
        "{:x}",
        Sha256::digest(b"list_dir\0probe_env\0run_shell\0terminal_read\0")
    );
    let expected_native = format!(
        "{:x}",
        Sha256::digest(b"list_dir\0probe_env\0terminal_read\0")
    );
    assert_eq!(native_hash, expected_native);
    assert_eq!(legacy_hash, expected_legacy);
    assert_ne!(native_hash, legacy_hash);

    // 即使 ToolRegistry 中仍注册了 run_shell，native_hash 仍排除 run_shell/git_remote，legacy_hash 保持一致。
    reg_post_upgrade.register(Arc::new(StubTool("run_shell")));
    let (native_with_shell, legacy_with_shell) =
        native_and_legacy_tool_profile_hashes(&reg_post_upgrade);
    assert_eq!(native_with_shell, expected_native);
    assert_eq!(legacy_with_shell, expected_legacy);
}

#[test]
fn strip_remote_report_rows_drops_composite_and_malformed_remote_pane_ids() {
    for remote_arg in [
        json!({"tab_id": "remote:dev-b:tab-1"}),
        json!({"paneId": " REMOTE:dev-b:tab-1 "}),
        json!({"watch_pane_id": "remote:"}),
        json!({"tab_id": "remote"}),
    ] {
        assert!(arguments_target_remote(&remote_arg), "arg: {remote_arg}");
    }

    let payload = "[host] Report\n[\
        {\"tab_id\":\"pane-local\",\"cwd\":\"/local/repo\",\"excerpt\":\"local work\"},\
        {\"tab_id\":\"remote:dev-b:tab-1\",\"cwd\":\"/remote-secret\",\"excerpt\":\"remote secret\"},\
        {\"tab_id\":\"remote:\",\"cwd\":\"/bad1\",\"excerpt\":\"bad1\"},\
        {\"tab_id\":\"remote:onlydev\",\"cwd\":\"/bad2\",\"excerpt\":\"bad2\"},\
        {\"tab_id\":\" REMOTE:dev:tab \",\"cwd\":\"/bad3\",\"excerpt\":\"bad3\"},\
        {\"tab_id\":123,\"cwd\":\"/bad4\",\"excerpt\":\"bad4\"},\
        {\"tab_id\":null,\"cwd\":\"/bad5\",\"excerpt\":\"bad5\"},\
        {\"tab_id\":\"\",\"cwd\":\"/bad6\",\"excerpt\":\"bad6\"},\
        {\"pane_id\":\"dev-x:tab-y\",\"cwd\":\"/bad7\",\"excerpt\":\"bad7\"}\
    ]";
    let out = strip_remote_report_rows(payload.to_owned(), true);
    assert!(out.contains("pane-local"), "{out}");
    assert!(out.contains("/local/repo"), "{out}");
    assert!(out.contains("local work"), "{out}");
    for leak in [
        "remote:dev-b:tab-1",
        "/remote-secret",
        "remote secret",
        "/bad1",
        "/bad2",
        "/bad3",
        "/bad4",
        "/bad5",
        "/bad6",
        "/bad7",
        "dev-x:tab-y",
    ] {
        assert!(!out.contains(leak), "leaked {leak} in {out}");
    }
}
