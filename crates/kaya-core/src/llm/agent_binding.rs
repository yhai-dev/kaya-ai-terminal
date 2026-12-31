//! /agents 绑定前缀组装(2026-09-15,远程访问 Phase 0-C 下沉)。
//!
//! 此前绑定前缀在桌面前端 `src/lib/llm.ts::runAgent` 拼好后随 user_text
//! 一起上 wire;远程访问(spec §7.2,docs/superpowers/specs/
//! 2026-09-15-remote-access-design.md)要求桌面 / IM / 远程三端共用一份
//! 组装逻辑,拒绝 SPA 复刻导致双份漂移 —— 故下沉到这里:wire 只传结构化
//! `agent_target`(ChatArgs 顶层可选字段),Rust 在 user_input scrub **之后**
//! 把前缀拼到最终文本。
//!
//! 模板文案的单一来源是 `public/locales/{zh-CN,en}/chat.json`
//! (`commands.targetBoundPrefix` / `commands.targetBoundState` /
//! `codingMode.state*`),由 kaya-core/build.rs 构建期内嵌(下方 include),
//! 与前端 i18n 运行时读的是同一份 JSON —— 两侧输出由 golden 镜像测试
//! (本文件单测 ↔ `src/lib/__tests__/agentBindingPrefix.test.ts`)逐字节
//! 锁定(镜像先例:`crates/kaya-core/tests/id_cn_entropy_mirror.rs`)。

use serde::Deserialize;

use crate::llm::locale::Locale;

// 构建期生成的模板常量(TARGET_BOUND_PREFIX_{ZH,EN} / TARGET_BOUND_STATE_{ZH,EN}
// / ACTIVITY_STATE_*_{ZH,EN}),来源见 build.rs::generate_agent_binding_strings。
include!(concat!(
    env!("OUT_DIR"),
    "/agent_binding_strings_generated.rs"
));

/// /agents 绑定的目标 agent 快照(wire:ChatArgs 顶层 `agent_target`,
/// snake_case;前端从 store.agentTarget 投影,见 `src/lib/llmClient.ts::
/// AgentTargetArg`)。字段与 store 侧 `AgentTargetBinding` 一一对应
/// (camelCase → snake_case):label 是 tab 标签快照(结构化实例 ID
/// `<display_name> #序号` 或过 guard 的卡片 item.label)。
#[derive(Debug, Clone, Deserialize)]
pub struct AgentTargetBinding {
    pub tab_id: String,
    pub agent_id: String,
    pub display_name: String,
    pub label: String,
    /// 最近状态锚点(2026-08-28 引入,随本次下沉迁入):watcher 报来的该 tab
    /// 最近一条事实状态。缺省 = 无记录,前缀不附状态句。
    #[serde(default)]
    pub recent_activity: Option<RecentActivity>,
    /// 跨机目标绑定可选字段(Contract D):仅绑定远程实例时携带;
    /// 缺省 = 本机实例,保持旧 wire 与 GOLDEN 前缀逐字节兼容。
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub device_name: Option<String>,
    #[serde(default)]
    pub generation: Option<String>,
}

/// watcher 最近状态(原 TS `agentActivity.ts::AgentActivity` 的 wire 投影)。
/// 分钟数由 Rust 按 `at_ms` 自算(与 TS 旧逻辑同公式:
/// `max(0, round((now - at) / 60000))`),前端只透传原始时间戳。
#[derive(Debug, Clone, Deserialize)]
pub struct RecentActivity {
    /// 事件 kind(waiting / idle / busy / agent_appeared / agent_exited);
    /// 未知 kind(如 resolved、未来新增)不附状态句,与 TS 旧逻辑一致。
    pub kind: String,
    /// 记录时间戳(Date.now() 毫秒)。
    pub at_ms: i64,
}

