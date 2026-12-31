// crates/kaya-core/src/llm/tools/agent_config_optimize.rs
//
// 通用 Agent 配置优化的**提案流程**(2026-10-22 起由
// `agent_config_analyze` 工具的 `mode="propose"` 分支调用 —— 原独立的
// `agent_config_optimize_propose` 工具已与只读的 inspect 合并成一个工具,
// 见 `agent_config_analyze.rs` 的「为什么要合并」)。
//
// 纪律(2026-10-21 spec §3 / §5.3):
// - **LLM 永不直接写配置**。本流程只做「校验 + 出卡」,一行都不写盘。
//   写入的唯一入口是壳层命令 `agent_config_apply_proposal`,信任根 =
//   用户在建议卡上点「应用所选」。
// - 提案必须带出处(官方文档快照 / 模型库元数据 / kaya 内置条目),无出处
//   的条目被校验器直接拒 —— 防 LLM 幻觉(「防假档位」纪律)。
// - 校验器 fail-closed:未知 agent / 拒写键 / 白名单外 / 值域越界 /
//   用户显式值被非 fix 级改动 / 虚报分级 / 编造文档路径,逐项拦下。
// - 出卡的值走双层脱敏(键名敏感词表 + secret scrub),与
//   `agent_config action="read"` 同口径 —— 用户看到的不比模型少。
//
// 为什么要一个专门的提案流程:proposal 是**结构化契约**,必须由 Rust 侧
// 校验后才进卡片。从模型的自由文本里正则抠 JSON 是不可靠的,而且校验
// 必须发生在「进卡片之前」(spec §5.3 的硬闸位置)。

use crate::agents::config as agent_cfg;
use crate::agents::config_optimize::{
    config_keys, validate_proposal, writable_keys, Proposal, ProposalItem, ValidatedItem,
    GROUP_ACTIONABLE,
};
use crate::llm::agent_events::LlmEventSink;
use crate::llm::config_optimize::{
    content_hash, new_proposal_id, put_proposal, ModelMetadataResolver, PendingProposal,
};
use crate::llm::events::LlmEvent;
use crate::llm::locale::Locale;
use crate::llm::scrub::ScrubLevel;
use crate::llm::tool_registry::{ToolError, ToolResult};
use crate::llm::tools::agent_config_analyze::mask_value;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

/// 逐项反序列化:类型不对的项换成一条「空壳」建议 —— 它会被校验器按
/// 固定哨兵拒掉(缺键路径 → invalid_key_path),其余项照常进卡。
fn proposal_items(raw: &[serde_json::Value]) -> Vec<ProposalItem> {
    raw.iter()
        .map(
            |v| match serde_json::from_value::<ProposalItem>(v.clone()) {
                Ok(item) => item,
                Err(_) => ProposalItem {
                    key_path: v
                        .get("key_path")
                        .and_then(|k| k.as_str())
                        .unwrap_or("")
                        .to_string(),
                    current: None,
                    proposed: serde_json::Value::Null,
                    grade: String::new(),
                    reason: String::new(),
                    source: crate::agents::config_optimize::ProposalSource::default(),
                    // 显式标记:校验器最前面就拒它(不进「需手动操作」组 ——
                    // 那会让卡片叫用户去手改一个根本没解析成功的建议)。
                    malformed: true,
                },
            },
        )
        .collect()
}

/// 提案流程的入参(由 `agent_config_analyze` 的 mode="propose" 分支填)。
pub(crate) struct ProposeInput<'a> {
    /// 目标 agent(claude-code / kimi-code / opencode / codex)。
    pub agent_id: String,
    /// 建议列表(逐项反序列化,见 [`proposal_items`])。
    pub items: Vec<Value>,
    /// 已按 agent 解析好的 home(调用方按 agent 选 kimi_home / codex_home;
    /// kimi-code 是配置目录本体,见 `AgentConfigAnalyzeTool::kimi_home`)。
    pub home: &'a Path,
    /// 绑定模型的库元数据解析器(壳层注入)。
    pub metadata: &'a ModelMetadataResolver,
    /// 建议卡事件的出口。
    pub sink: Arc<dyn LlmEventSink>,
    pub conversation_id: &'a str,
    /// 2026-10-24(review 轮 3 阻塞项 1):产出提案的**回合来源**
    /// (`"desktop"` / `"im"` / `"peer"`)—— 由建工具表的一方钉死,随
    /// 提案事件上 wire。前端据此直接判定归属(非桌面的提案一律是聊天
    /// 入口),不再靠「回合窗口 + 事件 ts」推断 —— 桌面会话与 IM 渠道
    /// 共享 conversation id,推断不可靠(见事件字段注释)。
    pub turn_origin: &'static str,
    /// 产出提案的那一次回合的身份(前端 `turnId`;None = 未知回合)——
    /// 原样挂到提案事件上回传,前端据此精确归位(见
    /// `AgentConfigOptimizeProposed.turn_id` 字段注释)。
    pub turn_id: Option<String>,
    /// 设置页 inline 尝试身份;随提案事件原样回传。
    pub inline_optimize_attempt_id: Option<String>,
}

