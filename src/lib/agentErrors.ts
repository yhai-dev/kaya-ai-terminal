// 2026-10-06(Agent 管理中心 review P1-1):Rust 侧用户可见错误的
// sentinel → i18n 文案映射。Rust 只携带结构化事实(`agents_timeout:
// install:10`),措辞与语言归前端;未识别的错误原样返回(技术细节
// 如 "exit code: 1" 仍直显)。sentinel 清单与 Rust 侧一一对应:
// - agents_tauri.rs:agents_task_busy / agents_task_start_failed / agents_no_home /
//   agents_unknown_agent:<id> / agents_no_method:<verb> /
//   agents_no_repair_method / agents_timeout:<verb>:<minutes> /
//   agents_attempts_failed:<verb>:<count>:<details>
// - model_library.rs:model_agent_unsupported:<id> / model_agent_not_bound /
//   (2026-10-16 供应商分层 Task 6 起,v1 `model_entry_*` 一族整体改名
//   为 `model_provider_*`)
//   model_provider_not_found:<id> / model_provider_no_endpoint:<protocol> /
//   model_provider_wire_not_responses /
//   model_provider_duplicate_base_urls / model_provider_key_unverifiable /
//   model_provider_duplicate_legacy_entry_id:<id> /
//   model_provider_name_empty / model_provider_id_invalid:<id> /
//   model_provider_wire_invalid:<value> / model_provider_thinking_invalid:<value> /
//   model_provider_vision_invalid:<value> / model_provider_auth_kind_invalid:<value> /
//   model_provider_endpoint_incomplete:<protocol>:base_url /
//   model_provider_empty /
//   model_provider_invalid_base_url:<protocol> /
//   model_provider_model_id_empty / model_provider_duplicate_model:<id> /
//   model_provider_model_protocol_invalid:<protocol> /
//   model_provider_model_not_found:<id> / model_provider_model_disabled:<id> /
//   model_provider_model_protocol:<id>
//   (2026-11-21 Responses→Chat)model_provider_responses_via_chat_unavailable
// - kaya-core agents/overrides.rs:agent_override_name_empty /
//   agent_override_name_separator:<name> / agent_override_name_too_long:<name>
// - agent_config.rs(codex catalog 收敛警告,2026-10-07 review R1):
//   agent_model_catalog_warning:<no_binary|run_failed|not_json|no_donor|
//   serialize_failed> / agent_model_catalog_warning:write_failed:<path>
// - agent_model_sync.rs(2026-10-14 模型网关复审 Important-5;严格边界改名):
//   gateway_no_key_revoked:<agent_id>(网关启用但绑定条目无 key → 撤除 kaya 配置)
// - agent_model_sync.rs(2026-10-15,Phase A G3 写后读回校验):
//   verify_failed:<agent_id>(apply 重试一次仍不一致 / Revoke 撤除不干净)
// - gateway_tauri.rs(2026-10-15 发版 review round-1 C1,owner 互斥
//   fail-closed):gateway_owner_blocked:<variant>
// - Phase 3 Task 5(2026-10-17,Chat 统一 resolver):
//   provider_chat.rs:model_provider_chat_no_endpoint:<provider_id> /
//   model_provider_chat_model_unavailable:<provider_id>:<model_id>
// - Phase 3 Task 4(2026-10-17,OAuth 凭据链):
//   model_library.rs:model_provider_oauth_unsupported:<provider_id> /
//   provider_auth.rs:model_provider_no_api_key:<provider_id> /
//   oauth_not_logged_in / oauth_expired / oauth_not_startable /
//   oauth_provider_not_oauth / oauth_logout_failed /
//   oauth_token_persist_failed /
//   kaya-core oauth::device_code:oauth_begin_failed / oauth_poll_failed /
//   oauth_poll_denied / oauth_poll_expired / oauth_refresh_failed /
//   oauth_refresh_rejected / oauth_invalid_verification_url /
//   oauth_invalid_response
// - 2026-10-19(全量模型目录 spec §12):
//   agent_model_sync.rs:agent_gateway_no_models:<agent> /
//   agent_config.rs:gateway_foreign_entries_removed:<agent>:<count> /
//   gateway_foreign_provider_present:<agent>(前端先行映射,Rust 尚未发射)/
//   agent_launch_settings_unsupported:<agent> /
//   config_snapshot.rs:snapshot_restore_mismatch:<agent>:<n>
//   (snapshot_restore_failed:<agent> 见上,既有)/
//   snapshot_v1_no_sections:<agent>(v1 快照无条目快照)/
//   agent_config.rs:kimi_takeover_no_snapshot:<agent> /
//   opencode_takeover_no_snapshot:<agent>(严格接管降级:未接管)/
//   claude_user_api_key_kept:<agent>(快照不可用 → 保留用户 ANTHROPIC_API_KEY)/
//   gateway/server.rs:kaya_gateway_unmanaged_model /
//   kaya_gateway_adapter_unsupported / kaya_gateway_adapter_failed
// - 2026-10-28(ChatGPT 订阅浏览器 PKCE flow):
//   kaya-core oauth::browser_loopback:oauth_browser_begin_failed /
//   oauth_browser_state_mismatch / oauth_browser_no_code /
//   oauth_browser_callback_failed;
//   kaya-core oauth::openai:oauth_exchange_failed /
//   oauth_account_id_missing(缺 ChatGPT 账号身份 = 无可用凭据)。
//   **不映射**的同类哨兵:`oauth_browser_denied` / `oauth_browser_timeout`
//   落 Denied / Expired 终态(无 sentinel 上 wire)、`oauth_flow_superseded`
//   由 start 错误处理消费(重拉真状态)。
//   model_library.rs:`model_provider_api_key_unsupported:<id>`
//   (oauth-only 目录条目不得落为 api_key,2026-10-28 review M2)。
// - 2026-10-22(通用 Agent 配置优化壳层,`agent_config_optimize_tauri.rs`):
//   `config_optimize_*` 哨兵族(查表走 `localizeConfigOptimizeError`,
//   文案在 chat namespace 的 `configOptimize.error.*`;带 `:<suffix>` 的
//   哨兵先抽本体再查,未命中给通用兜底 —— 见该函数注释)。
// - 2026-11-29(P1b 统一网关出口,`native_gateway_chat.rs` / `gateway/server.rs`):
//   `gateway_unavailable` / `gateway_route_revoked` /
//   `chatgpt_subscription_unqualified`(经 pre-flight reject 与运行期
//   `API error: <哨兵>` 双路入 `localizeAgentError` / `localizeChatError`)。
import type { TFunction } from "i18next";