/// activity kind → 状态短标签(与 TS 旧 `ACTIVITY_STATE_KEY` 同口径;
/// 未知 kind 返回 None → 不附状态句)。
fn activity_state_label(kind: &str, locale: Locale) -> Option<&'static str> {
    let zh = locale.is_zh();
    Some(match kind {
        "waiting" => {
            if zh {
                ACTIVITY_STATE_WAITING_ZH
            } else {
                ACTIVITY_STATE_WAITING_EN
            }
        }
        "idle" => {
            if zh {
                ACTIVITY_STATE_IDLE_ZH
            } else {
                ACTIVITY_STATE_IDLE_EN
            }
        }
        "busy" => {
            if zh {
                ACTIVITY_STATE_BUSY_ZH
            } else {
                ACTIVITY_STATE_BUSY_EN
            }
        }
        "agent_appeared" => {
            if zh {
                ACTIVITY_STATE_APPEARED_ZH
            } else {
                ACTIVITY_STATE_APPEARED_EN
            }
        }
        "agent_exited" => {
            if zh {
                ACTIVITY_STATE_EXITED_ZH
            } else {
                ACTIVITY_STATE_EXITED_EN
            }
        }
        _ => return None,
    })
}

/// i18next `{{var}}` 插值的最小复刻:纯字符串替换(escapeValue=false,
/// 见 src/lib/i18n.ts),插值值不做任何转义/裁剪。
fn render_template(template: &str, pairs: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (name, value) in pairs {
        out = out.replace(&format!("{{{{{name}}}}}"), value);
    }
    out
}

/// 分钟取整:`max(0, round((now - at) / 60000))` —— 与 TS `Math.round`
/// 同语义(非负值 round-half-up;整数实现 `(d + 30000) / 60000` 等价,
/// 避开浮点)。未来时间戳(at > now)按 0 钳制,同 TS 的 Math.max(0, …)。
fn minutes_since(at_ms: i64, now_ms: i64) -> i64 {
    let d = (now_ms - at_ms).max(0);
    (d + 30_000) / 60_000
}

/// 生成绑定前缀(TS 旧 runAgent 前缀组装的逐字节复刻):
/// `targetBoundPrefix` 插值后,若 recent_activity 的 kind 可映射短标签,
/// 追加 `" " + targetBoundState 插值`。
fn sanitize_single_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        out.push(ch);
    }
    out
}

pub fn build_target_prefix(binding: &AgentTargetBinding, now_ms: i64, locale: Locale) -> String {
    let mut prefix = render_template(
        if locale.is_zh() {
            TARGET_BOUND_PREFIX_ZH
        } else {
            TARGET_BOUND_PREFIX_EN
        },
        &[
            ("agent", binding.display_name.as_str()),
            ("agentId", binding.agent_id.as_str()),
            ("label", binding.label.as_str()),
            ("tabId", binding.tab_id.as_str()),
        ],
    );
    if let Some(dev_id) = binding
        .device_id
        .as_deref()
        .map(sanitize_single_line)
        .filter(|s| crate::remote::peer_protocol::is_valid_peer_id(s))
    {
        let dev_name = binding
            .device_name
            .as_deref()
            .map(|s| {
                sanitize_single_line(&crate::llm::tools::clean_remote_device_name(
                    s,
                    &dev_id,
                    true,
                    crate::llm::scrub::ScrubLevel::Strict,
                ))
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| dev_id.clone());
        let remote_clause = if locale.is_zh() {
            format!(
                " 该实例位于远程设备「{dev_name}」(device_id: {dev_id})；调用 agent_state / terminal_read / agent_report / terminal_write 时必须携带该 device_id。"
            )
        } else {
            format!(
                " This instance runs on remote device \"{dev_name}\" (device_id: {dev_id}); pass this device_id when calling agent_state / terminal_read / agent_report / terminal_write."
            )
        };
        prefix.push_str(&remote_clause);
    }
    if let Some(activity) = &binding.recent_activity {
        if let Some(state) = activity_state_label(&activity.kind, locale) {
            let minutes = minutes_since(activity.at_ms, now_ms).to_string();
            let sentence = render_template(
                if locale.is_zh() {
                    TARGET_BOUND_STATE_ZH
                } else {
                    TARGET_BOUND_STATE_EN
                },
                &[("state", state), ("minutes", minutes.as_str())],
            );
            prefix.push(' ');
            prefix.push_str(&sentence);
        }
    }
    prefix
}

/// 绑定前缀的**固定起始标记**:模板首个占位符之前的文本。
///
/// 壳层注入的绑定前缀用它识别(`reply_language` 剥离机器前缀时用)。
/// 标记从构建期内嵌的模板派生 —— 文案改了标记跟着改,不在别处另抄一份。
pub fn target_prefix_marker(locale: Locale) -> &'static str {
    let template = if locale.is_zh() {
        TARGET_BOUND_PREFIX_ZH
    } else {
        TARGET_BOUND_PREFIX_EN
    };
    let end = template.find("{{").unwrap_or(template.len());
    &template[..end]
}