/// 提案流程:Rust 校验器逐条审核 → 出建议卡事件 → **不写盘**。
pub(crate) async fn propose(
    input: ProposeInput<'_>,
    locale: Locale,
) -> Result<ToolResult, ToolError> {
    let zh = locale.is_zh();
    let agent_id = input.agent_id;
    if agent_cfg::config_path_for(&agent_id, input.home).is_none() {
        return Err(ToolError::InvalidArgs(if zh {
            format!(
                "agent_config_analyze: 不支持的 agent '{}' — 支持: {:?}",
                agent_id,
                agent_cfg::SUPPORTED_CONFIG_AGENTS
            )
        } else {
            format!(
                "agent_config_analyze: unsupported agent '{}' — supported: {:?}",
                agent_id,
                agent_cfg::SUPPORTED_CONFIG_AGENTS
            )
        }));
    }

    let (path, _exists, current) =
        agent_cfg::read_config_value(&agent_id, input.home).map_err(|e| {
            // 读取错误压成「类别 + 路径」—— toml 的解析错误会回显出错的
            // 那一行(配置里可能有 api_key 明文),不进 LLM 上下文。
            ToolError::Execution(format!(
                "agent_config_analyze: {}",
                agent_cfg::sanitize_config_read_error(&e)
            ))
        })?;
    let metadata = (input.metadata)(agent_id.clone()).await;
    let tune_status =
        crate::llm::tools::agent_config_analyze::tune_status_of(&agent_id, input.home);

    let proposal = Proposal {
        agent_id: agent_id.clone(),
        items: proposal_items(&input.items),
    };
    let ctx = crate::agents::config_optimize::ValidationContext {
        agent_id: &agent_id,
        current: &current,
        metadata: metadata.as_ref(),
        tune_status: tune_status.as_ref(),
    };
    let mut validation = validate_proposal(&proposal, &ctx);

    // 值走双层脱敏后必须与原值一致 —— 不一致说明这个值脱敏后会变形
    // (用户看到的 ≠ 落盘的),这类项不进可授权集合。
    //
    // 脱敏档位**恒为 Strict**(与 inspect 的输出一致):
    // 隐私口径是「用户看到的不比模型少,也不比模型多」—— 卡片若按
    // 用户档位放宽,用户看到的会比模型多(inspect 恒 Strict)。
    let level = ScrubLevel::Strict;
    enforce_mask_fidelity(&mut validation, level, &agent_id);

    let proposal_id = new_proposal_id();
    let hash = content_hash(&validation.items);
    put_proposal(PendingProposal {
        proposal_id: proposal_id.clone(),
        conversation_id: input.conversation_id.to_string(),
        agent_id: agent_id.clone(),
        config_path: path.display().to_string(),
        items: validation.items.clone(),
        content_hash: hash,
        created_at: chrono::Local::now().timestamp_millis(),
    });

    // 事件携带脱敏后的值(卡片展示);存进 pending proposal 的是原值
    // (apply 时要写盘)。可授权项两者必然一致(上面刚验过)。
    let display_items = mask_items(&validation.items, level, &agent_id);
    input.sink.emit(LlmEvent::AgentConfigOptimizeProposed {
        conversation_id: input.conversation_id.to_string(),
        proposal_id: proposal_id.clone(),
        agent_id: agent_id.clone(),
        path: path.display().to_string(),
        items: display_items,
        // 2026-10-24(review 轮 3 阻塞项 1):回合来源上 wire —— 前端据此
        // 直接判定归属(非桌面的提案 = 聊天入口 = 可见),不再靠时间序推断。
        turn_origin: Some(input.turn_origin),
        // 2026-10-24(review 轮 4 阻塞项):产出回合的身份原样回传 ——
        // 前端据此把提案精确归位到产出它的那一次回合(仅靠 emit ts 推断
        // 会把「被中止回合的迟到提案」算到后起的回合头上)。
        turn_id: input.turn_id.clone(),
        inline_optimize_attempt_id: input.inline_optimize_attempt_id.clone(),
        ts: chrono::Local::now().timestamp_millis(),
    });

    // 审计(零值内容):键名 + 计数,绝不记值。
    append_proposed_audit(input.conversation_id, &agent_id, &proposal_id, &validation).await;

    let actionable = validation.actionable().len();
    let manual = validation.manual().len();
    let rejected = validation.rejected().len();
    let dropped = validation.dropped;
    let dropped_note = if dropped > 0 {
        if zh {
            format!("另有 {dropped} 条超出单次上限未处理。")
        } else {
            format!(" {dropped} more were dropped (over the per-proposal cap).")
        }
    } else {
        String::new()
    };
    let summary = if zh {
        format!(
            "已提交 {} 条建议给用户审核(可勾选 {actionable} 条、需手动操作 {manual} 条、被安全闸拦下 {rejected} 条)。{dropped_note}\
             建议卡已出现在对话里 —— 请告诉用户在卡片上逐条勾选后点「应用所选」;\
             在用户点下之前不会写入任何配置。",
            validation.items.len()
        )
    } else {
        format!(
            "Submitted {} suggestions for the user to review ({actionable} selectable, {manual} \
             need manual action, {rejected} blocked by the safety gates).{dropped_note} The \
             suggestion card is now in the conversation — tell the user to tick the items they \
             want and press \"Apply selected\"; nothing is written until they do.",
            validation.items.len()
        )
    };
    Ok(ToolResult {
        output: summary,
        metadata: Some(json!({
            "proposal_id": proposal_id,
            "agent_id": agent_id,
            "mode": "propose",
            "actionable": actionable,
            "manual": manual,
            "rejected": rejected,
            "dropped": dropped,
        })),
    })
}

