// crates/kaya-core/src/llm/tools/mod.rs
pub mod agent_config;
pub mod agent_config_analyze;
pub mod agent_config_optimize;
pub mod agent_manage;
pub mod agent_report;
pub mod agent_state;
pub mod desktop_shell;
pub(crate) mod desktop_shell_sbpl;
pub mod list_dir;
pub mod probe_env;
pub mod run_shell;
pub mod schedule_manage;
pub mod task_list;
pub mod task_queue;
pub mod tavily;
pub mod terminal_read;
pub mod terminal_write;

use crate::llm::scrub::{scrub_text, ScrubLevel, ScrubResult};
use crate::llm::tool_registry::{DeniedStage, ToolError};
use crate::remote::is_bidi_or_zero_width;
use crate::remote::peer_agent_access::{resolve_agent_target, RemoteAgentBridge, TargetResolution};
use crate::remote::peer_protocol::{
    is_valid_peer_id, PeerAccessMode, PeerErrorCode, PEER_DEVICE_NAME_MAX_CHARS,
};

tokio::task_local! { static REMOTE_BRIDGE_BLOCKED: bool; }
tokio::task_local! { static READ_ONLY_MUTATIONS_BLOCKED: bool; }
type Rb<'a> = Option<&'a dyn RemoteAgentBridge>;
pub(crate) fn effective_remote_bridge(b: Rb<'_>) -> Rb<'_> {
    b.filter(|_| !REMOTE_BRIDGE_BLOCKED.try_with(|v| *v).unwrap_or(false))
}
pub(crate) async fn scope_block_remote_bridge<F: core::future::Future>(b: bool, f: F) -> F::Output {
    REMOTE_BRIDGE_BLOCKED.scope(b, f).await
}
pub(crate) fn is_read_only_mutations_blocked() -> bool {
    READ_ONLY_MUTATIONS_BLOCKED
        .try_with(|v| *v)
        .unwrap_or(false)
}
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn scope_read_only_mutations<F: core::future::Future>(
    enforced: bool,
    f: F,
) -> F::Output {
    READ_ONLY_MUTATIONS_BLOCKED.scope(enforced, f).await
}
pub(crate) fn read_only_mutation_denied(
    tool: &str,
    action: &str,
    locale: crate::llm::locale::Locale,
) -> ToolError {
    ToolError::Denied {
        stage: DeniedStage::Policy,
        reason: if locale.is_zh() {
            format!(
                "只读模式禁止执行 {tool} 变更动作 '{action}'；请切换至工作区或完全权限模式后再试"
            )
        } else {
            format!(
                "read-only mode denies {tool} mutation action '{action}'; switch to workspace or full-access mode to proceed"
            )
        },
    }
}
#[derive(Debug)]
pub(crate) enum ResolvedToolTarget {
    Local,
    Remote(Box<crate::remote::peer_agent_access::RemoteAgentEntry>),
}

/// 校验可选 `device_id` 参数:允许缺省;若传入则必须满足 peer id 语法约束。
pub(crate) fn validate_optional_device_id(
    device_id: Option<&str>,
) -> Result<Option<String>, ToolError> {
    match device_id {
        None => Ok(None),
        Some(raw) if is_valid_peer_id(raw) => Ok(Some(raw.to_string())),
        Some(raw) => Err(ToolError::InvalidArgs(format!(
            "invalid device_id {raw:?} (must match ^[A-Za-z0-9_-]{{1,64}}$)"
        ))),
    }
}

/// 将单次 `resolve_agent_target` 的结果映射为本地/远程目标或结构化错误（绝不重复解析）。
pub(crate) fn map_target_resolution(
    tab_id: &str,
    resolution: TargetResolution,
    zh: bool,
    strict_scrub: bool,
    local_level: ScrubLevel,
) -> Result<ResolvedToolTarget, ToolError> {
    let safe_tab_id = scrub_remote_single_line(tab_id, strict_scrub, local_level);
    match resolution {
        TargetResolution::Local { pane_id: _ } => Ok(ResolvedToolTarget::Local),
        TargetResolution::Remote(entry) => {
            if entry.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID {
                return Err(ToolError::TargetNotFound(if zh {
                    format!("未知或不可访问的 tab_id {safe_tab_id:?}")
                } else {
                    format!("unknown or inaccessible tab_id {safe_tab_id:?}")
                }));
            }
            Ok(ResolvedToolTarget::Remote(entry))
        }
        TargetResolution::Ambiguous { candidates } => {
            let list = candidates
                .iter()
                .map(|(dev_id, dev_name)| {
                    let safe_dev_id = if crate::remote::peer_protocol::is_valid_peer_id(dev_id) {
                        dev_id.clone()
                    } else {
                        scrub_remote_single_line(dev_id, strict_scrub, local_level)
                    };
                    let safe_dev_name =
                        clean_remote_device_name(dev_name, &safe_dev_id, strict_scrub, local_level);
                    format!("{safe_dev_name} (device_id={safe_dev_id})")
                })
                .collect::<Vec<_>>()
                .join(", ");
            Err(ToolError::InvalidArgs(if zh {
                format!(
                    "tab_id {safe_tab_id:?} 在多台设备上同时存在({list});请传 device_id 参数消歧"
                )
            } else {
                format!(
                    "ambiguous tab_id {safe_tab_id:?} across devices ({list}); pass device_id to disambiguate"
                )
            }))
        }
        TargetResolution::DeviceOffline { device_id } => {
            let safe_dev_id = if crate::remote::peer_protocol::is_valid_peer_id(&device_id) {
                device_id
            } else {
                scrub_remote_single_line(&device_id, strict_scrub, local_level)
            };
            Err(ToolError::TargetNotFound(if zh {
                format!("目标设备 {safe_dev_id:?} 当前离线或不可达")
            } else {
                format!("target device {safe_dev_id:?} is offline or unreachable")
            }))
        }
        TargetResolution::StaleInstance => Err(ToolError::TargetNotFound(if zh {
            format!("远程目标 tab_id {safe_tab_id:?} 实例已退出或换代;请先用 agent_state / terminal_read 刷新")
        } else {
            format!("remote target tab_id {safe_tab_id:?} instance exited or restarted; refresh with agent_state / terminal_read")
        })),
        TargetResolution::NotFound => Err(ToolError::TargetNotFound(format!(
            "unknown tab_id {safe_tab_id:?}; use terminal_read without tab_id to list visible tabs"
        ))),
    }
}

/// 统一把 `resolve_agent_target` 结果路由为本地/远程目标或结构化错误。
pub(crate) fn resolve_target_or_err(
    tab_id: &str,
    device_id: Option<&str>,
    has_local: bool,
    remote: Option<&dyn RemoteAgentBridge>,
    zh: bool,
    strict_scrub: bool,
    local_level: ScrubLevel,
) -> Result<ResolvedToolTarget, ToolError> {
    let remote = effective_remote_bridge(remote);
    let resolution = resolve_agent_target(tab_id, device_id, has_local, remote);
    map_target_resolution(tab_id, resolution, zh, strict_scrub, local_level)
}

/// 将远程 `PeerErrorCode` 映射为统一 `ToolError`。
pub(crate) fn map_peer_error(code: PeerErrorCode, target: &str, zh: bool) -> ToolError {
    match code {
        PeerErrorCode::AccessDenied => ToolError::Denied {
            stage: DeniedStage::Safety,
            reason: if zh {
                format!("[safety:remote_access] 目标 {target} 当前访问级别不允许该操作")
            } else {
                format!("[safety:remote_access] remote target {target} access mode denies this operation")
            },
        },
        PeerErrorCode::OutOfScope => ToolError::Denied {
            stage: DeniedStage::Safety,
            reason: if zh {
                format!("[safety:remote_scope] 目标 {target} 不在远程授权作用域内")
            } else {
                format!("[safety:remote_scope] remote target {target} is out of scope")
            },
        },
        PeerErrorCode::StaleInstance => ToolError::TargetNotFound(if zh {
            format!("远程目标 {target} 实例已退出或换代;请先用 agent_state / terminal_read 刷新")
        } else {
            format!("remote target {target} instance exited or restarted; refresh with agent_state / terminal_read")
        }),
        PeerErrorCode::Busy => ToolError::Execution(if zh {
            format!("远程目标 {target} 正忙或有未落定授权,请稍后重试")
        } else {
            format!("remote target {target} is busy or has a pending request; retry later")
        }),
        PeerErrorCode::BadRequest => ToolError::InvalidArgs(if zh {
            format!("远程请求参数非法: {target}")
        } else {
            format!("invalid remote request for {target}")
        }),
        PeerErrorCode::Ambiguous => ToolError::Execution(if zh {
            format!("远程写入结果未知(输入可能已送达 {target}),禁止盲目重试;请先用 terminal_read / agent_state 核对远端实际状态")
        } else {
            format!("remote write outcome is ambiguous (input may already have been delivered to {target}); do NOT blindly retry — inspect with terminal_read / agent_state first")
        }),
        PeerErrorCode::Internal => ToolError::Execution(if zh {
            format!("远程节点执行失败: {target}")
        } else {
            format!("remote node execution failed for {target}")
        }),
    }
}

/// 远程返回文本 A 端二次脱敏:先剥离零宽/bidi/非空白控制符（保留换行以保持行锚定规则有效），
/// 当工具 `strict_scrub=true` 时强制 `Strict`, 否则至少按当前 `scrub_level` 再次脱敏。
pub(crate) fn scrub_remote_text(
    raw: &str,
    strict_scrub: bool,
    local_level: ScrubLevel,
) -> ScrubResult {
    let effective = if strict_scrub {
        ScrubLevel::Strict
    } else {
        local_level
    };
    let deobfuscated = strip_obfuscation_preserving_whitespace(raw);
    scrub_text(&deobfuscated, effective)
}

/// 剥离零宽 / bidi 欺骗字符与非空白控制字符，但保留换行与空白，
/// 确保行锚定正则（如 `ENV_VAR_SECRET_RE` `(?im)^`）在折行前仍可准确命中。
fn strip_obfuscation_preserving_whitespace(raw: &str) -> String {
    raw.chars()
        .filter(|&c| !is_bidi_or_zero_width(c) && (c.is_whitespace() || !c.is_control()))
        .collect()
}

/// 将远程短字段清洗为单行文本：移除控制字符与 bidi/零宽欺骗字符，并将空白折叠为单个空格。
pub(crate) fn clean_remote_single_line(raw: &str) -> String {
    strip_obfuscation_preserving_whitespace(raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// 远程单行字段的双阶段脱敏清洗：
/// 1. 保留空白/换行并剥离零宽/bidi/非空白控制符（使行锚定 `ENV_VAR_SECRET_RE` 生效）；
/// 2. 折行前脱敏；
/// 3. 折叠为单行；
/// 4. 折行后再次脱敏（兜底折行拼接现形的 secret）；
/// 5. 最终单行规范化。
pub(crate) fn scrub_remote_single_line(
    raw: &str,
    strict_scrub: bool,
    local_level: ScrubLevel,
) -> String {
    let pre = scrub_remote_text(raw, strict_scrub, local_level).text;
    let folded = clean_remote_single_line(&pre);
    let post = scrub_remote_text(&folded, strict_scrub, local_level).text;
    clean_remote_single_line(&post)
}

/// 清洗远程设备名称：先剥离零宽/bidi/控制符并按双阶段单行脱敏（保留换行以触发行锚定
/// secret 规则、并避免先截断 128 字符把末尾 secret 切碎绕过正则），再按 128 字符上限与
/// `device_id` 兜底规范化。
pub(crate) fn clean_remote_device_name(
    raw: &str,
    fallback_device_id: &str,
    strict_scrub: bool,
    local_level: ScrubLevel,
) -> String {
    let folded = clean_remote_single_line(raw);
    if folded.is_empty() || folded == fallback_device_id {
        return fallback_device_id.to_string();
    }
    let cleaned = scrub_remote_single_line(raw, strict_scrub, local_level);
    if cleaned.is_empty() {
        return fallback_device_id.to_string();
    }
    let bounded: String = cleaned.chars().take(PEER_DEVICE_NAME_MAX_CHARS).collect();
    bounded.trim_end().to_owned()
}

pub(crate) fn peer_access_mode_str(mode: PeerAccessMode) -> &'static str {
    match mode {
        PeerAccessMode::Off => "off",
        PeerAccessMode::Observe => "observe",
        PeerAccessMode::Control => "control",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_remote_single_line_strips_bidi_control_and_folds_newlines() {
        assert_eq!(
            clean_remote_single_line("  /tmp/a\nb\r\nc\t\u{202E}d\x07\u{061C}\u{200B}e  "),
            "/tmp/a b c de"
        );
        assert_eq!(clean_remote_single_line("\u{2028}\u{200B}\n\r\t"), "");
    }

    #[test]
    fn clean_remote_device_name_sanitizes_and_falls_back_to_device_id() {
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        assert_eq!(
            clean_remote_device_name(
                "Mac\u{202E}\n\x07 Studio",
                dev_id,
                true,
                ScrubLevel::Minimal
            ),
            "Mac Studio"
        );
        assert_eq!(
            clean_remote_device_name("\u{061C}", dev_id, true, ScrubLevel::Minimal),
            dev_id
        );
    }

    #[test]
    fn clean_remote_device_name_scrubs_before_128_char_truncation() {
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let secret = "sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let email = "alice@example.com";

        let baseline_secret = crate::llm::scrub::scrub_text(secret, ScrubLevel::Strict);
        assert!(baseline_secret.had_redactions);
        assert!(baseline_secret.text.contains("[REDACTED:anthropic-key]"));
        let baseline_email_min = crate::llm::scrub::scrub_text(email, ScrubLevel::Minimal);
        assert!(!baseline_email_min.had_redactions);
        let baseline_email_strict = crate::llm::scrub::scrub_text(email, ScrubLevel::Strict);
        assert!(baseline_email_strict.text.contains("[REDACTED:email]"));

        // secret 从第 90 字符开始，若先截断 128 字符会被切碎绕过匹配
        let long_with_secret = format!("{} {secret}", "d".repeat(90));
        let cleaned =
            clean_remote_device_name(&long_with_secret, dev_id, true, ScrubLevel::Minimal);
        assert!(
            !cleaned.contains("sk-ant-api03"),
            "截断前必须先完成 secret 脱敏: {cleaned}"
        );
        assert!(cleaned.contains("[REDACTED:anthropic-key]"));

        let email_min =
            clean_remote_device_name(&format!("Node {email}"), dev_id, false, ScrubLevel::Minimal);
        assert!(email_min.contains(email));
        let email_strict =
            clean_remote_device_name(&format!("Node {email}"), dev_id, true, ScrubLevel::Minimal);
        assert!(!email_strict.contains(email));
        assert!(email_strict.contains("[REDACTED:email]"));
    }

    struct StubAmbiguousBridge {
        entries: Vec<crate::remote::peer_agent_access::RemoteAgentEntry>,
    }

    #[async_trait::async_trait]
    impl RemoteAgentBridge for StubAmbiguousBridge {
        fn self_device_id(&self) -> Option<String> {
            None
        }

        fn list_agents(
            &self,
            device_id: Option<&str>,
        ) -> Vec<crate::remote::peer_agent_access::RemoteAgentEntry> {
            self.entries
                .iter()
                .filter(|e| device_id.is_none_or(|d| e.device_id == d))
                .cloned()
                .collect()
        }

        fn resolve_remote(
            &self,
            pane_id: &str,
            device_id: Option<&str>,
        ) -> crate::remote::peer_agent_access::TargetResolution {
            let matched: Vec<_> = self
                .entries
                .iter()
                .filter(|e| e.pane_id == pane_id && device_id.is_none_or(|d| e.device_id == d))
                .cloned()
                .collect();
            match matched.len() {
                0 => crate::remote::peer_agent_access::TargetResolution::NotFound,
                1 => crate::remote::peer_agent_access::TargetResolution::Remote(Box::new(
                    matched.into_iter().next().unwrap(),
                )),
                _ => crate::remote::peer_agent_access::TargetResolution::Ambiguous {
                    candidates: matched
                        .into_iter()
                        .map(|e| (e.device_id, e.device_name))
                        .collect(),
                },
            }
        }

        async fn read_screen(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<crate::remote::peer_agent_access::RemoteReadOutput, PeerErrorCode> {
            unreachable!()
        }

        async fn read_report(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _tail_kb: Option<u64>,
            _strict_scrub: bool,
        ) -> Result<crate::remote::peer_agent_access::RemoteReadOutput, PeerErrorCode> {
            unreachable!()
        }

        async fn write_input(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _input: crate::remote::peer_agent_access::RemoteWriteInput,
        ) -> Result<crate::remote::peer_agent_access::RemoteWriteOutcome, PeerErrorCode> {
            unreachable!()
        }

        async fn answer_menu(
            &self,
            _target: &crate::remote::peer_agent_access::RemoteAgentEntry,
            _key: String,
            _waiting_token: String,
        ) -> Result<(), PeerErrorCode> {
            unreachable!()
        }

        async fn send_grant_decision(
            &self,
            _device_id: &str,
            _grant_id: &str,
            _pane_id: &str,
            _agent_id: &str,
            _generation: &str,
            _approved: bool,
        ) -> Result<(), String> {
            unreachable!()
        }
    }

    fn stub_remote_entry(
        device_id: &str,
        device_name: &str,
        pane_id: &str,
    ) -> crate::remote::peer_agent_access::RemoteAgentEntry {
        crate::remote::peer_agent_access::RemoteAgentEntry {
            device_id: device_id.into(),
            device_name: device_name.into(),
            pane_id: pane_id.into(),
            agent_id: "claude-code".into(),
            generation: "gen-1".into(),
            state: crate::agents::state_registry::AgentRunState::Busy,
            access_mode: PeerAccessMode::Control,
            excerpt: "working".into(),
            cwd: Some("/srv/app".into()),
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: Some(1),
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn resolve_target_or_err_scrubs_ambiguous_remote_names_and_preserves_ulids() {
        let dev_a = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let dev_b = "01ARZ3NDEKTSV4RRFFQ69G5FAC";
        let secret = "sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let email = "alice@example.com";

        let baseline =
            crate::llm::scrub::scrub_text(&format!("{secret} {email}"), ScrubLevel::Strict);
        assert!(baseline.text.contains("[REDACTED:anthropic-key]"));
        assert!(baseline.text.contains("[REDACTED:email]"));

        let strict_secret_tab = format!("pane-sk-ant-{}", "a".repeat(32));
        let bridge = StubAmbiguousBridge {
            entries: vec![
                stub_remote_entry(dev_a, &format!("Studio {secret}"), "pane-1"),
                stub_remote_entry(dev_b, &format!("Laptop {email}"), "pane-1"),
                stub_remote_entry(dev_a, &format!("Studio {secret}"), &strict_secret_tab),
                stub_remote_entry(dev_b, &format!("Laptop {email}"), &strict_secret_tab),
            ],
        };

        // 对照：非 strict + Minimal 时命中 Ambiguous 消歧分支，邮箱保留，Tier-0 key 脱敏
        let non_strict_err = resolve_target_or_err(
            "pane-1",
            None,
            false,
            Some(&bridge),
            false,
            false,
            ScrubLevel::Minimal,
        )
        .unwrap_err()
        .to_string();
        assert!(
            non_strict_err.contains("ambiguous tab_id"),
            "{non_strict_err}"
        );
        assert!(!non_strict_err.contains(secret), "{non_strict_err}");
        assert!(non_strict_err.contains(email), "{non_strict_err}");
        assert!(non_strict_err.contains(dev_a), "{non_strict_err}");
        assert!(non_strict_err.contains(dev_b), "{non_strict_err}");

        // Strict（strict_scrub = true，即使 local_level = Minimal）时秘钥、邮箱与敏感 tab_id 均脱敏，有效 ULID 保持原样以便消歧
        let strict_err = resolve_target_or_err(
            &strict_secret_tab,
            None,
            false,
            Some(&bridge),
            true,
            true,
            ScrubLevel::Minimal,
        )
        .unwrap_err()
        .to_string();
        assert!(strict_err.contains("在多台设备上同时存在"), "{strict_err}");
        assert!(!strict_err.contains(secret), "{strict_err}");
        assert!(!strict_err.contains(&strict_secret_tab), "{strict_err}");
        assert!(!strict_err.contains("sk-ant-"), "{strict_err}");
        assert!(!strict_err.contains(email), "{strict_err}");
        assert!(
            strict_err.contains("[REDACTED:anthropic-key]"),
            "{strict_err}"
        );
        assert!(strict_err.contains("[REDACTED:email]"), "{strict_err}");
        assert!(
            strict_err.contains(&format!("device_id={dev_a}")),
            "{strict_err}"
        );
        assert!(
            strict_err.contains(&format!("device_id={dev_b}")),
            "{strict_err}"
        );

        // NotFound 路径同样在 strict_scrub=true 时脱敏 tab_id 中的 PII
        let not_found_err = resolve_target_or_err(
            &format!("pane-{email}"),
            None,
            false,
            Some(&bridge),
            false,
            true,
            ScrubLevel::Minimal,
        )
        .unwrap_err()
        .to_string();
        assert!(!not_found_err.contains(email), "{not_found_err}");
        assert!(
            not_found_err.contains("[REDACTED:email]"),
            "{not_found_err}"
        );
    }

    #[test]
    fn scrub_remote_single_line_catches_obfuscated_and_multiline_env_secrets() {
        let gh_plain = "ghp_1234567890abcdef1234567890abcdef1234";
        let gh_obf = "ghp_\u{200B}1234567890abcdef1234567890abcdef1234";
        let email_obf = "alice\u{200B}@example.com";
        let ant_secret = "sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let env_pw = "env_secret_val_99";
        let multiline_env = format!("echo ok\nMY_SECRET={env_pw}\nANTHROPIC_KEY={ant_secret}");

        // 正向基线：未混淆样本在 Strict 下确实触发对应规则
        let base = scrub_text(
            &format!("{gh_plain} alice@example.com\nMY_SECRET={env_pw}\n{ant_secret}"),
            ScrubLevel::Strict,
        );
        assert!(!base.text.contains(gh_plain));
        assert!(base.text.contains("[REDACTED:email]"));
        assert!(!base.text.contains(env_pw));
        assert!(base.text.contains("[REDACTED:env-var-secret]"));
        assert!(base.text.contains("[REDACTED:anthropic-key]"));

        let out_gh = scrub_remote_single_line(gh_obf, true, ScrubLevel::Minimal);
        assert!(
            !out_gh.contains(gh_plain) && !out_gh.contains("ghp_"),
            "{out_gh}"
        );
        assert!(out_gh.contains("[REDACTED:"), "{out_gh}");

        let out_email = scrub_remote_single_line(email_obf, true, ScrubLevel::Minimal);
        assert!(!out_email.contains("alice@example.com"), "{out_email}");
        assert!(out_email.contains("[REDACTED:email]"), "{out_email}");

        let out_env = scrub_remote_single_line(&multiline_env, true, ScrubLevel::Minimal);
        assert!(
            !out_env.contains(env_pw),
            "行锚定 env secret 须在折行前被脱敏: {out_env}"
        );
        assert!(
            !out_env.contains(ant_secret) && !out_env.contains("sk-ant-api03"),
            "{out_env}"
        );
        assert!(out_env.contains("[REDACTED:env-var-secret]"), "{out_env}");
        assert!(out_env.contains("[REDACTED:anthropic-key]"), "{out_env}");
        assert!(!out_env.contains('\n'), "{out_env}");

        // clean_remote_device_name 经由 scrub_remote_single_line 同样拦截混淆 + 跨行 env secret
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let dev_name = clean_remote_device_name(
            &format!("Mac\nMY_SECRET={env_pw} {gh_obf} {email_obf}"),
            dev_id,
            true,
            ScrubLevel::Minimal,
        );
        assert!(!dev_name.contains(env_pw), "{dev_name}");
        assert!(
            !dev_name.contains(gh_plain) && !dev_name.contains("ghp_"),
            "{dev_name}"
        );
        assert!(!dev_name.contains("alice@example.com"), "{dev_name}");
        assert!(dev_name.contains("[REDACTED:"), "{dev_name}");
    }
}

#[cfg(test)]
#[path = "read_only_mutations_test.rs"]
mod read_only_mutations_tests;