/// 换绑便签的**固定起始标记**:便签模板首个占位符之前的文本。
///
/// 换绑便签是壳层注入的第三个机器前缀(前两个是态势块与绑定前缀):
/// 前端 `src/lib/chatCommands.ts::bindAgentTarget` 在跨 tab 换绑时写一次
/// 性便签,`src/lib/llm.ts::runAgent` 把它 prepend 到出站 user_text。
/// 便签按 UI locale 渲染、不是用户写的,不得参与回答语言判定 ——
/// `reply_language` 用本标记把它从「用户正文」里剥掉。
///
/// 标记同样从构建期内嵌的模板派生(口径参照 `target_prefix_marker`):
/// 文案改了标记跟着改,不在别处另抄一份。
pub fn target_switched_note_marker(locale: Locale) -> &'static str {
    let template = if locale.is_zh() {
        TARGET_SWITCHED_NOTE_ZH
    } else {
        TARGET_SWITCHED_NOTE_EN
    };
    let end = template.find("{{").unwrap_or(template.len());
    &template[..end]
}

/// 把绑定前缀拼到 scrub 后的用户文本之前(`llm_chat` 调用点)。
/// agent_target 缺省(None)= 未绑定,文本原样返回。
///
/// 语义说明(相对下沉前的变化):此前前缀在 TS 拼好后随 user_text 一起过
/// Rust user_input scrub;此后前缀在 scrub **之后**拼接 —— 前缀是机器生成
/// 的可信内容(绑定快照均来自结构化数据或过 guard 的卡片 label),scrub
/// 对它只会误伤,且前缀不再占 32KiB 截断预算(旧版「前缀+便签+截断文本
/// 超限被 Rust 二次截断」的边角随之消失)。
pub fn apply_agent_target_prefix(
    safe_user_text: &str,
    target: Option<&AgentTargetBinding>,
    now_ms: i64,
    locale: Locale,
) -> String {
    match target {
        Some(binding) => format!(
            "{}\n\n{}",
            build_target_prefix(binding, now_ms, locale),
            safe_user_text
        ),
        None => safe_user_text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_758_000_000_000; // 固定基准时间戳,分钟数可预期

    fn binding() -> AgentTargetBinding {
        AgentTargetBinding {
            tab_id: "p1".into(),
            agent_id: "kimi-code".into(),
            display_name: "Kimi Code".into(),
            label: "kimi pane".into(),
            recent_activity: None,
            device_id: None,
            device_name: None,
            generation: None,
        }
    }

    fn with_activity(kind: &str, age_ms: i64) -> AgentTargetBinding {
        AgentTargetBinding {
            recent_activity: Some(RecentActivity {
                kind: kind.into(),
                at_ms: NOW - age_ms,
            }),
            ..binding()
        }
    }

    // ─── golden 镜像向量(与 src/lib/__tests__/agentBindingPrefix.test.ts
    //     同值常量,双侧逐字节锁定;改 locale JSON 文案时两侧一起改)─────

    const GOLDEN_ZH: &str = "[host 上下文] 本会话已绑定 coding agent Kimi Code(agent_id: kimi-code),在终端 tab「kimi pane」(tab_id: p1)。用户对它所在 tab 的意图(切模式/换模型/权限/执行它的命令)默认转译给该 agent:优先转译为它的原生斜杠命令/按键经 terminal_write 发送;命令参考见 ~/.kaya/docs/agents/kimi-code/INDEX.md。";
    const GOLDEN_EN: &str = "[host context] This session is bound to coding agent Kimi Code (agent_id: kimi-code) in terminal tab \"kimi pane\" (tab_id: p1). User intents about that tab (mode/model/permission changes, running its commands) are relayed to this agent by default: prefer translating them into the agent's native slash commands/keys via terminal_write; command reference: ~/.kaya/docs/agents/kimi-code/INDEX.md.";
    const GOLDEN_ZH_WAITING_5MIN: &str = "该 agent 最近状态:正在等待用户确认(5 分钟前)。";
    const GOLDEN_EN_WAITING_5MIN: &str =
        "Latest observed state of this agent: waiting for user confirmation (5 min ago).";

    #[test]
    fn prefix_zh_matches_golden() {
        assert_eq!(
            build_target_prefix(&binding(), NOW, Locale::ZhCn),
            GOLDEN_ZH
        );
    }

    #[test]
    fn prefix_en_matches_golden() {
        assert_eq!(build_target_prefix(&binding(), NOW, Locale::En), GOLDEN_EN);
    }

    #[test]
    fn prefix_with_recent_activity_appends_state_sentence() {
        let b = with_activity("waiting", 5 * 60_000);
        assert_eq!(
            build_target_prefix(&b, NOW, Locale::ZhCn),
            format!("{GOLDEN_ZH} {GOLDEN_ZH_WAITING_5MIN}")
        );
        assert_eq!(
            build_target_prefix(&b, NOW, Locale::En),
            format!("{GOLDEN_EN} {GOLDEN_EN_WAITING_5MIN}")
        );
    }

    #[test]
    fn all_activity_kinds_render_their_labels() {
        let cases: [(&str, &str, &str); 5] = [
            (
                "waiting",
                "正在等待用户确认",
                "waiting for user confirmation",
            ),
            (
                "idle",
                "已完成当前任务(画面空闲)",
                "finished its current task (screen idle)",
            ),
            (
                "busy",
                "画面活动(可能在处理中)",
                "screen active (possibly working)",
            ),
            ("agent_appeared", "刚启动", "just started"),
            ("agent_exited", "已退出", "exited"),
        ];
        for (kind, zh, en) in cases {
            let b = with_activity(kind, 60_000);
            assert!(
                build_target_prefix(&b, NOW, Locale::ZhCn).contains(zh),
                "zh label for {kind}"
            );
            assert!(
                build_target_prefix(&b, NOW, Locale::En).contains(en),
                "en label for {kind}"
            );
        }
    }

    #[test]
    fn unknown_activity_kind_appends_nothing() {
        // resolved / 未来新增 kind:与 TS 旧逻辑一致,不附状态句。
        let b = with_activity("resolved", 60_000);
        assert_eq!(build_target_prefix(&b, NOW, Locale::ZhCn), GOLDEN_ZH);
        let b = with_activity("some_future_kind", 60_000);
        assert_eq!(build_target_prefix(&b, NOW, Locale::En), GOLDEN_EN);
    }

    #[test]
    fn minutes_rounding_matches_ts_math_round() {
        // 89_999ms = 1.49998 分钟 → 1;90_000ms = 1.5 → round-half-up = 2;
        // 未来时间戳钳制到 0(与 TS Math.max(0, …) 一致)。
        assert_eq!(minutes_since(NOW - 89_999, NOW), 1);
        assert_eq!(minutes_since(NOW - 90_000, NOW), 2);
        assert_eq!(minutes_since(NOW + 60_000, NOW), 0);
        let b = with_activity("idle", 90_000);
        assert!(build_target_prefix(&b, NOW, Locale::ZhCn).contains("(2 分钟前)"));
    }

    #[test]
    fn special_chars_in_fields_pass_through_unescaped() {
        // i18next escapeValue=false:插值值原样进入文本,不做 HTML 转义。
        let b = AgentTargetBinding {
            label: "tab \"2\" <prod>".into(),
            display_name: "Kimi & Co".into(),
            ..binding()
        };
        let zh = build_target_prefix(&b, NOW, Locale::ZhCn);
        assert!(zh.contains("tab \"2\" <prod>"));
        assert!(zh.contains("Kimi & Co"));
    }

    /// 换绑便签标记(2026-11-11,#172 终审):中英 golden + 派生非空保护。
    ///
    /// 标记是「模板首个占位符之前的固定文本」—— 派生口径必须稳定,否则
    /// `reply_language` 剥不掉便签,换绑后的首条跨语言消息会把回答语言带偏。
    /// golden 值与 `src/lib/__tests__/agentBindingPrefix.test.ts` 同值
    /// (双侧同 PR 改);locale JSON 的文案改了,两侧一起改。
    #[test]
    fn switched_note_marker_matches_golden_and_is_derived() {
        const MARKER_ZH: &str = "[上下文提示] 用户已将目标 agent 从「";
        const MARKER_EN: &str = "[Context note] The user switched the target agent from \"";
        let zh = target_switched_note_marker(Locale::ZhCn);
        let en = target_switched_note_marker(Locale::En);
        assert_eq!(zh, MARKER_ZH);
        assert_eq!(en, MARKER_EN);
        // 派生非空保护:模板缺占位符时退回全文,也不能是空串
        // (空标记会让 `strip_injected_prefixes` 把任意正文当机器前缀剥掉)。
        assert!(!zh.is_empty());
        assert!(!en.is_empty());
        // 标记必须是模板前缀,且不得含占位符残留。
        assert!(TARGET_SWITCHED_NOTE_ZH.starts_with(zh));
        assert!(TARGET_SWITCHED_NOTE_EN.starts_with(en));
        assert!(!zh.contains("{{") && !en.contains("{{"));
    }

    #[test]
    fn apply_prefix_combines_with_blank_line_separator() {
        let text =
            apply_agent_target_prefix("把模式切成 auto", Some(&binding()), NOW, Locale::ZhCn);
        assert_eq!(text, format!("{GOLDEN_ZH}\n\n把模式切成 auto"));
        // 未绑定(None):文本原样,一个字段都不加。
        let plain = apply_agent_target_prefix("plain", None, NOW, Locale::ZhCn);
        assert_eq!(plain, "plain");
    }

    #[test]
    fn agent_target_binding_deserializes_snake_case_wire() {
        // wire 形状 tripwire:ChatArgs.agent_target 内层字段全 snake_case,
        // recent_activity 缺省 → None(老 client / 无锚点记录)。
        let json = r#"{
            "tab_id": "p1",
            "agent_id": "kimi-code",
            "display_name": "Kimi Code",
            "label": "kimi pane",
            "recent_activity": { "kind": "waiting", "at_ms": 1758000000000 }
        }"#;
        let parsed: AgentTargetBinding = serde_json::from_str(json).expect("snake_case wire");
        assert_eq!(parsed.tab_id, "p1");
        assert_eq!(parsed.agent_id, "kimi-code");
        assert_eq!(parsed.display_name, "Kimi Code");
        assert_eq!(parsed.label, "kimi pane");
        let act = parsed.recent_activity.expect("recent_activity present");
        assert_eq!(act.kind, "waiting");
        assert_eq!(act.at_ms, 1_758_000_000_000);

        let minimal = r#"{
            "tab_id": "p1",
            "agent_id": "kimi-code",
            "display_name": "Kimi Code",
            "label": "kimi pane"
        }"#;
        let parsed: AgentTargetBinding =
            serde_json::from_str(minimal).expect("recent_activity optional");
        assert!(parsed.recent_activity.is_none());

        // camelCase 内层字段必须拒绝(tabId 而非 tab_id → 缺 required 字段)。
        let camel = r#"{
            "tabId": "p1",
            "agentId": "kimi-code",
            "displayName": "Kimi Code",
            "label": "kimi pane"
        }"#;
        assert!(
            serde_json::from_str::<AgentTargetBinding>(camel).is_err(),
            "camelCase inner fields must NOT deserialize"
        );
    }

    #[test]
    fn remote_binding_marks_device_name_and_keeps_prefix_marker_strippable() {
        let json = r#"{
            "tab_id": "p2",
            "agent_id": "claude-code",
            "display_name": "Claude Code",
            "label": "claude pane",
            "device_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "device_name": "Workstation\nMac",
            "generation": "gen-3"
        }"#;
        let parsed: AgentTargetBinding =
            serde_json::from_str(json).expect("remote fields deserialize");
        assert_eq!(
            parsed.device_id.as_deref(),
            Some("01ARZ3NDEKTSV4RRFFQ69G5FAV")
        );
        assert_eq!(parsed.generation.as_deref(), Some("gen-3"));

        let zh = apply_agent_target_prefix("Please summarize", Some(&parsed), NOW, Locale::ZhCn);
        assert!(zh.starts_with(target_prefix_marker(Locale::ZhCn)));
        assert!(
            zh.contains("Workstation Mac"),
            "device_name 应压成单行且标出: {zh}"
        );
        assert!(zh.contains("01ARZ3NDEKTSV4RRFFQ69G5FAV"));
        assert!(!zh.contains("gen-3"), "generation 不应混入前缀正文");
        assert!(!zh.split("\n\n").next().unwrap().contains('\n'));
        assert_eq!(
            crate::llm::reply_language::detect_reply_language(&zh),
            Some(Locale::En),
            "远程绑定前缀必须能被 reply_language 完整剥离"
        );

        let en = build_target_prefix(&parsed, NOW, Locale::En);
        assert!(en.starts_with(target_prefix_marker(Locale::En)));
        assert!(en.contains("Workstation Mac"));
        assert!(en.contains("01ARZ3NDEKTSV4RRFFQ69G5FAV"));
    }

    #[test]
    fn remote_binding_strict_scrubs_device_name_secrets_and_rejects_invalid_device_id() {
        let dev_id = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let gh_plain = "ghp_1234567890abcdef1234567890abcdef1234";
        let gh_obf = "ghp_\u{200B}1234567890abcdef1234567890abcdef1234";
        let email = "alice@example.com";
        let email_obf = "alice\u{200B}@example.com";
        let phone = "13812345678";
        let api_key = "sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

        // 正向基线：确保所有敏感样本在 Strict 下触发脱敏
        let base = crate::llm::scrub::scrub_text(
            &format!("{gh_plain} {email} {phone} {api_key}"),
            crate::llm::scrub::ScrubLevel::Strict,
        );
        assert!(!base.text.contains(gh_plain));
        assert!(base.text.contains("[REDACTED:email]"));
        assert!(base.text.contains("[REDACTED:phone-cn]"));
        assert!(base.text.contains("[REDACTED:anthropic-key]"));

        // 1) device_name 携带零宽混淆 GitHub token、邮箱、手机号、API key：必须全部 Strict 脱敏，有效 26 位 ULID 不受损
        for (raw_name, needle_forbidden) in [
            (format!("Node {gh_obf}"), gh_plain),
            (format!("Node {email_obf}"), email),
            (format!("Node {phone}"), phone),
            (format!("Node {api_key}"), api_key),
        ] {
            let b = AgentTargetBinding {
                device_id: Some(dev_id.into()),
                device_name: Some(raw_name),
                ..binding()
            };
            for locale in [Locale::ZhCn, Locale::En] {
                let prefix = build_target_prefix(&b, NOW, locale);
                assert!(
                    !prefix.contains(needle_forbidden),
                    "秘密/PII 绝不可明文落入绑定前缀: {prefix}"
                );
                assert!(!prefix.contains("ghp_"), "{prefix}");
                assert!(!prefix.contains("sk-ant-api03"), "{prefix}");
                assert!(prefix.contains("[REDACTED:"), "应包含脱敏占位: {prefix}");
                assert!(
                    prefix.contains(dev_id),
                    "合法 26 位 ULID dev_id 不得被误伤: {prefix}"
                );
            }
        }

        // 2) 非法且携带 secret 的 device_id 必须 fail-closed 整段丢弃，零明文泄漏，退回本机前缀
        for bad_dev_id in [
            format!("bad {api_key}"),
            api_key.to_string(), // 超过 PEER_ID_MAX(64)
            format!("dev/{email}"),
            "../etc/passwd".to_string(),
        ] {
            let b = AgentTargetBinding {
                device_id: Some(bad_dev_id),
                device_name: Some(format!("Node {api_key}")),
                ..binding()
            };
            let zh = build_target_prefix(&b, NOW, Locale::ZhCn);
            assert_eq!(
                zh, GOLDEN_ZH,
                "非法 device_id 必须 fail-closed 退回本机前缀"
            );
            assert!(!zh.contains("sk-ant-api03") && !zh.contains(email));
            let en = build_target_prefix(&b, NOW, Locale::En);
            assert_eq!(
                en, GOLDEN_EN,
                "非法 device_id 必须 fail-closed 退回本机前缀"
            );
        }
    }
}