/// 提案审计事件(零值内容:agent_id / proposal_id / 条目数 / 键名)。
///
/// 值绝不进审计 —— 只有键名与计数。
async fn append_proposed_audit(
    conversation_id: &str,
    agent_id: &str,
    proposal_id: &str,
    validation: &crate::agents::config_optimize::ProposalValidation,
) {
    if conversation_id.is_empty() {
        return;
    }
    let payload = proposed_audit_payload(conversation_id, agent_id, proposal_id, validation);
    let _ = crate::audit::io::append_event_to_dir(
        crate::audit::io::audit_base_dir(),
        conversation_id.to_string(),
        payload,
    )
    .await;
}

/// 提案审计事件的载荷(**零值内容**:键名 + 计数,绝不记值)。
fn proposed_audit_payload(
    conversation_id: &str,
    agent_id: &str,
    proposal_id: &str,
    validation: &crate::agents::config_optimize::ProposalValidation,
) -> serde_json::Value {
    let keys: Vec<String> = validation
        .items
        .iter()
        .map(|it| it.key_path.clone())
        .collect();
    serde_json::json!({
        "kind": "config-optimize-proposed",
        "ts": chrono::Local::now().timestamp_millis(),
        "sessionId": conversation_id,
        "agent_id": agent_id,
        "proposal_id": proposal_id,
        "item_count": validation.items.len(),
        "dropped_count": validation.dropped,
        "actionable_count": validation.actionable().len(),
        "manual_count": validation.manual().len(),
        "rejected_count": validation.rejected().len(),
        "keys": keys,
    })
}

/// 脱敏后与原值不一致的可授权项 → 移入被拒组(用户看到的 ≠ 落盘的,不能授权)。
fn enforce_mask_fidelity(
    validation: &mut crate::agents::config_optimize::ProposalValidation,
    level: ScrubLevel,
    ctx_agent_id: &str,
) {
    for item in validation.items.iter_mut() {
        if item.group != GROUP_ACTIONABLE {
            continue;
        }
        let sensitive = writable_keys(ctx_agent_id)
            .find(|s| s.key_path == item.key_path)
            .map(|s| s.sensitive)
            .unwrap_or(true);
        let masked = mask_value(&item.key_path, &item.proposed, level, sensitive);
        if masked != item.proposed {
            item.group = crate::agents::config_optimize::GROUP_REJECTED.to_string();
            item.reject_reason =
                Some(crate::agents::config_optimize::REJECT_SENSITIVE_KEY.to_string());
        }
    }
}

