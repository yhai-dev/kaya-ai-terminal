// src-tauri/src/agent_config_optimize_tauri.rs
//
// 通用 Agent 配置优化(2026-10-21 spec)的 Tauri 壳层。
//
// **信任根 = 用户点卡片**。LLM 永远不直接写配置 —— 写入只发生在本模块
// 的 `agent_config_apply_proposal` 里,且必须先有一次绑定 proposal 哈希
// 与勾选子集的一次性授权(用后即焚、内存态、重启即清)。
//
// 纪律:
// - **不复用 config_snapshot**:其键集写死,且 boot 孤儿对账会把非接管
//   agent 的快照自动回滚。写前备份走 `write_with_backup` 的 `.bak`。
// - **不复用 ConfigEditGrantStore**:会话级「键集」粒度太粗;本方案的
//   授权绑定「某份提案的某个勾选子集的值级 diff」。
// - 拒写键表语义不变:本模块永远不放行拒写键(校验器已在提案阶段拦下,
//   apply 时再复核一次 —— 提案可能是在配置被改过之后提的)。
// - 审计零值内容:只记键名与计数。
// - app_log 零内容:只记 agent_id 与事件类别。

use crate::model_library;
use kaya_core::agents::config as agent_cfg;
use kaya_core::agents::config_optimize::{
    key_path_to_nested, validate_proposal, value_at, ModelMetadata, Proposal, ProposalValidation,
    ValidationContext, GROUP_ACTIONABLE,
};
use kaya_core::agents::tune::tune_inspect;
use kaya_core::llm::config_optimize as opt_store;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};

/// 同一配置文件的写锁表(存储 `Weak`,没有在途 waiter 时自动回收)。
/// apply 的「读现值 → 复核 → 写盘 → 读回」必须是整体临界区;只在写盘
/// 那一跳加锁仍会让两个 apply 各自读到旧值后互相覆盖。
static CONFIG_WRITE_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn config_write_lock(path: &Path) -> Arc<Mutex<()>> {
    let mut locks = CONFIG_WRITE_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks.retain(|_, weak| weak.strong_count() > 0);
    if let Some(lock) = locks.get(path).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(path.to_path_buf(), Arc::downgrade(&lock));
    lock
}

/// 提案 id(壳层命令入参;camelCase 由 Tauri 默认映射处理)。
#[derive(Deserialize)]
pub struct GrantArgs {
    pub proposal_id: String,
    /// 用户勾选的键路径子集。
    pub keys: Vec<String>,
}

/// apply 的返回值(前端渲染验证报告卡)。
#[derive(Serialize, Clone, Debug)]
pub struct ApplyReport {
    pub proposal_id: String,
    pub agent_id: String,
    pub path: String,
    /// 逐项读回结果。
    pub outcomes: Vec<VerifyOutcomeWire>,
    /// 全部验证通过 = true。
    pub verified: bool,
    /// 失败自动回滚 = true(此时配置已恢复原值)。
    pub rolled_back: bool,
    /// 备份文件路径(撤销按钮用)。
    pub backup_path: Option<String>,
    /// 备份内容哈希(撤销前复核 `.bak` 是否被后续写覆盖)。
    pub backup_hash: Option<String>,
    /// 待生效确认(Phase 2):写了状态栏可见键 → 需要重启 agent 后确认。
    pub awaiting_confirmation: Vec<String>,
    /// 待生效确认的**截止时刻**(epoch 毫秒;`awaiting_confirmation` 为空时
    /// 是 None)。前端据此排「未确认」的到期重渲染(2026-10-22 台账 #122:
    /// 壳层与前端各一份 5 分钟常量是无共享来源的重复)。前端仍保留
    /// `CONFIRM_TIMEOUT_MS` **仅作旧壳层回退** —— 正常路径不再使用它。
    pub confirm_deadline: Option<i64>,
    /// 撤销是否可用(落盘回执在 + 写前备份形态可用)。
    pub undo_available: bool,
}

/// 单项读回结果(wire snake_case)。
#[derive(Serialize, Clone, Debug)]
pub struct VerifyOutcomeWire {
    pub key_path: String,
    pub expected: Value,
    pub actual: Value,
    /// `verified` | `mismatch` | `read_failed`。
    pub verdict: String,
}

/// 模型元数据解析器(给 kaya-core 的工具注入)。
///
/// 模型库在 src-tauri 侧 —— kaya-core 读不到它的类型。这里做一次纯读
/// (零网络、零外发):读库文件 → 找该 agent 的 binding → 取 provider 与
/// model 的元数据。取不到 → None(事实底座缺席;fix 级建议一律被拒)。
pub(crate) fn resolve_model_metadata(agent_id: &str) -> Option<ModelMetadata> {
    let store = model_library::store_path().ok()?;
    let lib = model_library::load_library(&store).ok()?;
    let providers = model_library::providers_of(&lib).ok()?;
    let bindings = model_library::bindings_detail_of(&lib);
    let binding = bindings.get(agent_id)?;
    let provider = if binding.legacy {
        providers
            .iter()
            .find(|p| p.legacy_entry_id.as_deref() == Some(binding.provider_id.as_str()))?
    } else {
        providers.iter().find(|p| p.id == binding.provider_id)?
    };
    let model = binding
        .model_id
        .as_deref()
        .and_then(|mid| provider.models.iter().find(|m| m.id == mid))?;
    let catalog = crate::model_discovery::catalog_provider_for(provider);
    // image_in 只由有效视觉能力派生(显式 on/off → 目录模态 → LiteLLM),
    // 不信任库行里可能陈旧的显式 image_in;raw vision 保持 auto / on / off,
    // 让分析侧区分「auto 且无 image_in = 未知」与显式关闭。
    let mut capabilities = model_library::capabilities_without_thinking(model)
        .into_iter()
        .filter(|c| c != "image_in")
        .collect::<Vec<_>>();
    if crate::litellm_vision::vision_effective_with_catalog(
        model.vision.as_deref(),
        &model.id,
        catalog,
    ) {
        capabilities.push("image_in".to_string());
    }
    // 思考能力(2026-10-22):事实底座把「显式声明 ∪ 目录 reasoning 蒸馏」
    // 的推导结果并入 capabilities(纯内存,不回写库)—— 否则库行没有显式
    // 声明时,分析侧永远不知道绑定模型支持 thinking,thinking.effort /
    // thinking.enabled 这类白名单键从不出现在建议里。
    // 显式关闭(`thinking = false`)时,词表里的思考词条一并摘掉 ——
    // 用户的显式关闭不得被投影产物推翻。
    if model_library::model_supports_thinking_with_catalog(model, catalog)
        && !capabilities.iter().any(|c| c == "thinking")
    {
        capabilities.push("thinking".to_string());
    }
    // 思考档位(2026-10-24):与投影 / 网关徽标同一条推导
    // (`effective_thinking_efforts_with_catalog`:显式声明 → 目录蒸馏)。
    // 空 = 未知 —— 分析侧据此只建议模型认得的档位值,未知时不硬塞。
    let thinking_efforts = model_library::effective_thinking_efforts_with_catalog(model, catalog);
    let thinking_default = model
        .thinking_default
        .clone()
        .filter(|d| thinking_efforts.iter().any(|e| e == d));
    Some(ModelMetadata {
        provider_id: provider.id.clone(),
        model_id: model.id.clone(),
        display_name: model.display_name.clone(),
        context_window: model.context_window,
        max_output_tokens: model.max_output_tokens,
        capabilities,
        vision: model.vision.clone(),
        thinking_efforts,
        thinking_default,
    })
}

/// 授权:绑定 proposal 哈希 + 勾选子集哈希(一次性、用后即焚)。
///
/// 只做「授权」不做写入 —— 写入在 `agent_config_apply_proposal`。
#[tauri::command]
pub async fn agent_config_optimize_grant(args: GrantArgs) -> Result<(), String> {
    let proposal = opt_store::get_proposal(&args.proposal_id)
        .ok_or_else(|| "config_optimize_unknown_proposal".to_string())?;
    let actionable = proposal.actionable_keys();
    // 勾选子集必须是可勾选项的子集(防越权勾选被拒键 / 白名单外键)。
    if !args.keys.iter().all(|k| actionable.contains(k)) {
        return Err("config_optimize_invalid_selection".to_string());
    }
    if args.keys.is_empty() {
        return Err("config_optimize_empty_selection".to_string());
    }
    opt_store::put_grant(opt_store::OptimizeGrant {
        proposal_id: args.proposal_id.clone(),
        content_hash: proposal.content_hash.clone(),
        selection_hash: opt_store::selection_hash(&proposal.content_hash, &args.keys),
        keys: args.keys.clone(),
        created_at: chrono::Local::now().timestamp_millis(),
    });
    // 审计:勾选条数(零值内容)。
    append_audit(
        &proposal.conversation_id,
        serde_json::json!({
            "kind": "config-optimize-granted",
            "ts": chrono::Local::now().timestamp_millis(),
            "sessionId": proposal.conversation_id,
            "agent_id": proposal.agent_id,
            "proposal_id": args.proposal_id,
            "selected_count": args.keys.len(),
            "selected_keys": args.keys,
        }),
    )
    .await;
    Ok(())
}