/**
 * 把 Rust 错误字符串映射为当前 locale 的用户可见文案。
 * 命中 sentinel → i18n;否则原样返回(调用方照旧拼接)。
 * 文案不带动作前缀 —— 状态行 / toast 已有「安装失败」类前缀,
 * 避免「安装失败: 安装失败:…」叠词。
 */
export function agentErrorSentinel(raw: string): string {
  // 只剥已知 wrapper;未知技术错误仍由调用方保留原文。
  const vault = raw.trim().match(/(?:^|:\s*)(keychain_vault_(?:schema_unsupported|lock_timeout|lock_unavailable))$/);
  if (vault) return vault[1];
  return raw.trim().replace(/^(?:(?:Error|API error|keychain error):\s*)+/, "");
}
export function isAgentDriftConflict(raw: string): boolean {
  return /^(?:drift_conflict|agent_model_sync_conflict):[^:\s]+$/.test(agentErrorSentinel(raw));
}

export function localizeAgentError(raw: string, t: TFunction): string {
  const s = agentErrorSentinel(raw);
  const fixed: Record<string, string> = {
    agent_automatic_continuation_paused: "automaticContinuationPaused",
    agent_model_sync_foreign_owned: "syncForeignOwned",
    model_library_migration_pending: "migrationPending",
    agent_model_sync_persist_failed: "syncPersistFailed",
    model_fetch_migration_read_failed: "migrationReadFailed",
    model_fetch_migration_write_failed: "migrationWriteFailed",
    model_provider_edit_conflict: "modelEditConflict",
    model_provider_restore_required: "modelRestoreRequired",
    model_provider_restore_invalid: "modelRestoreInvalid",
    model_provider_edit_metadata_invalid: "modelEditMetadataInvalid",
    model_provider_exclusions_limit: "modelExclusionsLimit",
    keychain_vault_schema_unsupported: "vaultSchemaUnsupported",
    keychain_vault_lock_timeout: "vaultLockTimeout",
    keychain_vault_lock_unavailable: "vaultLockUnavailable",
    gateway_unavailable: "gatewayUnavailable",
    gateway_route_revoked: "gatewayRouteRevoked",
    chatgpt_subscription_unqualified: "chatgptSubscriptionUnqualified",
    model_disabled: "modelDisabledBare",
    model_unsupported: "modelUnsupported",
    credential_missing: "credentialMissing",
    codex_install_conflict: "codexInstallConflict",
    codex_release_download_failed: "codexReleaseDownload",
    codex_release_integrity_failed: "codexReleaseIntegrity",
    codex_release_path_failed: "codexReleasePath",
    codex_release_unpack_failed: "codexReleaseUnpack",
    codex_release_version_failed: "codexReleaseVersion",
    codex_release_not_owned: "codexReleaseNotOwned",
    codex_release_remove_failed: "codexReleaseRemove",
  };
  if (s === "codex_path_blocked") return t("llm.codexStatus.codex_path_blocked");
  if (fixed[s]) return t(`agents.errors.${fixed[s]}`);
  const validation = s.match(/^model_provider_model_(capability|thinking_effort|thinking_default)_invalid:(.*)$/);
  if (validation) return t(`agents.errors.modelInvalid.${validation[1]}`, { value: validation[2] });
  const conflict = s.match(/^(?:drift_conflict|agent_model_sync_conflict):([^:\s]+)$/);
  if (conflict) return t("agents.errors.driftConflict", { agent: conflict[1] });
  if (s === "agents_task_busy") return t("agents.errors.taskBusy");
  if (s === "agents_task_start_failed") return t("agents.errors.taskStartFailed");
  if (s === "agents_no_home") return t("agents.errors.noHome");
  if (s === "agents_no_repair_method") return t("agents.errors.noRepairMethod");
  if (s === "model_provider_wire_not_responses") return t("agents.errors.entryWireNotResponses");
  // 2026-11-21(Responses→Chat Task 2):模型行「Responses 经 Chat 转发」的
  // 落库校验哨兵(model_library.rs 写盘漏斗:启用该偏好但无可用 Chat 端点,
  // 或模型协议归属未覆盖 OpenAI)—— 文案同时覆盖两种原因与对应修复路径。
  if (s === "model_provider_responses_via_chat_unavailable")
    return t("agents.errors.responsesViaChatUnavailable");
  if (s === "agent_override_name_empty") return t("agents.errors.overrideNameEmpty");

  let m = s.match(/^agents_no_method:(install|update|uninstall)$/);
  if (m) return t(`agents.errors.noMethod.${m[1]}`);

  m = s.match(/^agents_timeout:(install|update|uninstall):(\d+)$/);
  if (m) {
    const key =
      m[1] === "uninstall" ? "agents.errors.timeout.uninstall" : "agents.errors.timeout.default";
    return t(key, { minutes: m[2] });
  }

  // details 里可能含冒号(「npm: exit code: 1」),分段正则整体匹配。
  m = s.match(/^agents_attempts_failed:(install|update|uninstall):(\d+):([\s\S]*)$/);
  if (m) return t("agents.errors.attemptsFailed", { count: Number(m[2]), details: m[3] });

  m = s.match(/^agents_unknown_agent:([\s\S]+)$/);
  if (m) return t("agents.errors.unknownAgent", { id: m[1] });
  m = s.match(/^model_agent_unsupported:([\s\S]+)$/);
  if (m) return t("agents.errors.agentUnsupported", { agent: m[1] });
  if (s === "model_agent_not_bound") return t("agents.errors.agentNotBound");
  m = s.match(/^model_provider_not_found:([\s\S]+)$/);
  if (m) return t("agents.errors.entryNotFound", { id: m[1] });
  m = s.match(/^model_provider_no_endpoint:([\s\S]+)$/);
  if (m) return t("agents.errors.entryNoEndpoint", { protocol: m[1] });
  // Phase 3 Task 5(Chat 统一 resolver;provider_chat.rs):payload 是
  // provider id(与 agent 绑定校验的 `:<protocol>` 形态刻意区分,故用
  // 专用文案 + `{{id}}` 槽,review M5)。
  m = s.match(/^model_provider_chat_no_endpoint:([\s\S]+)$/);
  if (m) return t("agents.errors.chatNoEndpoint", { id: m[1] });
  // 切分按**第一个**冒号(provider id 不含 ":",模型 id 可含 —— 如
  // `kimi:for-coding`);贪婪首组会把模型 id 切碎,review M5。
  m = s.match(/^model_provider_chat_model_unavailable:([^:]+):([\s\S]+)$/);
  if (m) return t("agents.errors.chatModelUnavailable", { id: m[1], model: m[2] });
  // upsert 查重(2026-10-12 三元组化;2026-10-16 v2 换 provider 级;
  // 2026-10-19 多账号放开 preset 碰撞):「启用端点 base_url 集 + key 全同」
  // 才拒(同账号重复);同端点不同 key 的多账号放行。keychain 读不出对方
  // key 时 fail-closed 拒绝(unverifiable)。
  if (s === "model_provider_duplicate_base_urls")
    return t("agents.errors.providerDuplicateBaseUrls");
  if (s === "model_provider_key_unverifiable")
    return t("agents.errors.providerKeyUnverifiable");
  // legacy_entry_id 全库唯一闸(2026-10-17 PR#105 review I-2)。
  m = s.match(/^model_provider_duplicate_legacy_entry_id:([\s\S]+)$/);
  if (m) return t("agents.errors.providerDuplicateLegacyEntryId", { id: m[1] });
  // upsert/delete 校验错误 sentinel 化(2026-10-07 模型库 review 收口,
  // 此前是裸英文长句,zh 界面露英文)。值类 sentinel 只带非法枚举值,
  // 不带 base_url / key 本体。
  if (s === "model_provider_name_empty") return t("agents.errors.entryNameEmpty");
  if (s === "model_provider_empty") return t("agents.errors.providerEmpty");
  m = s.match(/^model_provider_id_invalid:([\s\S]+)$/);
  if (m) return t("agents.errors.entryIdInvalid", { id: m[1] });
  m = s.match(/^model_provider_wire_invalid:([\s\S]+)$/);
  if (m) return t("agents.errors.entryWireInvalid", { value: m[1] });
  m = s.match(/^model_provider_thinking_invalid:([\s\S]+)$/);
  if (m) return t("agents.errors.entryThinkingInvalid", { value: m[1] });
  m = s.match(/^model_provider_vision_invalid:([\s\S]+)$/);
  if (m) return t("agents.errors.entryVisionInvalid", { value: m[1] });
  m = s.match(/^model_provider_auth_kind_invalid:([\s\S]+)$/);
  if (m) return t("agents.errors.entryAuthKindInvalid", { value: m[1] });
  // v2:端点不带 model,完整性校验只剩 base_url 一维。
  m = s.match(/^model_provider_endpoint_incomplete:(chat|anthropic|openai):base_url$/);
  if (m) return t("agents.errors.entryIncomplete.base_url", { protocol: m[1] });
  m = s.match(/^model_provider_invalid_base_url:(chat|anthropic|openai)$/);
  if (m) return t("agents.errors.entryInvalidBaseUrl", { protocol: m[1] });
  // v2 模型级校验 / 绑定校验(2026-10-16 Task 6/7)。
  if (s === "model_provider_model_id_empty") return t("agents.errors.modelIdEmpty");
  m = s.match(/^model_provider_duplicate_model:([\s\S]+)$/);
  if (m) return t("agents.errors.duplicateModel", { id: m[1] });
  m = s.match(/^model_provider_model_protocol_invalid:([\s\S]+)$/);
  if (m) return t("agents.errors.modelProtocolInvalid", { value: m[1] });
  m = s.match(/^model_provider_model_not_found:([\s\S]+)$/);
  if (m) return t("agents.errors.modelNotFound", { id: m[1] });
  m = s.match(/^model_provider_model_disabled:([\s\S]+)$/);
  if (m) return t("agents.errors.modelDisabled", { id: m[1] });
  m = s.match(/^model_provider_model_protocol:([\s\S]+)$/);
  if (m) return t("agents.errors.modelProtocolUncovered", { id: m[1] });
  m = s.match(/^agent_override_name_separator:([\s\S]+)$/);
  if (m) return t("agents.errors.overrideNameSeparator", { name: m[1] });
  m = s.match(/^agent_override_name_too_long:([\s\S]+)$/);
  if (m) return t("agents.errors.overrideNameTooLong", { name: m[1] });

  // codex catalog 收敛警告(2026-10-07 review R1;sync app_log 的
  // agent_model_catalog_warning 事件与此前缀同名)。
  m = s.match(/^agent_model_catalog_warning:(no_binary|run_failed|not_json|no_donor|serialize_failed)$/);
  if (m) return t(`agents.errors.catalogWarning.${m[1]}`);
  m = s.match(/^agent_model_catalog_warning:write_failed:([\s\S]*)$/);
  if (m) return t("agents.errors.catalogWarning.write_failed", { path: m[1] });

  // 模型网关复审 Important-5(2026-10-14;严格边界改名
  // gateway_no_key_direct → gateway_no_key_revoked):网关启用但绑定条目
  // 无 key → 撤除 kaya 配置(agent 回落自身认证)+ warn
  // (agent_model_sync.rs);warn 只在形态迁移(Unapplied)时上冒,app_log 事件
  // `agent_model_sync_warning`(agent-52 复审 Minor-1:不套用 catalog 事件名)。
  m = s.match(/^gateway_no_key_revoked:([\s\S]+)$/);
  if (m) return t("agents.errors.gatewayNoKeyRevoked", { agent: m[1] });

  // 写后读回校验失败(2026-10-15,Phase A G3):apply 重试一次仍不一致 →
  // Failed;Revoke 撤除不干净 → warn。经 Bind / set_via_gateway 的
  // warnings 路径上冒,不映射会露裸 sentinel。
  m = s.match(/^verify_failed:([\s\S]+)$/);
  if (m) return t("agents.errors.verifyFailed", { agent: m[1] });

  // 快照/恢复警告(2026-10-15,spec §4.2):warn 类 snapshot sentinel
  // 上屏前必须映射,否则露裸 sentinel(info 类的
  // `agent_config_snapshot_taken` 不上屏,无需映射)。
  m = s.match(/^snapshot_missing:([\s\S]+)$/);
  if (m) return t("agents.errors.snapshotMissing", { agent: m[1] });
  m = s.match(/^snapshot_capture_failed:([\s\S]+)$/);
  if (m) return t("agents.errors.snapshotCaptureFailed", { agent: m[1] });
  m = s.match(/^snapshot_restore_failed:([\s\S]+)$/);
  if (m) return t("agents.errors.snapshotRestoreFailed", { agent: m[1] });
  m = s.match(/^snapshot_path_moved:([\s\S]+)$/);
  if (m) return t("agents.errors.snapshotPathMoved", { agent: m[1] });
  // v1 快照(无 sections):只恢复键值,原有条目未恢复 —— 恢复照常完成,
  // 但用户要知道「条目没回来」(2026-10-20 最终评审收口)。
  m = s.match(/^snapshot_v1_no_sections:([\s\S]+)$/);
  if (m) return t("agents.errors.snapshotV1NoSections", { agent: m[1] });
  // 快照文件在但解析失败(损坏):文件保留,每 boot 留一条 warn。
  m = s.match(/^snapshot_corrupt:([\s\S]+)$/);
  if (m) return t("agents.errors.snapshotCorrupt", { agent: m[1] });
  // codex base 读不出来 → 摘不掉网关痕迹。
  m = s.match(/^codex_base_unreadable:([\s\S]+)$/);
  if (m) return t("agents.errors.codexBaseUnreadable", { agent: m[1] });
  // 受管键面不可恢复(快照缺失/占位/过期)→ 本轮不覆写用户的模型/端点配置。
  m = s.match(/^takeover_not_restorable:([\s\S]+)$/);
  if (m) return t("agents.errors.takeoverNotRestorable", { agent: m[1] });
  // opencode 的模型白名单(enabled_providers)在接管期由 kaya 托管:
  // 用户改回去也会被写回 ["kaya"] —— 留痕说明这是托管键。
  m = s.match(/^opencode_gate_overwritten:([\s\S]+)$/);
  if (m) return t("agents.errors.opencodeGateOverwritten", { agent: m[1] });
  // 严格接管降级(kimi/opencode):快照不可用 → 未接管,用户原有条目保留。
  m = s.match(/^(?:kimi|opencode)_takeover_no_snapshot:([\s\S]+)$/);
  if (m) return t("agents.errors.takeoverNoSnapshot", { agent: m[1] });
  // claude:快照不可用时不得删用户自有 ANTHROPIC_API_KEY,已保留并留痕。
  m = s.match(/^claude_user_api_key_kept:([\s\S]+)$/);
  if (m) return t("agents.errors.claudeUserApiKeyKept", { agent: m[1] });

  // owner 互斥(2026-10-15 发版 review round-1 C1):另一个 kaya 实例
  // (variant)持有网关时写操作 fail-closed;payload 是 variant id。
  // Agents 面板不复用 SettingsGateway 的专属展示,错误 toast 走这里。
  m = s.match(/^gateway_owner_blocked:([\s\S]+)$/);
  if (m) return t("agents.errors.gatewayOwnerBlocked", { variant: m[1] });

  // Phase 3 Task 4(2026-10-17):供应商 OAuth 凭据链的固定哨兵 ——
  //   - model_library.rs:model_provider_oauth_unsupported:<provider_id>
  //     (显式切 oauth 的落库校验:无 preset / 目录无 oauth / coming);
  //   - provider_auth.rs:model_provider_no_api_key:<provider_id> /
  //     oauth_not_logged_in / oauth_expired / oauth_not_startable /
  //     oauth_provider_not_oauth / oauth_logout_failed /
  //     oauth_token_persist_failed;
  //   - kaya-core oauth::device_code:oauth_begin_failed / oauth_poll_failed /
  //     oauth_poll_denied / oauth_poll_expired / oauth_refresh_failed /
  //     oauth_refresh_rejected / oauth_invalid_verification_url /
  //     oauth_invalid_response。
  // 全部零 token / body 回显(payload 只有 provider id),但裸 sentinel
  // 上屏即露英文,必须映射。
  m = s.match(/^model_provider_oauth_unsupported:([\s\S]+)$/);
  if (m) return t("agents.errors.oauthUnsupported", { id: m[1] });
  // 端点白名单(2026-10-18 review C-1):落库拒绝带 id;解析期拒绝是裸哨兵。
  m = s.match(/^model_provider_oauth_endpoint_not_allowlisted:([\s\S]+)$/);
  if (m) return t("agents.errors.oauthEndpointNotAllowlisted", { id: m[1] });
  if (s === "oauth_endpoint_not_allowlisted")
    return t("agents.errors.oauthEndpointNotAllowlistedBare");
  m = s.match(/^model_provider_endpoint_unconfirmed:([\s\S]+)$/);
  if (m) return t("agents.errors.providerEndpointUnconfirmed", { id: m[1] });
  m = s.match(/^model_provider_configuration_changed:([\s\S]+)$/);
  if (m) return t("agents.errors.providerConfigurationChanged", { id: m[1] });
  m = s.match(/^model_provider_credential_update_incomplete:([\s\S]+)$/);
  if (m) return t("agents.errors.credentialUpdateIncomplete", { id: m[1] });
  m = s.match(/^model_provider_no_api_key:([\s\S]+)$/);
  if (m) return t("agents.errors.noApiKey", { id: m[1] });
  if (s === "oauth_not_logged_in") return t("agents.errors.oauthNotLoggedIn");
  if (s === "oauth_expired") return t("agents.errors.oauthExpired");
  if (s === "oauth_begin_failed") return t("agents.errors.oauthBeginFailed");
  if (s === "oauth_poll_failed") return t("agents.errors.oauthPollFailed");
  if (s === "oauth_poll_denied") return t("agents.errors.oauthPollDenied");
  if (s === "oauth_poll_expired") return t("agents.errors.oauthPollExpired");
  if (s === "oauth_refresh_failed") return t("agents.errors.oauthRefreshFailed");
  if (s === "oauth_refresh_rejected" || s === "oauth_refresh_invalid_grant")
    return t("agents.errors.oauthRefreshRejected");
  if (s === "oauth_poll_rejected") return t("agents.errors.oauthPollRejected");
  if (s === "oauth_not_startable") return t("agents.errors.oauthNotStartable");
  if (s === "oauth_provider_not_oauth") return t("agents.errors.oauthProviderNotOauth");
  if (s === "oauth_logout_failed") return t("agents.errors.oauthLogoutFailed");
  if (s === "oauth_token_persist_failed")
    return t("agents.errors.oauthTokenPersistFailed");
  if (s === "oauth_invalid_verification_url")
    return t("agents.errors.oauthInvalidVerificationUrl");
  if (s === "oauth_invalid_response") return t("agents.errors.oauthInvalidResponse");
  // 2026-10-28(复审):ChatGPT 浏览器 Authorization Code + PKCE flow
  // (kaya-core `oauth::browser_loopback` / `oauth::openai`)的固定哨兵。
  // 上屏路径有两条:start 的 reject(begin 失败)与 flow 终态
  // `FlowView::Error`(state 失配 / 缺 code / 回调失败 / 交换失败 /
  // 账号身份缺失)—— 都经 settings OAuth 卡的 `localizeAgentError` 渲染。
  // **刻意不映射的两个**:`oauth_browser_denied` / `oauth_browser_timeout`
  // 在 Rust 侧落成 `Denied` / `Expired` 终态(不带 sentinel 上 wire),
  // 前端走 `llm.oauthDenied` / `llm.oauthExpired`;`oauth_flow_superseded`
  // 被 SettingsModels 的 start 错误处理消费(重拉真状态),不上屏。
  if (s === "oauth_browser_begin_failed")
    return t("agents.errors.oauthBrowserBeginFailed");
  if (s === "oauth_browser_state_mismatch")
    return t("agents.errors.oauthBrowserStateMismatch");
  if (s === "oauth_browser_no_code") return t("agents.errors.oauthBrowserNoCode");
  if (s === "oauth_browser_callback_failed")
    return t("agents.errors.oauthBrowserCallbackFailed");
  if (s === "oauth_exchange_failed") return t("agents.errors.oauthExchangeFailed");
  // 缺 ChatGPT 账号身份 = 无可用凭据(壳层 resolve / 网关装配都会吐它;
  // 也会以 `API error: <哨兵>` 进 chat_finished.error,由
  // localizeChatError 二次过闸)。
  if (s === "oauth_account_id_missing")
    return t("agents.errors.oauthAccountIdMissing");
  // 2026-10-28(review M2):oauth-only 目录条目(ChatGPT 订阅)不得落为
  // api_key —— 落库漏斗的固定哨兵(带 provider id),保存失败经这里上屏。
  m = s.match(/^model_provider_api_key_unsupported:([\s\S]+)$/);
  if (m) return t("agents.errors.oauthOnlyRequiresOauth", { id: m[1] });

  // 2026-10-19(全量模型目录,spec §12):全量目录接管 / 适配 / 快照恢复的
  // 固定哨兵。wire 形状以 Rust 为准:
  // - agent_model_sync.rs:`agent_gateway_no_models:<agent>`(绑定行无可服务
  //   模型 → 落 Revoke 的 warn);
  // - agent_config.rs(kimi/opencode 删除式接管):
  //   `gateway_foreign_entries_removed:<agent>:<count>` /
  //   `agent_launch_settings_unsupported:<agent>`(claude 启动 settings 写入
  //   不支持的降级 warn);`gateway_foreign_provider_present:<agent>` 为
  //   接管期间非 kaya provider 的现场提示(Rust 侧尚未发射,前端先行映射,
  //   防裸 sentinel 上屏);
  // - kaya-core config_snapshot.rs:`snapshot_restore_mismatch:<agent>:<n>`
  //   (`snapshot_restore_failed:<agent>` 映射见上,既有);
  // - kaya-core gateway/server.rs(HTTP 错误体 code):
  //   `kaya_gateway_unmanaged_model`(真实 sentinel —— brief 写作
  //   gateway_unmanaged_model,以 Rust 为准)/ `kaya_gateway_adapter_unsupported`
  //   (400)/ `kaya_gateway_adapter_failed`(502)。
  m = s.match(/^agent_gateway_no_models:([\s\S]+)$/);
  if (m) return t("agents.errors.gatewayNoModels", { agent: m[1] });
  m = s.match(/^gateway_foreign_entries_removed:([\s\S]+):(\d+)$/);
  if (m)
    return t("agents.errors.foreignEntriesRemoved", {
      agent: m[1],
      count: Number(m[2]),
    });
  m = s.match(/^gateway_foreign_provider_present:([\s\S]+)$/);
  if (m) return t("agents.errors.foreignProviderPresent", { agent: m[1] });
  m = s.match(/^snapshot_restore_mismatch:([\s\S]+):(\d+)$/);
  if (m)
    return t("agents.errors.snapshotRestoreMismatch", {
      agent: m[1],
      count: Number(m[2]),
    });
  m = s.match(/^agent_launch_settings_unsupported:([\s\S]+)$/);
  if (m) return t("agents.errors.launchSettingsUnsupported", { agent: m[1] });
  if (s === "kaya_gateway_unmanaged_model") return t("agents.errors.unmanagedModel");
  if (s === "kaya_gateway_adapter_unsupported")
    return t("agents.errors.adapterUnsupported");
  if (s === "kaya_gateway_adapter_failed") return t("agents.errors.adapterFailed");

  return raw;
}