/// 全部条目的值走双层脱敏(卡片展示用)。
fn mask_items(items: &[ValidatedItem], level: ScrubLevel, agent_id: &str) -> Vec<ValidatedItem> {
    items
        .iter()
        .map(|it| {
            let mut out = it.clone();
            let sensitive = config_keys(agent_id)
                .iter()
                .find(|s| s.key_path == it.key_path)
                .map(|s| s.sensitive)
                .unwrap_or(true);
            if let Some(cur) = &it.current {
                out.current = Some(mask_value(&it.key_path, cur, level, sensitive));
            }
            out.proposed = mask_value(&it.key_path, &it.proposed, level, sensitive);
            out
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::config_optimize::{GRADE_DOC, GROUP_MANUAL, GROUP_REJECTED, SOURCE_DOC};
    use serde_json::json;

    const KIMI: &str = "kimi-code";

    #[test]
    fn proposed_audit_payload_carries_key_names_not_values() {
        // 审计零值内容:载荷里只有键名与计数,**没有**建议值 / 现值。
        let mut validation = crate::agents::config_optimize::ProposalValidation {
            dropped: 0,
            items: vec![ValidatedItem {
                key_path: "loop_control.reserved_context_size".into(),
                current: Some(json!(50000)),
                proposed: json!(80000),
                grade: GRADE_DOC.to_string(),
                reason: "官方推荐".into(),
                source_kind: SOURCE_DOC.to_string(),
                source_ref: "docs/agents/kimi-code/config-files.md".into(),
                group: GROUP_ACTIONABLE.to_string(),
                reject_reason: None,
            }],
        };
        validation.items[0].group = GROUP_ACTIONABLE.to_string();
        let payload = proposed_audit_payload("c1", "kimi-code", "p1", &validation);
        assert_eq!(payload["kind"], "config-optimize-proposed");
        assert_eq!(payload["agent_id"], "kimi-code");
        assert_eq!(payload["proposal_id"], "p1");
        assert_eq!(payload["item_count"], 1);
        assert_eq!(payload["actionable_count"], 1);
        assert_eq!(payload["keys"][0], "loop_control.reserved_context_size");
        let text = payload.to_string();
        assert!(!text.contains("80000"), "审计载荷里不许出现建议值: {text}");
        assert!(!text.contains("50000"), "审计载荷里不许出现现值: {text}");
    }

    #[test]
    fn mask_fidelity_moves_sensitive_values_to_rejected() {
        let mut validation = crate::agents::config_optimize::ProposalValidation {
            dropped: 0,
            items: vec![ValidatedItem {
                key_path: "env.ANTHROPIC_API_KEY".to_string(),
                current: None,
                proposed: json!("sk-secret-value"),
                grade: GRADE_DOC.to_string(),
                reason: String::new(),
                source_kind: SOURCE_DOC.to_string(),
                source_ref: String::new(),
                group: GROUP_ACTIONABLE.to_string(),
                reject_reason: None,
            }],
        };
        enforce_mask_fidelity(&mut validation, ScrubLevel::Strict, KIMI);
        assert_eq!(validation.items[0].group, GROUP_REJECTED);
        assert_eq!(
            validation.items[0].reject_reason.as_deref(),
            Some(crate::agents::config_optimize::REJECT_SENSITIVE_KEY)
        );
    }

    #[test]
    fn mask_fidelity_keeps_ordinary_values_actionable() {
        let mut validation = crate::agents::config_optimize::ProposalValidation {
            dropped: 0,
            items: vec![ValidatedItem {
                key_path: "loop_control.compaction_max_attempts".to_string(),
                current: None,
                proposed: json!(5),
                grade: GRADE_DOC.to_string(),
                reason: String::new(),
                source_kind: SOURCE_DOC.to_string(),
                source_ref: String::new(),
                group: GROUP_ACTIONABLE.to_string(),
                reject_reason: None,
            }],
        };
        enforce_mask_fidelity(&mut validation, ScrubLevel::Strict, KIMI);
        assert_eq!(validation.items[0].group, GROUP_ACTIONABLE);
    }

    #[test]
    fn mask_items_masks_current_and_proposed() {
        let items = vec![ValidatedItem {
            key_path: "env.ANTHROPIC_API_KEY".to_string(),
            current: Some(json!("sk-aaaa")),
            proposed: json!("sk-bbbb"),
            grade: GRADE_DOC.to_string(),
            reason: String::new(),
            source_kind: SOURCE_DOC.to_string(),
            source_ref: String::new(),
            group: GROUP_MANUAL.to_string(),
            reject_reason: None,
        }];
        let masked = mask_items(&items, ScrubLevel::Strict, KIMI);
        assert!(masked[0].proposed.as_str().unwrap().contains("***"));
        assert!(masked[0]
            .current
            .as_ref()
            .unwrap()
            .as_str()
            .unwrap()
            .contains("***"));
    }
}