/// 应用:消费一次性授权 → 复核 → 写入 → 读回校验 → 失败自动回滚。
#[tauri::command(rename_all = "snake_case")]
pub async fn agent_config_apply_proposal(proposal_id: String) -> Result<ApplyReport, String> {
    // 授权用后即焚:先取出(取不出 = 没授权 / 已被用过)。
    // 授权用后即焚;提案在**成功落盘后**才焚 —— 写失败时提案留在表里,
    // 用户可以在卡片上重试(重试会重新走 grant;提案内容在 apply 时
    // 会对着盘上现值重新校验,陈旧提案不会写进配置)。
    let grant = opt_store::take_grant(&proposal_id)
        .ok_or_else(|| "config_optimize_not_authorized".to_string())?;
    let proposal = opt_store::get_proposal(&proposal_id)
        .ok_or_else(|| "config_optimize_unknown_proposal".to_string())?;

    if grant.content_hash != proposal.content_hash {
        return Err("config_optimize_stale_proposal".to_string());
    }
    let keys = grant.keys.clone();
    // 保留调用是因为它仍校验 content_hash(提案内容没被换掉);`keys ⊆ keys`
    // 与 selection_hash 两项在这里都是**冗余自证** —— keys 就是 grant 自己
    // 的键集,而 selection_hash 也由同一组 keys 算出。真正的闸在两处:
    // ① `agent_config_optimize_grant` 的子集校验(用户勾选必须真的属于提案);
    // ② `apply_selected` 对每个键重跑校验器 + 对着盘上现值复核。
    // 台账 2026-10-22 #122:不是漏洞,是保留给将来签名逻辑演进的位。
    if !opt_store::grant_matches(&grant, &proposal.content_hash, &keys) {
        return Err("config_optimize_not_authorized".to_string());
    }

    let audit_session = proposal.conversation_id.clone();
    let audit_agent = proposal.agent_id.clone();
    let audit_proposal_id = proposal.proposal_id.clone();
    let audit_selected_count = keys.len();
    let home = match agent_home_for(&proposal.agent_id) {
        Ok(h) => h,
        Err(e) => {
            log_apply_failure(&audit_agent, &e);
            return Err(e);
        }
    };
    let kaya_home = match kaya_core::data_root::kaya_root() {
        Some(h) => h,
        None => {
            let e = "cannot resolve kaya data root".to_string();
            log_apply_failure(&audit_agent, &e);
            return Err(e);
        }
    };
    let report = tauri::async_runtime::spawn_blocking(move || {
        apply_selected(&home, &kaya_home, &proposal, &keys)
    })
    .await
    .map_err(|e| format!("agent_config_apply_proposal join error: {e}"))?;
    let report = match report {
        Ok(r) => r,
        Err(e) => {
            // 写失败:提案留在表里(可重试);授权已被消费(用户要重新点)。
            log_apply_failure(&audit_agent, &e);
            return Err(e);
        }
    };
    // 落盘成功 → 提案焚毁(同一份提案不会被重复应用);**撤销路径**改走
    // 落盘回执(回执带被改文件的路径与备份哈希,提案焚毁后仍能定位)。
    opt_store::take_proposal(&proposal_id);
    // 撤销路径的审计上下文(会话 / agent)—— 回执里没有这两项,见
    // `ROLLBACK_AUDIT_CTX` 注释。放在 append_audit 之前:后者会消费这两个值。
    remember_rollback_ctx(&proposal_id, &audit_session, &audit_agent);

    append_audit(
        &audit_session,
        serde_json::json!({
            "kind": if report.verified {
                "config-optimize-applied"
            } else if report.rolled_back {
                "config-optimize-rolled-back"
            } else {
                // 验证未通过**且**自动回滚失败 —— 配置此刻留着未经验证
                // 的新值,必须单独记一类(不能混进「已应用」)。
                "config-optimize-apply-failed"
            },
            "ts": chrono::Local::now().timestamp_millis(),
            "sessionId": audit_session,
            "agent_id": audit_agent,
            "proposal_id": audit_proposal_id,
            "selected_count": audit_selected_count,
            "verified_count": report
                .outcomes
                .iter()
                .filter(|o| o.verdict == "verified")
                .count(),
            "mismatch_count": report
                .outcomes
                .iter()
                .filter(|o| o.verdict != "verified")
                .count(),
        }),
    )
    .await;

    Ok(report)
}

/// 撤销审计上下文:`proposal_id → (会话 id, agent_id)`。
///
/// 落盘回执(core `AppliedReceipt`)只带路径与哈希,**不带会话 / agent**;
/// 撤销命令的入参也只有 `proposal_id` + `backup_hash`。审计按会话分文件,
/// 没有会话 id 就写不出去 —— 故 apply 成功时把这两项留一份进程内副本
/// (与回执同生命周期:同样只在内存,重启即清)。上限 64,超出丢最旧 ——
/// core 侧回执表是 16(`config_optimize::MAX_RECEIPTS`),这里刻意更大:
/// 保证回执还在时审计上下文不会先被淘汰。
static ROLLBACK_AUDIT_CTX: std::sync::LazyLock<Mutex<Vec<(String, String, String)>>> =
    std::sync::LazyLock::new(|| Mutex::new(Vec::new()));

const ROLLBACK_AUDIT_CTX_CAP: usize = 64;

fn remember_rollback_ctx(proposal_id: &str, session_id: &str, agent_id: &str) {
    if session_id.is_empty() {
        return;
    }
    let mut ctx = ROLLBACK_AUDIT_CTX.lock().unwrap_or_else(|e| e.into_inner());
    // 同一 proposal 只留一条(重复 apply 不会,这里是防御:后写覆盖前写)。
    ctx.retain(|(id, _, _)| id != proposal_id);
    ctx.push((
        proposal_id.to_string(),
        session_id.to_string(),
        agent_id.to_string(),
    ));
    while ctx.len() > ROLLBACK_AUDIT_CTX_CAP {
        ctx.remove(0);
    }
}

/// 取出并移除上下文:撤销成功只审计一次(重复点击的「已是写前状态」no-op
/// 不再产生第二条 undone 事件);失败时保留,允许重试后再审计。
fn take_rollback_ctx(proposal_id: &str) -> Option<(String, String)> {
    let mut ctx = ROLLBACK_AUDIT_CTX.lock().unwrap_or_else(|e| e.into_inner());
    let index = ctx.iter().position(|(id, _, _)| id == proposal_id)?;
    let (_, session_id, agent_id) = ctx.remove(index);
    Some((session_id, agent_id))
}

/// 撤销本次优化:从 `.bak` 恢复(幂等;`.bak` 被后续写覆盖时拒绝并说明)。
#[tauri::command(rename_all = "snake_case")]
pub async fn agent_config_optimize_rollback(
    proposal_id: String,
    backup_hash: String,
) -> Result<bool, String> {
    // 同步文件 IO 走 spawn_blocking —— 与 apply 同口径(async 命令里不做
    // 阻塞读 / 写,台账 2026-10-22 #122)。
    let restore_proposal_id = proposal_id.clone();
    let restored = tauri::async_runtime::spawn_blocking(move || {
        restore_from_backup(&restore_proposal_id, &backup_hash)
    })
    .await
    .map_err(|e| format!("agent_config_optimize_rollback join error: {e}"))?;
    match &restored {
        Ok(RestoreOutcome::Written) => {
            // 只在真的改了盘时写审计 —— 重复点击 / 自动回滚后点撤销都是
            // no-op,不得产生第二条「已撤销」事件。
            if let Some((session_id, agent_id)) = take_rollback_ctx(&proposal_id) {
                // 零值内容:只记键名级别的计数 / 标识,不记配置值。
                append_audit(
                    &session_id,
                    serde_json::json!({
                        "kind": "config-optimize-undone",
                        "ts": chrono::Local::now().timestamp_millis(),
                        "sessionId": session_id.clone(),
                        "agent_id": agent_id,
                        "proposal_id": proposal_id,
                    }),
                )
                .await;
            }
        }
        Ok(RestoreOutcome::AlreadyRestored) => {
            // 不取 ctx:并发撤销时另一线程可能刚判 `Written` 但还没轮到取
            // 审计上下文 —— 这里取走会把它的 `config-optimize-undone` 吞掉。
            // 该条目留给 64 条上限淘汰(死数据,无功能影响)。
            //
            // 已知可观测不对称:若 apply 写入内容与写前完全相同(幂等写),
            // 撤销会落 `AlreadyRestored`,审计只有 applied、无 undone ——
            // 盘上确实没有可撤销的差异,如实接受。
        }
        Err(e) => log_rollback_failure(e),
    }
    restored.map(|_| true)
}

/// 撤销:从写前备份(.bak)恢复。
///
/// 定位路径靠**落盘回执**(提案在落盘成功后已被焚毁);回执不在时退回
/// 查提案表(未落盘的提案)。备份内容哈希对不上 = `.bak` 被后续写覆盖
/// → 拒绝(不能拿别人的备份覆盖用户的配置)。
/// 撤销结果:`Written` = 真的改了盘;`AlreadyRestored` = 当前已是写前状态
/// (幂等 no-op,不应对它写 `config-optimize-undone` 审计)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreOutcome {
    Written,
    AlreadyRestored,
}