/**
 * agent loop 上抛错误文本的本地化入口(Phase 3 Task 5,review I3)。
 *
 * 运行期凭据失败以 `LlmError::Api(哨兵)` 进 agent loop,`Display` 是
 * `"API error: <哨兵>"`(client.rs),agent 把它原样写进
 * `chat_finished.error` —— 而 `localizeAgentError` 是**精确匹配**,带前缀
 * 匹配不上。这里先剥可选前缀再过映射:命中哨兵 → 返回本地化文案;未命中
 * → **原样返回原文本**(含前缀,旧行为逐字不变)。
 *
 * `t` 契约:两种都支持 —— 组件层传的 `useTranslation("settings")` 绑定 t,
 * 或 lib 层(llm.ts / llmEventListener.ts)传的**全局 i18n.t**
 * (defaultNS = common;`agents.errors.*` 住在 settings namespace,故再试一次
 * 带 `settings:` 前缀的查找,与 lib 里 `chat:finishBanner.*` 的显式 ns
 * 写法同惯例)。两条都未命中 → 原样返回原文本。
 */
export function localizeChatError(raw: string | undefined, t: TFunction): string {
  if (!raw) return "";
  const stripped = raw.replace(/^API error:\s*/, "");
  // 命中哨兵但 i18n 未解析(拿到裸 key,典型是调用方的 t 不在 settings
  // namespace)→ 按未命中处理,换带 `settings:` 前缀的查找重试。
  const unresolved = (out: string) => out.includes("agents.errors.");
  const direct = localizeAgentError(stripped, t);
  if (direct !== stripped && !unresolved(direct)) return direct;
  const call = t as unknown as (key: string, opts?: Record<string, unknown>) => string;
  const settingsT = ((key: string, opts?: Record<string, unknown>) =>
    call(`settings:${key}`, opts)) as unknown as TFunction;
  const viaSettings = localizeAgentError(stripped, settingsT);
  if (viaSettings !== stripped && !unresolved(viaSettings)) return viaSettings;
  return raw;
}

/**
 * 通用 Agent 配置优化(2026-10-21)壳层错误 → 用户可见文案。
 *
 * 2026-10-22 台账 #122:从 `ConfigOptimizeCard.tsx` 迁入 lib(分层约定:
 * 业务逻辑在 lib、组件只渲染;同类 sentinel 映射一直在本文件)。同时修
 * 两处缺陷:
 * - 哨兵带 `:<suffix>` 形态(如 `config_optimize_unknown_proposal:p_1f2e`)
 *   时整串查表必 miss —— 先抽出 `config_optimize_*` 哨兵本体再查;
 * - 未命中时不再把裸哨兵 / 裸英文技术错误透给用户 —— 给通用兜底文案
 *   (`chat.json` 的 `configOptimize.error.unknown`)。
 *
 * **例外**:后端已本地化的**指导性文案**(拒写键 / 模型身份键 / 危险 env 的
 * 「请提示用户手动编辑 …」)原样透传 —— 它不含配置值,且正是用户需要的
 * 处置指引(同日 #122:脱敏只压 `parse `/`read ` 前缀,指导文案原样上抛)。
 */
export function localizeConfigOptimizeError(
  raw: string,
  t: (key: string, opts?: Record<string, unknown>) => string,
): string {
  const cleaned = raw.replace(/^Error:\s*/, "").trim();
  /** 先按调用方 namespace 查,再试显式的 `chat:` 前缀(lib 侧传全局
   *  i18n.t、defaultNS = common 时也能命中);未命中返回 null。 */
  const lookup = (key: string): string | null => {
    for (const attempt of [key, `chat:${key}`]) {
      const out = t(attempt);
      if (typeof out === "string" && out.length > 0 && out !== attempt) {
        return out;
      }
    }
    return null;
  };

  // 顺序:含非 ASCII 的**指导句**先透传 —— Rust 的拒写键 / 危险 env 文案
  // 可能在同一句里提到 `config_optimize_*` 之外的标识,若先按哨兵查表会落到
  // 通用兜底,把「请手动编辑 …」的处置指引丢掉。纯哨兵 / 裸技术串仍走查表。
  //
  // 隐私边界:透传的前提是**后端保证指导文案不含配置值**(`append_patch_deny`
  // 只拼键名;`sanitize_config_read_error` 已剥掉 `parse `/`read ` 前缀的源
  // 文本)。这条通路只进本地 UI,不进 LLM 上下文 / 审计 / app_log。
  if (hasNonAscii(cleaned) && !/^config_optimize_[A-Za-z0-9_]+/.test(cleaned)) {
    return cleaned;
  }
  // Rust 刻意保留的 **ASCII 诊断串**(`sanitize_config_read_error` 已剥掉
  // 源文本,只留类别 + 路径):透传才有「哪个文件 / 什么权限问题」的信息。
  // 只认这些已知前缀(与 Rust `failure_category` 的类别表同源;另含
  // `restore:` / `read backup:` 这两个撤销路径形态),其余 ASCII 技术串仍走
  // 通用兜底。
  // en locale 的指导文案是纯 ASCII(`Environment variable …` / `Config key …`):
  // 同样要透传,否则英文用户拿不到「手动编辑」指引。
  if (
    /^(?:read|write|parse|restore|rename|mkdir|open|sync|chmod|stat|serialize)\b/.test(
      cleaned,
    ) ||
    /^(?:Environment variable|Config key|Unsupported agent|不支持的 agent)/.test(cleaned)
  ) {
    return cleaned;
  }
  const sentinel = cleaned.match(/config_optimize_[A-Za-z0-9_]+/)?.[0];
  if (sentinel) {
    const localized = lookup(`configOptimize.error.${sentinel}`);
    if (localized !== null) return localized;
  }
  // 通用兜底;连兜底文案都取不到(调用方 i18n 未初始化)才退回原文。
  return lookup("configOptimize.error.unknown") ?? cleaned;
}

/** 含非 ASCII 字符(CJK 等)—— 用来区分「给人看的句子」与「技术标识串」。 */
function hasNonAscii(s: string): boolean {
  return /[^\x00-\x7F]/.test(s);
}