fn restore_from_backup(proposal_id: &str, backup_hash: &str) -> Result<RestoreOutcome, String> {
    // **必须凭落盘回执**:回执是「本次优化确实写过这个文件」的证据。
    // 没有回执(没落过盘 / 进程重启后回执已清)就拒 —— 否则会拿盘上
    // 别人(别的写入口)留下的 .bak 去覆盖用户的配置。
    let receipt = opt_store::get_applied_receipt(proposal_id)
        .ok_or_else(|| "config_optimize_undo_unavailable".to_string())?;
    let path = PathBuf::from(receipt.config_path.clone());
    // 撤销与 apply 共用同一路径锁:撤销不能拿旧哈希去覆盖另一个 apply
    // 刚写入并验证通过的新值。
    let write_lock = config_write_lock(&path);
    let _write_guard = write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let _path_guard = kaya_core::agents::config_lock::acquire(&path)?;
    let current_hash = match std::fs::read(&path) {
        Ok(bytes) => Some(opt_store::content_hash_bytes(&bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err("config_optimize_current_unreadable".into()),
    };
    // 幂等:当前已是写前状态时无需再写。其余情况只接受本次写出的
    // 文件;单验 .bak 不能发现编辑器/agent 对当前文件的后续直接写入。
    let already_restored = match &receipt.backup {
        opt_store::PreWriteBackup::Absent => current_hash.is_none(),
        opt_store::PreWriteBackup::Existing { hash } => current_hash.as_ref() == Some(hash),
        opt_store::PreWriteBackup::Unavailable => false,
    };
    if already_restored {
        return Ok(RestoreOutcome::AlreadyRestored);
    }
    if receipt.written_hash.is_none() || current_hash != receipt.written_hash {
        return Err("config_optimize_current_changed".into());
    }
    match &receipt.backup {
        // 写前文件不存在 → 撤销 = 删掉本次新建的文件(不是「恢复某个
        // .bak」—— 那份 .bak 未必是本次优化写的)。
        opt_store::PreWriteBackup::Absent => match std::fs::remove_file(&path) {
            Ok(()) => Ok(RestoreOutcome::Written),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(RestoreOutcome::AlreadyRestored)
            }
            Err(e) => Err(format!("restore: {e}")),
        },
        // 写前内容拿不到 → 不可撤销(fail-closed)。
        opt_store::PreWriteBackup::Unavailable => Err("config_optimize_backup_missing".to_string()),
        // 写前文件存在 → 从 .bak 恢复,且 .bak 的哈希必须等于**写前捕获**
        // 的哈希(不一致 = .bak 被后续写覆盖 → 拒)。
        opt_store::PreWriteBackup::Existing { hash } => {
            // 前端传来的哈希只作对照 —— 两边不一致说明卡片是陈的。
            if !backup_hash.is_empty() && backup_hash != hash {
                return Err("config_optimize_stale_undo".to_string());
            }
            let bak = backup_path_for(&path);
            if !bak.exists() {
                return Err("config_optimize_backup_missing".to_string());
            }
            let bytes = std::fs::read(&bak).map_err(|e| format!("read backup: {e}"))?;
            if opt_store::content_hash_bytes(&bytes) != *hash {
                return Err("config_optimize_backup_overwritten".to_string());
            }
            let content = String::from_utf8_lossy(&bytes).to_string();
            // 恢复走 write_atomic(不产二级 .bak —— 「最后一次非 kaya 形态」
            // 的 .bak 残值不能被恢复动作本身覆盖)。
            agent_cfg::write_atomic(&path, &content).map_err(|e| format!("restore: {e}"))?;
            Ok(RestoreOutcome::Written)
        }
    }
}

/// 实际写入 + 读回校验 + 失败回滚(阻塞 IO,在 spawn_blocking 里跑)。
fn apply_selected(
    home: &Path,
    kaya_home: &Path,
    proposal: &opt_store::PendingProposal,
    keys: &[String],
) -> Result<ApplyReport, String> {
    let config_path = agent_cfg::config_path_for(&proposal.agent_id, home)
        .ok_or_else(|| format!("unsupported agent: {}", proposal.agent_id))?;
    let write_lock = config_write_lock(&config_path);
    let _write_guard = write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let _path_guard = kaya_core::agents::config_lock::acquire(&config_path)?;
    let (current_path, _exists, current) = agent_cfg::read_config_value(&proposal.agent_id, home)
        .map_err(|e| {
        // 读取错误压成「类别 + 路径」—— toml 的解析错误会回显出错的
        // 那一行(配置里可能有 api_key 明文),不进前端也不进日志。
        agent_cfg::sanitize_config_read_error(&e)
    })?;
    // `current_path` 与 `config_path` 同源:`read_config_value` 内部就是
    // `config_path_for(agent_id, home)`(见 kaya_core::agents::config)——
    // 此前这里写的是一条恒真断言,断言不出任何东西,只会在有人改动
    // `read_config_value` 的路径解析时给出误导性的「同一性」错觉。
    // 两者的同一性由 `config_path_for` 自己保证,这里不再断言。

    // —— 复核:提案可能是在配置被改过之后提的 ——
    let metadata = resolve_model_metadata(&proposal.agent_id);
    let tune_status = tune_status_of(&proposal.agent_id, home, kaya_home);
    let ctx = ValidationContext {
        agent_id: &proposal.agent_id,
        current: &current,
        metadata: metadata.as_ref(),
        tune_status: tune_status.as_ref(),
    };
    let revalidated = revalidate_selected(proposal, keys, &ctx);
    let actionable: Vec<(String, Value)> = revalidated;
    if actionable.is_empty() {
        return Err("config_optimize_nothing_to_apply".to_string());
    }

    // —— 组装 patch(点分键路径 → 嵌套 object)——
    let mut patch = serde_json::Map::new();
    for (key_path, value) in &actionable {
        let nested = key_path_to_nested(key_path, value.clone())?;
        merge_patch(&mut patch, nested);
    }

    // —— 写前备份的**权威捕获** ——
    //
    // 在写盘**之前**读一次文件内容:哈希记进落盘回执。撤销时拿它与盘上
    // 的 .bak 比对 —— 一致才恢复。若这里读的是「写完之后盘上的 .bak」,
    // 就会把本次优化没写过的 .bak(上一轮残留 / 写前文件不存在时残留的)
    // 误认成可撤销的备份。
    let pre_write = match std::fs::read(&current_path) {
        Ok(bytes) => opt_store::PreWriteBackup::Existing {
            hash: opt_store::content_hash_bytes(&bytes),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => opt_store::PreWriteBackup::Absent,
        Err(_) => opt_store::PreWriteBackup::Unavailable,
    };

    // —— 写入(.bak 备份 + 0o600 原子写)——
    let existed_before = current_path.exists();
    agent_cfg::apply_patch(&proposal.agent_id, home, &patch).map_err(|e| map_write_error(&e))?;
    let written_hash = std::fs::read(&current_path)
        .ok()
        .map(|bytes| opt_store::content_hash_bytes(&bytes));
    let bak = backup_path_for(&current_path);
    // 报告里的备份哈希 = **写前内容**的哈希(与回执同源)。
    let backup_hash = match &pre_write {
        opt_store::PreWriteBackup::Existing { hash } => Some(hash.clone()),
        _ => None,
    };

    // —— 读回校验(通用骨架)——
    let outcomes = verify_selected(&proposal.agent_id, home, &actionable);
    let verified = outcomes.iter().all(|o| o.verdict == "verified");

    // —— 失败自动回滚 ——
    //
    // `rolled_back` 记的是**回滚的结果**,不是「验证失败」:回滚也失败
    // 时两个标记都是 false —— 前端据此显示第三种状态(「验证未通过,
    // 且自动回滚失败」),不能报成「已写入并验证」。
    let rolled_back = if verified {
        false
    } else {
        // 自动回滚也按**写前捕获的哈希**校验 .bak —— `write_with_backup`
        // 的备份拷贝是 best-effort(失败不报错),不校验就可能拿一份**过期
        // 的** .bak 覆盖用户当前的配置,还报「已回滚」。
        let expected = match &pre_write {
            opt_store::PreWriteBackup::Existing { hash } => Some(hash.clone()),
            _ => None,
        };
        rollback_from_backup(
            &current_path,
            &bak,
            existed_before,
            expected.as_deref(),
            written_hash.as_deref(),
        )
    };

    // Phase 2(语义后验):写成功的键若映射到状态栏维度 → 待生效确认。
    // 映射表在 catalog(数据层),零 per-agent 代码分支。
    let awaiting = if verified {
        awaiting_confirmation_keys(&proposal.agent_id, &actionable)
    } else {
        Vec::new()
    };
    // 待生效确认的截止时刻只算一次:落盘 store 与回给前端的报告必须
    // 同源(前端按报告里的值排「未确认」到期,壳层按 store 里的值回查)。
    let confirm_deadline = if awaiting.is_empty() {
        None
    } else {
        Some(chrono::Local::now().timestamp_millis() + CONFIRM_TIMEOUT_MS)
    };
    if let Some(deadline) = confirm_deadline {
        let items: Vec<opt_store::PendingConfirmation> = awaiting
            .iter()
            .map(
                |(key_path, dimension, expected)| opt_store::PendingConfirmation {
                    key_path: key_path.clone(),
                    dimension: dimension.clone(),
                    expected: expected.clone(),
                },
            )
            .collect();
        opt_store::put_confirmations(opt_store::PendingConfirmations {
            proposal_id: proposal.proposal_id.clone(),
            conversation_id: proposal.conversation_id.clone(),
            agent_id: proposal.agent_id.clone(),
            items,
            deadline,
        });
    }

    // 落盘回执:提案随后被焚毁,但「撤销本次优化」还需要知道恢复哪个
    // 文件、备份内容是什么 —— 回执只带路径与哈希,**不带任何配置值**。
    opt_store::put_applied_receipt(
        &proposal.proposal_id,
        opt_store::AppliedReceipt {
            config_path: current_path.display().to_string(),
            backup: pre_write.clone(),
            written_hash: written_hash.clone(),
            created_at: chrono::Local::now().timestamp_millis(),
        },
    );

    Ok(ApplyReport {
        proposal_id: proposal.proposal_id.clone(),
        agent_id: proposal.agent_id.clone(),
        path: current_path.display().to_string(),
        outcomes,
        verified,
        rolled_back,
        // 备份文件路径只在写前文件存在(Existing)时给:此时
        // `write_with_backup` 会**尝试**拷出 .bak(copy 是 best-effort,
        // 失败静默)。**真正的可用性判定在撤销时**(`bak.exists()` + 哈希
        // 复核),这里给路径不保证文件一定在;写前文件不存在(Absent)时撤销
        // 动作是删本次新建的文件、没有 .bak;Unavailable 不可撤销
        // (台账 2026-10-22 #122)。
        backup_path: match &pre_write {
            opt_store::PreWriteBackup::Existing { .. } => Some(bak.display().to_string()),
            _ => None,
        },
        backup_hash,
        awaiting_confirmation: awaiting.into_iter().map(|(k, _, _)| k).collect(),
        confirm_deadline,
        // 撤销可用 = 写前备份拿得到(Existing / Absent 都可撤销;Unavailable
        // 不可 —— fail-closed)。与「验证是否通过」无关:验证失败但回滚也
        // 失败时,撤销恰恰是用户最需要的手段。
        undo_available: written_hash.is_some()
            && !matches!(pre_write, opt_store::PreWriteBackup::Unavailable),
    })
}

/// 待生效确认的等待窗口(5 分钟)—— 超时未确认 = 语义未确认(≠ 写入错误),
///  由用户决策,不自动回滚。
pub const CONFIRM_TIMEOUT_MS: i64 = 5 * 60 * 1000;

/// 写路径错误 → 上抛文案(2026-10-22 台账 #122)。
///
/// `apply_patch` 内部**先读后写**:它的读取错误(`parse ` / `read ` 前缀)
/// 会回显配置源文本,必须压成「类别 + 路径」,这里补 `write: ` 前缀标明
/// 故障发生在写路径。其余错误(拒写键 / 模型身份键 / 危险 env 的**指导性
/// 文案**)原样上抛 —— 它们不含配置值,套 `write: ` 会让「请提示用户手动
/// 编辑 …」看起来像一次写入故障,用户会去查权限而不是照指引处置。
fn map_write_error(e: &str) -> String {
    let sanitized = agent_cfg::sanitize_config_read_error(e);
    if e.starts_with("parse ") || e.starts_with("read ") {
        format!("write: {sanitized}")
    } else {
        sanitized
    }
}

/// 写成功的键里,哪些能在状态栏上被验证(数据层: catalog 的
/// `status_dimensions` 映射)。返回 (键路径, 维度, 期望的状态栏取值)。
fn awaiting_confirmation_keys(
    agent_id: &str,
    applied: &[(String, Value)],
) -> Vec<(String, String, String)> {
    let catalog = kaya_core::agents::catalog::load_catalog();
    let Some(entry) = catalog.agents.iter().find(|e| e.id == agent_id) else {
        return Vec::new();
    };
    applied
        .iter()
        .filter_map(|(key_path, value)| {
            let dimension = entry.status_dimension_for(key_path)?;
            let expected = match value {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            Some((key_path.clone(), dimension.to_string(), expected))
        })
        .collect()
}

/// 递归合并 patch(点分键路径 → 嵌套 object)。
fn merge_patch(target: &mut serde_json::Map<String, Value>, src: serde_json::Map<String, Value>) {
    for (k, v) in src {
        match (target.get_mut(&k), v) {
            (Some(Value::Object(slot)), Value::Object(src_map)) => merge_patch(slot, src_map),
            (_, v) => {
                target.insert(k, v);
            }
        }
    }
}

/// 复核被勾选的条目(逐项重跑校验器;不再合法的项直接剔除)。
fn revalidate_selected(
    proposal: &opt_store::PendingProposal,
    keys: &[String],
    ctx: &ValidationContext<'_>,
) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    for key in keys {
        let Some(item) = proposal.items.iter().find(|it| it.key_path == *key) else {
            continue;
        };
        if item.group != GROUP_ACTIONABLE {
            continue;
        }
        // 把这一条单独送回校验器(其余条目不动)。
        let single = Proposal {
            agent_id: proposal.agent_id.clone(),
            items: vec![kaya_core::agents::config_optimize::ProposalItem {
                key_path: item.key_path.clone(),
                current: item.current.clone(),
                proposed: item.proposed.clone(),
                grade: item.grade.clone(),
                reason: item.reason.clone(),
                source: kaya_core::agents::config_optimize::ProposalSource {
                    kind: item.source_kind.clone(),
                    reference: item.source_ref.clone(),
                },
                malformed: false,
            }],
        };
        let validation: ProposalValidation = validate_proposal(&single, ctx);
        if let Some(ok) = validation.actionable().first() {
            out.push((ok.key_path.clone(), ok.proposed.clone()));
        }
    }
    out
}

/// 通用读回骨架:逐键比对盘上现值。
fn verify_selected(
    agent_id: &str,
    home: &Path,
    items: &[(String, Value)],
) -> Vec<VerifyOutcomeWire> {
    let read = agent_cfg::read_config_value(agent_id, home);
    let mut out = Vec::new();
    for (key_path, expected) in items {
        let actual = match &read {
            Ok((_p, _e, value)) => value_at(value, key_path),
            Err(_) => None,
        };
        let verdict = match &actual {
            None => "read_failed".to_string(),
            Some(actual) => {
                // 严格比较(类型也要一致):写路径落的是 JSON number →
                // TOML integer,回读必然同型;若类型不同,说明有别的东西
                // 改写了文件 —— 报 mismatch 而不是「字符串与数字等价」。
                if actual == expected {
                    "verified".to_string()
                } else {
                    "mismatch".to_string()
                }
            }
        };
        out.push(VerifyOutcomeWire {
            key_path: key_path.clone(),
            expected: expected.clone(),
            actual: actual.unwrap_or(Value::Null),
            verdict,
        });
    }
    out
}

/// 自动回滚:从 `.bak` 恢复;写前文件不存在 → 删掉新建的文件。
fn rollback_from_backup(
    path: &Path,
    bak: &Path,
    existed_before: bool,
    expected_hash: Option<&str>,
    written_hash: Option<&str>,
) -> bool {
    // 写前内容不可知时不能信任任何旧 .bak。验证期间文件被编辑时也不
    // 覆盖/删除;交给用户检查,与手动撤销遵守同一条保护边界。
    if existed_before && expected_hash.is_none() {
        return false;
    }
    match std::fs::read(path) {
        Ok(bytes) if written_hash == Some(opt_store::content_hash_bytes(&bytes).as_str()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !existed_before => return true,
        _ => return false,
    }
    if !existed_before {
        // 写前文件不存在 → 回滚 = 删掉新建的文件。删失败(EACCES 等)
        // **不能报成功** —— 否则卡片翻「已回滚」而文件里还是新值。
        return match std::fs::remove_file(path) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        };
    }
    let Ok(bytes) = std::fs::read(bak) else {
        return false;
    };
    // .bak 必须与写前捕获的内容一致 —— 备份拷贝失败时盘上的 .bak 可能是
    // 更早那一份,拿它覆盖就是拿旧配置盖掉用户当前的配置。
    if let Some(expected) = expected_hash {
        if opt_store::content_hash_bytes(&bytes) != expected {
            return false;
        }
    }
    let content = String::from_utf8_lossy(&bytes).to_string();
    agent_cfg::write_atomic(path, &content).is_ok()
}

/// `.bak` 路径。
fn backup_path_for(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.bak", path.display()))
}

/// agent 的 home 语义(kimi-code = 配置目录本体 $KIMI_CODE_HOME 或
/// ~/.kimi-code;codex = 配置目录本体)。
fn agent_home_for(agent_id: &str) -> Result<PathBuf, String> {
    agent_cfg::agent_home(agent_id)
}

/// tune inspect(只读;失败即 None)。
fn tune_status_of(
    agent_id: &str,
    home: &Path,
    kaya_home: &Path,
) -> Option<kaya_core::agents::tune::TuneStatus> {
    tune_inspect(agent_id, home, kaya_home).ok()
}

/// apply 失败的 app_log(零内容:只记 agent_id 与错误类别)。
///
/// 错误串可能携带配置源文本(toml parse error 的 Display 含出错行)与
/// 路径细节 —— 只记固定类别,不记原文。
fn log_apply_failure(agent_id: &str, error: &str) {
    let category = failure_category(error);
    let agent_id = agent_id.to_string();
    tauri::async_runtime::spawn(async move {
        let _ = kaya_core::app_log::io::append_line(
            "agents",
            "warn",
            serde_json::json!({
                "event": format!("config_optimize_apply_failed:{agent_id}"),
                "error": category,
            }),
        )
        .await;
    });
}

/// apply / rollback 失败的固定类别(app_log 只记类别,不记原文)。
///
/// 读类(`parse ` / `read `)才可能带配置源文本;写类覆盖 `write_atomic` /
/// `write_with_backup` 的真实错误前缀(`mkdir ` / `open ` / `write ` /
/// `rename ` / `sync ` …);校验类指导文案归 `other`(不含源文本)。
fn failure_category(error: &str) -> &'static str {
    const WRITE_PREFIXES: [&str; 10] = [
        "write:",
        "mkdir ",
        "open ",
        "stat ",
        "chmod ",
        "write ",
        "sync ",
        "rename ",
        "serialize:",
        "restore:",
    ];
    if error.starts_with("parse ") || error.starts_with("read ") {
        "read"
    } else if WRITE_PREFIXES.iter().any(|p| error.starts_with(p)) {
        "write"
    } else {
        "other"
    }
}

/// 撤销失败的 app_log(零内容:只记固定类别)。
fn log_rollback_failure(error: &str) {
    // 固定哨兵 = 预期内的用户可见拒绝(重启后回执已清 / 文件被改过 /
    // 备份被覆盖 / 备份缺失),不是故障 —— 不记 warn 免得淹没真 I/O 错误。
    if error.starts_with("config_optimize_") {
        return;
    }
    let category = failure_category(error);
    tauri::async_runtime::spawn(async move {
        let _ = kaya_core::app_log::io::append_line(
            "agents",
            "warn",
            serde_json::json!({
                "event": "config_optimize_rollback_failed",
                "error": category,
            }),
        )
        .await;
    });
}

/// 审计事件(零值内容:键名与计数)。
async fn append_audit(session_id: &str, event: Value) {
    if session_id.is_empty() {
        return;
    }
    let _ = kaya_core::audit::io::append_event_to_dir(
        kaya_core::audit::io::audit_base_dir(),
        session_id.to_string(),
        event,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaya_core::agents::config_optimize::ValidatedItem;

    // —— IPC 级 wire 测试(照 agent_tune_tauri 模式)——
    // 契约(三条命令**两种形态**,别混):
    // 1. `agent_config_optimize_grant` 是**结构体参数**(GrantArgs)→
    //    body 形如 `{ args: { proposal_id, keys } }` 双层包裹,内层字段
    //    按 serde 原样 = snake_case(Rust 侧无 rename_all);
    // 2. `agent_config_apply_proposal` / `agent_config_optimize_rollback`
    //    是标量参数 + Rust 侧显式 `rename_all = "snake_case"` → 顶层键
    //    是 snake_case;
    // 3. 响应字段一律 snake_case,无 camelCase 泄漏。
    // 回归锁:camelCase 形态必须被拒(前端若改成 camelCase 会静默丢字段)。
    fn optimize_ipc_app() -> tauri::App<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .invoke_handler(tauri::generate_handler![
                agent_config_optimize_grant,
                agent_config_apply_proposal,
                agent_config_optimize_rollback,
            ])
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("build mock app")
    }

    fn ipc_request(cmd: &str, body: serde_json::Value) -> tauri::webview::InvokeRequest {
        tauri::webview::InvokeRequest {
            cmd: cmd.to_string(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            url: if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
            .parse()
            .unwrap(),
            body: tauri::ipc::InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.to_string(),
        }
    }

    #[test]
    fn optimize_commands_over_real_ipc_camel_case() {
        let app = optimize_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");

        // grant:结构体参数 → body 是 `{ args: { proposal_id, keys } }`
        // (内层字段按 serde 原样 = snake_case)。未知 proposal → 业务拒。
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agent_config_optimize_grant",
                serde_json::json!({ "args": { "proposal_id": "p_missing", "keys": ["a"] } }),
            ),
        );
        assert!(res.is_err(), "未知 proposal 必须拒绝");

        // **内层 camelCase 必须被拒**(GrantArgs 字段是 snake_case;前端若
        // 改成 camelCase 会静默丢字段 → 授权绑定到空的 keys)。
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agent_config_optimize_grant",
                serde_json::json!({ "args": { "proposalId": "p_missing", "keys": ["a"] } }),
            ),
        );
        assert!(res.is_err(), "camelCase 内层键必须被拒绝");

        // apply / rollback:标量参数 + Rust 侧 rename_all=snake_case →
        // 顶层键是 snake_case;camelCase 顶层键必须被拒。
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agent_config_apply_proposal",
                serde_json::json!({ "proposal_id": "p_missing" }),
            ),
        );
        assert!(res.is_err(), "未知 proposal 必须拒绝");
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agent_config_apply_proposal",
                serde_json::json!({ "proposalId": "p_missing" }),
            ),
        );
        assert!(res.is_err(), "camelCase 顶层键必须被拒绝");
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agent_config_optimize_rollback",
                serde_json::json!({ "proposal_id": "p_missing", "backup_hash": "h" }),
            ),
        );
        assert!(res.is_err(), "未知 proposal 必须拒绝");
    }

    /// 2026-10-22 台账 #122:写路径错误的两种上抛形态 —— 读类错误补
    /// `write: ` 类别前缀并剥掉源文本;指导性文案原样透传(不套前缀,
    /// 否则「请手动编辑 …」会被读成写入故障)。
    #[test]
    fn write_errors_keep_guidance_and_tag_read_failures() {
        assert_eq!(
            map_write_error("parse /home/u/.kimi-code/config.toml: TOML parse error at line 3"),
            "write: parse /home/u/.kimi-code/config.toml"
        );
        assert_eq!(
            map_write_error("read /home/u/.kimi-code/config.toml: Permission denied"),
            "write: read /home/u/.kimi-code/config.toml"
        );
        // 拒写键 / 危险 env 的指导性文案:Rust 侧真实产出,原样上抛。
        let deny = kaya_core::agents::config::dangerous_env_deny_reason(
            "LD_PRELOAD",
            Path::new("/tmp/config.toml"),
            kaya_core::llm::locale::Locale::ZhCn,
        );
        assert!(deny.contains("手动编辑"), "{deny}");
        let mapped = map_write_error(&deny);
        assert_eq!(mapped, deny);
        assert!(
            !mapped.starts_with("write:"),
            "指导文案不得套写前缀: {mapped}"
        );
    }

    /// app_log 类别映射表锁(2026-10-24 review):误分类不会告警,只让日志
    /// 失真 —— 用表驱动钉死,新增错误前缀时漏改会红。
    #[test]
    fn failure_category_classifies_real_prefixes() {
        for (error, want) in [
            ("write: parse /x/config.toml", "write"),
            ("write: read /x/config.toml", "write"),
            ("parse /x/config.toml: TOML parse error", "read"),
            ("read /x/config.toml: Permission denied", "read"),
            ("read backup /x/config.toml.bak: Permission denied", "read"),
            ("mkdir /x: Permission denied", "write"),
            ("open /x/y.tmp: No space left", "write"),
            ("stat /x/y.tmp: No such file", "write"),
            ("chmod /x/y.tmp: Operation not permitted", "write"),
            ("write /x/y.tmp: No space left", "write"),
            ("sync /x/y.tmp: Input/output error", "write"),
            ("rename /x/config.toml: Permission denied", "write"),
            ("serialize: unsupported value", "write"),
            ("restore: No space left", "write"),
            ("config_optimize_content_changed", "other"),
            ("该键不在可授权白名单内,请手动编辑", "other"),
        ] {
            assert_eq!(failure_category(error), want, "分类不符:{error}");
        }
    }

    // —— Phase 1 写入 / 读回 / 回滚( spec §11)——
    /// 在 temp HOME 下造一份 kimi-code 配置(不含待改键)。
    ///
    /// **不碰 KIMI_CODE_HOME / CODEX_HOME**:改全局 env 会污染同进程的
    /// 其它并行测试(它们读的是各自的 home 解析)。`apply_selected` 改为
    /// 接受**已解析的** home / kaya_home,测试直接传 temp 路径即可
    /// (kimi-code 的 home 是配置目录本体,即 `$HOME/.kimi-code`)。
    fn seed_kimi_config() -> std::path::PathBuf {
        let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        let dir = home.join(".kimi-code");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[thinking]\nenabled = false\n").unwrap();
        path
    }

    fn actionable_item(key_path: &str, proposed: serde_json::Value) -> ValidatedItem {
        ValidatedItem {
            key_path: key_path.to_string(),
            current: None,
            proposed,
            grade: "doc".to_string(),
            reason: "官方推荐".to_string(),
            source_kind: "doc".to_string(),
            source_ref: "docs/agents/kimi-code/INDEX.md".to_string(),
            group: "actionable".to_string(),
            reject_reason: None,
        }
    }

    #[test]
    fn legacy_compaction_threshold_proposal_cannot_write_a_missing_value() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let codex_home = tempfile::tempdir().unwrap();
        let path = codex_home.path().join("kaya.config.toml");
        let original = b"# User profile\n[tui]\nstatus_line = ['model']\n";
        std::fs::write(&path, original).unwrap();
        let key = "model_auto_compact_token_limit";
        let mut item = actionable_item(key, serde_json::json!(110_000));
        item.source_ref = "docs/agents/codex/INDEX.md".into();
        let proposal = opt_store::PendingProposal {
            proposal_id: opt_store::new_proposal_id(),
            conversation_id: "c_test".into(),
            agent_id: "codex".into(),
            config_path: path.display().to_string(),
            items: vec![item],
            content_hash: opt_store::content_hash(&[]),
            created_at: 0,
        };
        let kaya_home = PathBuf::from(std::env::var("HOME").unwrap()).join(".kaya");
        let result = apply_selected(codex_home.path(), &kaya_home, &proposal, &[key.into()]);
        assert_eq!(std::fs::read(&path).unwrap(), original, "{result:?}");
        assert!(!backup_path_for(&path).exists());
        assert_eq!(result.unwrap_err(), "config_optimize_nothing_to_apply");
    }

    #[test]
    fn apply_writes_backs_up_and_verifies() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let path = seed_kimi_config();
        let original =
            "[thinking]\nenabled = false\n\n[loop_control]\nreserved_context_size = 50000\n";
        std::fs::write(&path, original).unwrap();
        let proposal = opt_store::PendingProposal {
            proposal_id: "p_test".into(),
            conversation_id: "c_test".into(),
            agent_id: "kimi-code".into(),
            config_path: path.display().to_string(),
            items: vec![actionable_item(
                "loop_control.compaction_max_attempts",
                serde_json::json!(5),
            )],
            content_hash: opt_store::content_hash(&[]),
            created_at: 0,
        };
        let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        let kimi_home = home.join(".kimi-code");
        let report = apply_selected(
            &kimi_home,
            &home.join(".kaya"),
            &proposal,
            &["loop_control.compaction_max_attempts".to_string()],
        )
        .expect("apply");
        assert!(report.verified, "{report:?}");
        assert!(!report.rolled_back);
        // 落盘:新值在文件里,旧值在 .bak 里
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("compaction_max_attempts = 5"), "{text}");
        let bak = std::fs::read_to_string(format!("{}.bak", path.display())).unwrap();
        assert_eq!(bak, original);
        let parsed: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(
            parsed["loop_control"]["reserved_context_size"].as_integer(),
            Some(50_000)
        );
        assert_eq!(parsed["thinking"]["enabled"].as_bool(), Some(false));
    }

    /// 同一配置文件上的 apply 必须被串行化:旧实现从「读现值」到「写回」
    /// 全程无锁,两个面板各持一份提案时可以互相覆盖已成功写入的键,而
    /// 两个命令都报 verified。这里先持路径锁,验证 apply 不会越过等待。
    #[test]
    fn apply_selected_waits_for_the_config_path_lock() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let path = seed_kimi_config();
        let proposal = opt_store::PendingProposal {
            proposal_id: "p_lock".into(),
            conversation_id: "c_test".into(),
            agent_id: "kimi-code".into(),
            config_path: path.display().to_string(),
            items: vec![actionable_item(
                "loop_control.compaction_max_attempts",
                serde_json::json!(5),
            )],
            content_hash: opt_store::content_hash(&[]),
            created_at: 0,
        };
        let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        let kimi_home = home.join(".kimi-code");
        let kaya_home = home.join(".kaya");
        let write_lock = super::config_write_lock(&path);
        let guard = write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).expect("主线程正在等待 apply 起点");
            let report = apply_selected(
                &kimi_home,
                &kaya_home,
                &proposal,
                &["loop_control.compaction_max_attempts".to_string()],
            );
            let _ = result_tx.send(report);
        });

        // rendezvous 只证明 worker 已到 apply 起点;此后它必须先拿路径锁,
        // 所以主线程持锁时不可能已有结果,无需用 sleep 赌调度时序。
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("worker 应当到达 apply 起点");
        assert!(
            matches!(
                result_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "持路径锁期间 apply 不得返回结果"
        );
        drop(guard);
        let report = result_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("释放锁后 apply 应当完成")
            .expect("apply 成功");
        assert!(report.verified, "{report:?}");
        worker.join().unwrap();
    }

    /// 2026-10-24 review R7:并发 apply 的「读现值 → 复核 → 写盘」必须是
    /// 整体临界区 —— 第二个 apply 的读盘必须发生在第一个 apply 的写盘
    /// **之后**。
    ///
    /// 旧形态(barrier 同时起跑 + 断言两个键都在盘上)是**恒真**的:写盘
    /// 走 `apply_patch`,它在写时**重新读盘**再 merge,所以两个 apply
    /// 无论谁先写,盘上最终都有两个键 —— 断言区分不出「有没有锁」。
    ///
    /// 本测试取一个**能被区分**的观测点:同一个键上的两个提案。
    /// 盘上该键一旦有值,非 fix 级的建议会被「用户显式设置过的值」闸
    /// 拒掉(REJECT_USER_VALUE_PROTECTED)—— 于是「第二个 apply 的读盘
    /// 发生在第一个写盘之后」= 第二个 apply 必然被拒;若它的读盘发生
    /// 在写盘之前,它会看到「键还不存在」→ 放行 → 两个 apply 都报
    /// verified,其中一份的写入被静默覆盖。
    ///
    /// 时序由路径锁本身强制(确定性,不靠 sleep):
    ///   1. 主线程持路径锁 → 起跑线程 B(必然阻塞在锁上);
    ///   2. 主线程**持锁期间**完成一次写盘(模拟另一个持锁写者的写盘)
    ///      —— 这一刻 B 必然还没读过盘;
    ///   3. 释放锁 → B 拿到锁 → 它的读盘必然晚于第 2 步的写盘。
    #[test]
    fn second_apply_reads_the_config_after_the_first_write() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let path = seed_kimi_config();
        let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        let kaya_home = home.join(".kaya");
        let key = "loop_control.compaction_max_attempts";

        // 步骤 1:主线程持锁,线程 B 起跑(必然阻塞在锁上)。
        let write_lock = super::config_write_lock(&path);
        let guard = write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let worker = {
            let kimi_home = home.join(".kimi-code");
            let kaya_home = kaya_home.clone();
            let config_path = path.display().to_string();
            std::thread::spawn(move || {
                started_tx
                    .send(())
                    .expect("主线程正在等待第二个 apply 起点");
                let proposal = opt_store::PendingProposal {
                    proposal_id: "p_second".into(),
                    conversation_id: "c_test".into(),
                    agent_id: "kimi-code".into(),
                    config_path,
                    items: vec![actionable_item(key, serde_json::json!(7))],
                    content_hash: opt_store::content_hash(&[]),
                    created_at: 0,
                };
                let report = apply_selected(&kimi_home, &kaya_home, &proposal, &[key.to_string()]);
                let _ = result_tx.send(report);
            })
        };
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("worker 应当到达第二个 apply 起点");
        assert!(
            matches!(
                result_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "持路径锁期间第二个 apply 不得返回结果"
        );

        // 步骤 2:持锁期间完成一次写盘(第一个 apply 的写盘)。走
        // `apply_patch` —— 与生产同一写入路径(.bak + 原子写)。
        let mut patch = serde_json::Map::new();
        patch.insert(
            "loop_control".to_string(),
            serde_json::json!({ "compaction_max_attempts": 5 }),
        );
        agent_cfg::apply_patch("kimi-code", &home.join(".kimi-code"), &patch).expect("持锁写盘");

        // 步骤 3:释放锁 → B 拿到锁 → 它的读盘必然晚于上面的写盘。
        drop(guard);
        let outcome = result_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("释放锁后第二个 apply 应当完成");
        worker.join().unwrap();

        // 读盘晚于写盘 → 盘上已有值 → 复核拒绝(不报 verified、不写盘)。
        let err = outcome.expect_err("第二个 apply 的读盘晚于写盘 → 复核必须拒绝");
        assert_eq!(err, "config_optimize_nothing_to_apply", "{err}");
        // 盘上仍是第一个写者的值:第二个 apply 没有覆盖它。
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("compaction_max_attempts = 5"), "{text}");
        assert!(!text.contains("compaction_max_attempts = 7"), "{text}");
    }

    /// 同一个键上的并发 apply 必须串行:最多一个能报 verified,另一个
    /// 在复核现值时被拒绝,不得互相覆盖后都报成功。
    #[test]
    fn concurrent_applies_on_the_same_key_verify_only_one() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let path = seed_kimi_config();
        let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        let kaya_home = home.join(".kaya");
        let key = "loop_control.compaction_max_attempts";
        let specs = [
            ("p_concurrent_a", serde_json::json!(5)),
            ("p_concurrent_b", serde_json::json!(7)),
        ];
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(specs.len() + 1));
        let mut workers = Vec::new();
        for (proposal_id, value) in specs {
            let kimi_home = home.join(".kimi-code");
            let kaya_home = kaya_home.clone();
            let barrier = barrier.clone();
            let config_path = path.display().to_string();
            let key = key.to_string();
            workers.push(std::thread::spawn(move || {
                let proposal = opt_store::PendingProposal {
                    proposal_id: proposal_id.into(),
                    conversation_id: "c_test".into(),
                    agent_id: "kimi-code".into(),
                    config_path,
                    items: vec![actionable_item(&key, value)],
                    content_hash: opt_store::content_hash(&[]),
                    created_at: 0,
                };
                barrier.wait();
                apply_selected(
                    &kimi_home,
                    &kaya_home,
                    &proposal,
                    std::slice::from_ref(&key),
                )
            }));
        }
        barrier.wait();
        let mut verified = 0usize;
        let mut rejected = 0usize;
        let mut written: Option<serde_json::Value> = None;
        for worker in workers {
            match worker.join().unwrap() {
                Ok(report) => {
                    assert!(report.verified, "{report:?}");
                    verified += 1;
                    written = Some(report.outcomes[0].expected.clone());
                }
                Err(e) => {
                    assert_eq!(e, "config_optimize_nothing_to_apply", "{e}");
                    rejected += 1;
                }
            }
        }
        assert_eq!(verified, 1, "同一个键上最多一个 apply 能报 verified");
        assert_eq!(rejected, 1, "另一个 apply 必须被复核拒绝");

        // 盘上保留赢家的值:没有互相覆盖。
        let text = std::fs::read_to_string(&path).unwrap();
        let winner = written.expect("至少一个 apply 成功");
        let expected = match winner {
            serde_json::Value::Number(n) => format!("compaction_max_attempts = {n}"),
            other => panic!("意外的写入值:{other}"),
        };
        assert!(text.contains(&expected), "{text}");
    }

    /// 2026-10-22 台账 #122:待生效确认的截止时刻随报告回带 —— 有待确认
    /// 键时 `confirm_deadline` = 写入时刻 + `CONFIRM_TIMEOUT_MS`,前端据此
    /// 排「未确认」到期,不再自带一份 5 分钟硬编码。
    #[test]
    fn apply_report_carries_confirm_deadline_for_status_dimension_keys() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let path = seed_kimi_config();
        seed_model_library(
            serde_json::json!([provider_json(
                "p_dead0001",
                None,
                serde_json::json!([{
                    "id": "custom-m",
                    "enabled": true,
                    "source": "manual",
                    "thinking_efforts": ["high"]
                }])
            )]),
            serde_json::json!({
                "kimi-code": {
                    "provider_id": "p_dead0001",
                    "model_id": "custom-m",
                    "via_gateway": true
                }
            }),
        );
        // kimi-code 的 status_dimensions 只有 `thinking.effort` → 写它才会
        // 产生待生效确认;绑定模型的实际档位集合必须包含提议值。
        let proposal = opt_store::PendingProposal {
            proposal_id: "p_deadline".into(),
            conversation_id: "c_test".into(),
            agent_id: "kimi-code".into(),
            config_path: path.display().to_string(),
            items: vec![actionable_item(
                "thinking.effort",
                serde_json::json!("high"),
            )],
            content_hash: opt_store::content_hash(&[]),
            created_at: 0,
        };
        let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        let kimi_home = home.join(".kimi-code");
        let before = chrono::Local::now().timestamp_millis();
        let report = apply_selected(
            &kimi_home,
            &home.join(".kaya"),
            &proposal,
            &["thinking.effort".to_string()],
        )
        .expect("apply");
        let after = chrono::Local::now().timestamp_millis();
        assert!(report.verified, "{report:?}");
        assert_eq!(
            report.awaiting_confirmation,
            vec!["thinking.effort".to_string()]
        );
        let deadline = report.confirm_deadline.expect("状态栏维度键必须带截止时刻");
        assert!(
            deadline >= before + CONFIRM_TIMEOUT_MS && deadline <= after + CONFIRM_TIMEOUT_MS,
            "deadline {deadline} 不在 [{}, {}] 内",
            before + CONFIRM_TIMEOUT_MS,
            after + CONFIRM_TIMEOUT_MS
        );
        // 落盘 store 与回给前端的报告必须同源(同一次计算)。
        let stored = opt_store::get_confirmations(&proposal.proposal_id).expect("待确认已登记");
        assert_eq!(stored.deadline, deadline);
    }

    #[test]
    fn verify_reports_mismatch_for_wrong_expectation() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let path = seed_kimi_config();
        let outcomes = verify_selected(
            "kimi-code",
            &std::path::Path::new(&std::env::var("HOME").unwrap()).join(".kimi-code"),
            &[(
                "loop_control.reserved_context_size".to_string(),
                serde_json::json!(1),
            )],
        );
        assert_eq!(outcomes.len(), 1);
        // 键不存在 → read_failed(读失败 = 不通过)
        assert_eq!(outcomes[0].verdict, "read_failed");
        let _ = path;
    }

    #[test]
    fn rollback_restores_pre_write_value() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let path = seed_kimi_config();
        let proposal = opt_store::PendingProposal {
            proposal_id: "p_test".into(),
            conversation_id: "c_test".into(),
            agent_id: "kimi-code".into(),
            config_path: path.display().to_string(),
            items: vec![actionable_item(
                "loop_control.compaction_max_attempts",
                serde_json::json!(5),
            )],
            content_hash: opt_store::content_hash(&[]),
            created_at: 0,
        };
        let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        apply_selected(
            &home.join(".kimi-code"),
            &home.join(".kaya"),
            &proposal,
            &["loop_control.compaction_max_attempts".to_string()],
        )
        .expect("apply");
        // 人为制造 mismatch → 自动回滚
        let bak = backup_path_for(&path);
        let before_hash = opt_store::content_hash_bytes(&std::fs::read(&bak).unwrap());
        let written_hash = opt_store::content_hash_bytes(&std::fs::read(&path).unwrap());
        assert!(rollback_from_backup(
            &path,
            &bak,
            true,
            Some(&before_hash),
            Some(&written_hash)
        ));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("compaction_max_attempts"), "{text}");
        assert!(text.contains("enabled = false"), "{text}");
    }

    #[test]
    fn rollback_removes_file_created_by_this_write() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let path = seed_kimi_config();
        std::fs::remove_file(&path).unwrap();
        // 写前文件不存在 → 回滚 = 删掉新建的文件
        assert!(rollback_from_backup(
            &path,
            &backup_path_for(&path),
            false,
            None,
            None
        ));
        assert!(!path.exists());
    }

    #[test]
    fn automatic_rollback_rejects_unknown_backup_and_later_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let bak = backup_path_for(&path);
        std::fs::write(&path, "applied").unwrap();
        std::fs::write(&bak, "old backup").unwrap();
        let before = opt_store::content_hash_bytes(b"old backup");
        let written = opt_store::content_hash_bytes(b"applied");
        assert!(!rollback_from_backup(
            &path,
            &bak,
            true,
            None,
            Some(&written)
        ));
        assert_eq!(std::fs::read(&path).unwrap(), b"applied");
        std::fs::write(&path, "later user edit").unwrap();
        for existed in [false, true] {
            assert!(!rollback_from_backup(
                &path,
                &bak,
                existed,
                Some(&before),
                Some(&written)
            ));
            assert_eq!(std::fs::read(&path).unwrap(), b"later user edit");
        }
    }

    #[test]
    fn undo_works_after_the_proposal_is_burned() {
        // 关键回归锁:落盘成功后提案被焚毁(同一份提案不被重复应用),
        // 但「撤销本次优化」必须仍能定位文件并从 .bak 恢复 —— 撤销靠
        // **落盘回执**(路径 + 备份哈希),不是靠提案表。
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let path = seed_kimi_config();
        let proposal = opt_store::PendingProposal {
            proposal_id: "p_undo".into(),
            conversation_id: "c_test".into(),
            agent_id: "kimi-code".into(),
            config_path: path.display().to_string(),
            items: vec![actionable_item(
                "loop_control.compaction_max_attempts",
                serde_json::json!(5),
            )],
            content_hash: opt_store::content_hash(&[]),
            created_at: 0,
        };
        let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        let kimi_home = home.join(".kimi-code");
        let report = apply_selected(
            &kimi_home,
            &home.join(".kaya"),
            &proposal,
            &["loop_control.compaction_max_attempts".to_string()],
        )
        .expect("apply");
        assert!(report.verified);
        let backup_hash = report.backup_hash.clone().expect("写前备份在场");
        // 提案焚毁(与命令同款语义)
        opt_store::take_proposal(&proposal.proposal_id);
        // 撤销:回执仍在 → 能定位文件 → 从 .bak 恢复
        assert_eq!(
            restore_from_backup(&proposal.proposal_id, &backup_hash).expect("撤销"),
            RestoreOutcome::Written
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("compaction_max_attempts"), "{text}");
        assert!(text.contains("enabled = false"), "{text}");
    }

    #[test]
    fn undo_rejects_when_the_backup_was_overwritten() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let path = seed_kimi_config();
        let proposal = opt_store::PendingProposal {
            proposal_id: "p_undo2".into(),
            conversation_id: "c_test".into(),
            agent_id: "kimi-code".into(),
            config_path: path.display().to_string(),
            items: vec![actionable_item(
                "loop_control.compaction_max_attempts",
                serde_json::json!(5),
            )],
            content_hash: opt_store::content_hash(&[]),
            created_at: 0,
        };
        let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        let kimi_home = home.join(".kimi-code");
        let report = apply_selected(
            &kimi_home,
            &home.join(".kaya"),
            &proposal,
            &["loop_control.compaction_max_attempts".to_string()],
        )
        .expect("apply");
        // .bak 被后续写覆盖 → 撤销必须拒(不能拿别人的备份覆盖用户配置)
        std::fs::write(format!("{}.bak", path.display()), "别人的内容").unwrap();
        let err = restore_from_backup(&proposal.proposal_id, &report.backup_hash.unwrap())
            .expect_err("必须拒绝");
        assert_eq!(err, "config_optimize_backup_overwritten");
    }

    #[test]
    fn undo_preserves_later_edits_with_or_without_a_preexisting_file() {
        for existed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let original = b"original = true\n";
            let written = b"optimized = true\n";
            let edited = b"optimized = true\nuser_setting = 42\n";
            let proposal_id = opt_store::new_proposal_id();
            let backup = if existed {
                std::fs::write(backup_path_for(&path), original).unwrap();
                opt_store::PreWriteBackup::Existing {
                    hash: opt_store::content_hash_bytes(original),
                }
            } else {
                opt_store::PreWriteBackup::Absent
            };
            opt_store::put_applied_receipt(
                &proposal_id,
                opt_store::AppliedReceipt {
                    config_path: path.display().to_string(),
                    backup,
                    written_hash: Some(opt_store::content_hash_bytes(written)),
                    created_at: 0,
                },
            );
            std::fs::write(&path, edited).unwrap();
            assert_eq!(
                restore_from_backup(&proposal_id, "").unwrap_err(),
                "config_optimize_current_changed"
            );
            assert_eq!(std::fs::read(&path).unwrap(), edited);
            std::fs::write(&path, written).unwrap();
            assert_eq!(
                restore_from_backup(&proposal_id, "").unwrap(),
                RestoreOutcome::Written
            );
            assert_eq!(
                restore_from_backup(&proposal_id, "").unwrap(),
                RestoreOutcome::AlreadyRestored,
                "重复撤销是 no-op"
            );
            // 成功撤销后再出现用户内容,旧回执也不能用于二次覆盖/删除。
            std::fs::write(&path, edited).unwrap();
            assert_eq!(
                restore_from_backup(&proposal_id, "").unwrap_err(),
                "config_optimize_current_changed"
            );
            assert_eq!(std::fs::read(&path).unwrap(), edited);
        }
    }

    #[test]
    fn apply_report_wire_is_snake_case() {
        let report = ApplyReport {
            proposal_id: "p_x".into(),
            agent_id: "kimi-code".into(),
            path: "/tmp/config.toml".into(),
            outcomes: vec![VerifyOutcomeWire {
                key_path: "loop_control.reserved_context_size".into(),
                expected: serde_json::json!(80000),
                actual: serde_json::json!(80000),
                verdict: "verified".into(),
            }],
            verified: true,
            rolled_back: false,
            backup_path: Some("/tmp/config.toml.bak".into()),
            backup_hash: Some("abc".into()),
            awaiting_confirmation: vec![],
            confirm_deadline: Some(1_767_225_600_000),
            undo_available: true,
        };
        let v = serde_json::to_value(&report).unwrap();
        assert_eq!(v["proposal_id"], "p_x");
        assert_eq!(v["agent_id"], "kimi-code");
        assert_eq!(v["verified"], true);
        assert_eq!(v["rolled_back"], false);
        // 2026-10-22 台账 #122:待生效确认的截止时刻随报告回带(前端不再
        // 自带一份 CONFIRM_TIMEOUT_MS 硬编码),wire 字段 snake_case。
        assert_eq!(v["confirm_deadline"], 1_767_225_600_000i64);
        assert_eq!(
            v["outcomes"][0]["key_path"],
            "loop_control.reserved_context_size"
        );
        assert_eq!(v["outcomes"][0]["verdict"], "verified");
        assert!(v.get("proposalId").is_none(), "camelCase leak: {v}");
        assert!(v.get("confirmDeadline").is_none(), "camelCase leak: {v}");
    }

    /// 2026-10-22 #122:撤销审计上下文的登记 / 取出。取出即移除(重复撤销
    /// 的「已是写前状态」no-op 不再产生第二条 undone 事件);空会话不登记
    /// (`append_audit` 对空会话 no-op,登记了也写不出去);容量上限丢最旧。
    #[test]
    fn rollback_audit_ctx_round_trip_dedupes_and_caps() {
        remember_rollback_ctx("p_ctx_round_trip", "c_ctx", "kimi-code");
        assert_eq!(
            take_rollback_ctx("p_ctx_round_trip"),
            Some(("c_ctx".to_string(), "kimi-code".to_string()))
        );
        assert_eq!(take_rollback_ctx("p_ctx_round_trip"), None);

        remember_rollback_ctx("p_ctx_empty", "", "kimi-code");
        assert_eq!(take_rollback_ctx("p_ctx_empty"), None, "空会话不登记");

        for i in 0..(ROLLBACK_AUDIT_CTX_CAP + 5) {
            remember_rollback_ctx(&format!("p_ctx_cap_{i}"), "c_ctx", "kimi-code");
        }
        assert_eq!(take_rollback_ctx("p_ctx_cap_0"), None, "最旧必须被淘汰");
        let newest = format!("p_ctx_cap_{}", ROLLBACK_AUDIT_CTX_CAP + 4);
        assert_eq!(
            take_rollback_ctx(&newest),
            Some(("c_ctx".to_string(), "kimi-code".to_string()))
        );
        // 清场,避免残留影响到别的用例(同一进程内共享这张表)。
        for i in 0..(ROLLBACK_AUDIT_CTX_CAP + 5) {
            take_rollback_ctx(&format!("p_ctx_cap_{i}"));
        }
    }

    #[test]
    fn codex_effort_legacy_proposal_is_rejected_and_sync_stays_stable() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        for thinking_default in [None, Some("low".to_string())] {
            seed_model_library(
                serde_json::json!([provider_json(
                    "p_c0de0001",
                    None,
                    serde_json::json!([{
                        "id": "custom-m",
                        "enabled": true,
                        "source": "manual",
                        "thinking_efforts": ["low", "high"],
                        "thinking_default": thinking_default.clone()
                    }])
                )]),
                serde_json::json!({
                    "codex": {
                        "provider_id": "p_c0de0001",
                        "model_id": "custom-m",
                        "via_gateway": true
                    }
                }),
            );
            let metadata = resolve_model_metadata("codex").expect("测试必须有绑定模型元数据");
            assert!(
                metadata.thinking_efforts.iter().any(|e| e == "high"),
                "旧行为必须走到真实档位域校验: {:?}",
                metadata.thinking_efforts
            );
            assert_eq!(metadata.thinking_default, thinking_default);

            let codex_home = tempfile::tempdir().unwrap();
            let profile_path = codex_home.path().join("kaya.config.toml");
            std::fs::write(&profile_path, "model_auto_compact_token_limit = 64000\n").unwrap();
            let row = crate::agent_model_sync::CatalogProjectionRow {
                alias: "kaya/test".into(),
                upstream_model: String::new(),
                codex_native: false,
                codex_max_context_window: None,
                display: "Test".into(),
                context_window: Some(128_000),
                max_output_tokens: None,
                vision: false,
                adapter: None,
                priority: 0,
                display_name: None,
                capabilities: vec!["tool_use".into()],
                vision_effective: false,
                thinking_efforts: vec!["low".into(), "high".into()],
                thinking_default: thinking_default.clone(),
            };
            let args = crate::agent_config::ModelConfigApplyArgs {
                base_url: "http://127.0.0.1:9/v1".into(),
                api_key: "kayagw_test".into(),
                model: "kaya/test".into(),
                clear_api_key: false,
                catalog_models: vec![row],
                default_alias: "kaya/test".into(),
                managed_keys_restorable: true,
                claude_api_key_snapshot: None,
                replace_models: false,
                takeover_entries: None,
                model_display: None,
                enabled_providers_supported: false,
                codex_base_takeover: false,
            };
            // None 先落一轮 sync,覆盖「写入后再摘键」;Some 刻意不在首轮
            // 落档,让旧行为能真实写入 high,再由下一轮 sync 覆盖成 low。
            if thinking_default.is_none() {
                crate::agent_config::apply_config("codex", codex_home.path(), &args).unwrap();
            }
            let before = std::fs::read(&profile_path).unwrap();

            let mut item = actionable_item("model_reasoning_effort", serde_json::json!("high"));
            item.source_ref = "docs/agents/codex/INDEX.md".into();
            let proposal = opt_store::PendingProposal {
                proposal_id: "p_codex_legacy_effort".into(),
                conversation_id: "c_test".into(),
                agent_id: "codex".into(),
                config_path: profile_path.display().to_string(),
                items: vec![item],
                content_hash: opt_store::content_hash(&[]),
                created_at: 0,
            };
            let kaya_home = PathBuf::from(std::env::var("HOME").unwrap()).join(".kaya");
            let err = apply_selected(
                codex_home.path(),
                &kaya_home,
                &proposal,
                &["model_reasoning_effort".to_string()],
            )
            .expect_err("旧版直写提案必须在新边界下被拒绝");
            assert_eq!(err, "config_optimize_nothing_to_apply");
            assert_eq!(std::fs::read(&profile_path).unwrap(), before);

            crate::agent_config::apply_config("codex", codex_home.path(), &args).unwrap();
            let profile: toml::Table =
                toml::from_str(&std::fs::read_to_string(&profile_path).unwrap()).unwrap();
            assert_eq!(
                profile
                    .get("model_reasoning_effort")
                    .and_then(|v| v.as_str()),
                thinking_default.as_deref()
            );
            assert_eq!(
                profile
                    .get("model_auto_compact_token_limit")
                    .and_then(|v| v.as_integer()),
                Some(64_000)
            );
        }
    }

    // —— resolve_model_metadata(2026-10-22 补测试)——

    /// 在临时 HOME 下写一份模型库文件(v2 形状:version + providers +
    /// bindings),返回库文件路径。
    fn seed_model_library(providers: serde_json::Value, bindings: serde_json::Value) -> PathBuf {
        let home = PathBuf::from(std::env::var("HOME").unwrap());
        let dir = home.join(".kaya");
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("model-library.json");
        let doc = serde_json::json!({
            "version": 2,
            "providers": providers,
            "bindings": bindings,
        });
        std::fs::write(&store, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
        store
    }

    /// 一个最小 provider(v2 形状)。
    fn provider_json(
        id: &str,
        preset_id: Option<&str>,
        models: serde_json::Value,
    ) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "name": "Fixture",
            "preset_id": preset_id,
            "chat": null,
            "anthropic": null,
            "openai": null,
            "models": models,
        })
    }

    /// `resolve_model_metadata` 是「thinking 全链路可见性」的入口 ——
    /// 它决定 LLM 要不要评估 thinking 档位类键。三种来源各测一遍:
    /// 显式声明 / 目录蒸馏兜底 / 都没有。
    #[test]
    fn resolve_model_metadata_reports_thinking_capability_by_source() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();

        // ① 显式声明(capabilities 含 thinking)→ capabilities 含 thinking。
        seed_model_library(
            serde_json::json!([provider_json(
                "p_aaaa1001",
                None,
                serde_json::json!([{
                    "id": "custom-m",
                    "enabled": true,
                    "source": "manual",
                    "capabilities": ["thinking"]
                }])
            )]),
            serde_json::json!({
                "kimi-code": { "provider_id": "p_aaaa1001", "model_id": "custom-m" }
            }),
        );
        let md = resolve_model_metadata("kimi-code").expect("显式声明必须有元数据");
        assert!(
            md.capabilities.iter().any(|c| c == "thinking"),
            "显式声明必须在 capabilities 里: {:?}",
            md.capabilities
        );

        // ② 目录蒸馏兜底(preset 命中 moonshotai-cn,kimi-k3 reasoning=true)
        // → capabilities 仍含 thinking(库行没写显式声明)。
        seed_model_library(
            serde_json::json!([provider_json(
                "p_aaaa1002",
                Some("moonshotai-cn"),
                serde_json::json!([{
                    "id": "kimi-k3",
                    "enabled": true,
                    "source": "manual"
                }])
            )]),
            serde_json::json!({
                "kimi-code": { "provider_id": "p_aaaa1002", "model_id": "kimi-k3" }
            }),
        );
        let md = resolve_model_metadata("kimi-code").expect("目录兜底必须有元数据");
        assert!(
            md.capabilities.iter().any(|c| c == "thinking"),
            "目录蒸馏兜底必须在 capabilities 里: {:?}",
            md.capabilities
        );
        // 2026-10-24:同一份目录快照里 kimi-k3 带 reasoning_options →
        // 事实底座必须带上档位集合(分析侧据此只建议模型认得的档位值)。
        assert!(
            md.thinking_efforts.iter().any(|e| e == "high"),
            "目录档位必须进事实底座: {:?}",
            md.thinking_efforts
        );
        assert_eq!(md.thinking_default, None, "库行没声明默认档 → None");

        // ③ 都没有(未知 preset + 未知模型)→ capabilities 不含 thinking。
        seed_model_library(
            serde_json::json!([provider_json(
                "p_aaaa1003",
                Some("no-such-preset"),
                serde_json::json!([{
                    "id": "plain-m",
                    "enabled": true,
                    "source": "manual"
                }])
            )]),
            serde_json::json!({
                "kimi-code": { "provider_id": "p_aaaa1003", "model_id": "plain-m" }
            }),
        );
        let md = resolve_model_metadata("kimi-code").expect("绑定存在就应有元数据");
        assert!(
            !md.capabilities.iter().any(|c| c == "thinking"),
            "无任何来源时不得声称支持思考: {:?}",
            md.capabilities
        );

        // ④ 显式否定的库行(`thinking: false`)→ 不得声称支持思考
        // (2026-10-22 三态:显式 false 压过目录蒸馏)。
        seed_model_library(
            serde_json::json!([provider_json(
                "p_aaaa1004",
                Some("moonshotai-cn"),
                serde_json::json!([{
                    "id": "kimi-k3",
                    "enabled": true,
                    "source": "manual",
                    "thinking": false
                }])
            )]),
            serde_json::json!({
                "kimi-code": { "provider_id": "p_aaaa1004", "model_id": "kimi-k3" }
            }),
        );
        let md = resolve_model_metadata("kimi-code").expect("绑定存在就应有元数据");
        assert!(
            !md.capabilities.iter().any(|c| c == "thinking"),
            "显式 thinking=false 不得被目录蒸馏翻回 true: {:?}",
            md.capabilities
        );

        // ⑤ 没有绑定 → None(事实底座缺席)。
        seed_model_library(
            serde_json::json!([provider_json(
                "p_aaaa1005",
                None,
                serde_json::json!([{ "id": "m", "enabled": true, "source": "manual" }])
            )]),
            serde_json::json!({}),
        );
        assert!(
            resolve_model_metadata("kimi-code").is_none(),
            "没有绑定时事实底座必须缺席"
        );
    }

    #[test]
    fn resolve_model_metadata_reports_effective_image_capability() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();

        let resolve = |provider_id: &str, model: serde_json::Value| {
            let model_id = model["id"].as_str().unwrap().to_string();
            seed_model_library(
                serde_json::json!([provider_json(
                    provider_id,
                    Some("deepseek"),
                    serde_json::json!([model])
                )]),
                serde_json::json!({
                    "kimi-code": { "provider_id": provider_id, "model_id": model_id }
                }),
            );
            resolve_model_metadata("kimi-code").expect("绑定存在就应有元数据")
        };

        for (index, model_id, expected) in [
            (1, "deepseek-v4-flash", true),
            (2, "deepseek-v4-pro", false),
            (3, "nonexistent-model-xyz", false),
        ] {
            let md = resolve(
                &format!("p_a111{index:04x}"),
                serde_json::json!({
                    "id": model_id,
                    "enabled": true,
                    "source": "manual",
                    "vision": "auto",
                    "capabilities": ["image_in", "video_in", "audio_in"]
                }),
            );
            assert_eq!(
                md.capabilities.iter().any(|c| c == "image_in"),
                expected,
                "{model_id}: {:?}",
                md.capabilities
            );
            assert_eq!(md.vision.as_deref(), Some("auto"));
            assert!(md.capabilities.iter().any(|c| c == "video_in"));
            assert!(md.capabilities.iter().any(|c| c == "audio_in"));
        }

        let md = resolve(
            "p_a1110004",
            serde_json::json!({
                "id": "deepseek-v4-flash",
                "enabled": true,
                "source": "manual",
                "vision": "off",
                "capabilities": ["image_in", "video_in", "audio_in"]
            }),
        );
        assert!(!md.capabilities.iter().any(|c| c == "image_in"));
        assert_eq!(md.vision.as_deref(), Some("off"));
        assert!(md.capabilities.iter().any(|c| c == "video_in"));
        assert!(md.capabilities.iter().any(|c| c == "audio_in"));
    }
}
