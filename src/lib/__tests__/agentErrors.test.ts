// localizeAgentError 单测(2026-10-06,Agent 管理中心 review P1-1):
// Rust sentinel → i18n 映射的全量覆盖:每种 sentinel 命中 zh/en 双份
// (走 setup.ts 的 catalog mock,key 拼错会拿到裸 key 而红),
// 非 sentinel 原文透传。
import { describe, it, expect, beforeEach } from "vitest";
import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import { setTestLocale } from "../../test/setup";
import i18n from "i18next";
import {
  localizeAgentError,
  localizeChatError,
  localizeConfigOptimizeError,
} from "../agentErrors";

function tOf(): TFunction {
  // setup.ts 的 react-i18next mock:t 读真实 public/locales JSON。
  return (useTranslation("settings") as unknown as { t: TFunction }).t;
}

beforeEach(() => setTestLocale("zh-CN"));

describe("localizeAgentError", () => {
  it.each(["zh-CN", "en"] as const)("localizes managed Codex installation errors in %s", (locale) => {
    setTestLocale(locale);
    const t = tOf();
    expect(localizeAgentError("codex_path_blocked", t)).toContain("PATH");
    const conflict = localizeAgentError("codex_install_conflict", t);
    expect(conflict).toContain("Codex");
    expect(conflict).toMatch(/安装来源|installation source/i);
    for (const code of ["download_failed", "integrity_failed", "path_failed", "unpack_failed",
      "version_failed", "not_owned", "remove_failed"]) {
      const sentinel = `codex_release_${code}`;
      const message = localizeAgentError(sentinel, t);
      expect(message).toContain("Codex");
      expect(message).not.toBe(sentinel);
      expect(message).not.toContain("agents.errors.");
    }
  });

  it("maps every sentinel to the zh catalog", () => {
    const t = tOf();
    expect(localizeAgentError("agent_automatic_continuation_paused", t)).toContain("自动操作已暂停");
    expect(localizeAgentError("agents_task_busy", t)).toContain("正在进行中");
    expect(localizeAgentError("agents_no_home", t)).toContain("$HOME");
    expect(localizeAgentError("agents_no_repair_method", t)).toContain("npm");
    expect(localizeAgentError("agents_no_method:install", t)).toContain("没有可用的安装方式");
    expect(localizeAgentError("agents_no_method:update", t)).toContain("手动更新");
    expect(localizeAgentError("agents_no_method:uninstall", t)).toContain("手动卸载");
    expect(localizeAgentError("agents_timeout:install:10", t)).toBe(
      "超时(超过 10 分钟)——请检查网络,或换镜像后重试",
    );
    // uninstall 不提镜像(review R1 语义从 Rust 迁到 i18n)
    expect(localizeAgentError("agents_timeout:uninstall:10", t)).toBe(
      "超时(超过 10 分钟)——请检查网络后重试",
    );
    expect(
      localizeAgentError("agents_attempts_failed:update:2:npm: exit code: 1; script: boom", t),
    ).toBe("已尝试全部 2 种方式(npm: exit code: 1; script: boom)");
    expect(localizeAgentError("agents_unknown_agent:foo", t)).toContain("foo");
    expect(localizeAgentError("model_agent_unsupported:foo", t)).toContain("不支持模型配置");
    expect(localizeAgentError("model_agent_not_bound", t)).toContain("尚未绑定");
    // 2026-10-16(供应商分层 Task 6/11):v1 `model_entry_*` 一族整体改名
    // `model_provider_*`;v2 端点不带 model,完整性校验只剩 base_url 一维。
    expect(localizeAgentError("model_provider_not_found:p_123", t)).toContain("p_123");
    expect(localizeAgentError("model_provider_no_endpoint:openai", t)).toContain("openai");
    // upsert 查重 sentinel(2026-10-12 三元组化;v2 = 端点 base_url 集 +
    // key 全同,不再带协议段);keychain 读失败的 fail-closed 拒绝同样有
    // 映射(不露裸 sentinel)。preset 碰撞闸已删(2026-10-19 多账号)。
    expect(localizeAgentError("model_provider_duplicate_base_urls", t)).toContain("同账号重复");
    expect(localizeAgentError("model_provider_key_unverifiable", t)).toContain("钥匙串");
    // legacy_entry_id 全库唯一闸(2026-10-17 PR#105 review I-2)
    expect(
      localizeAgentError("model_provider_duplicate_legacy_entry_id:m_ab12cd34", t),
    ).toContain("m_ab12cd34");
    // upsert/delete 校验错误 sentinel 化(2026-10-07 模型库 review 收口):
    // 此前 zh 界面露裸英文。逐条锁映射 + 插值。
    expect(localizeAgentError("model_provider_name_empty", t)).toContain("名称不能为空");
    expect(localizeAgentError("model_provider_empty", t)).toContain("至少需要一个启用");
    expect(localizeAgentError("model_provider_id_invalid:bad", t)).toContain("bad");
    expect(localizeAgentError("model_provider_wire_invalid:grpc", t)).toContain("grpc");
    expect(localizeAgentError("model_provider_thinking_invalid:x", t)).toContain("auto / on / off");
    expect(localizeAgentError("model_provider_vision_invalid:maybe", t)).toContain("maybe");
    expect(localizeAgentError("model_provider_auth_kind_invalid:oauth2", t)).toContain("oauth2");
    expect(localizeAgentError("model_provider_endpoint_incomplete:openai:base_url", t)).toBe(
      "openai 端点的 Base URL 未填",
    );
    expect(localizeAgentError("model_provider_invalid_base_url:chat", t)).toContain("chat");
    expect(localizeAgentError("model_provider_wire_not_responses", t)).toContain("Responses");
    // 2026-11-21(Responses→Chat Task 2):模型行「Responses 经 Chat 转发」的
    // 落库校验哨兵(启用但无可用 Chat 端点)—— 映射要提醒「有可用 Chat
    // 或关闭该选项」。
    expect(localizeAgentError("model_provider_responses_via_chat_unavailable", t)).toContain(
      "Responses 经 Chat 转发",
    );
    expect(localizeAgentError("model_provider_model_id_empty", t)).toContain("模型 id");
    expect(localizeAgentError("model_provider_duplicate_model:k2", t)).toContain("k2");
    expect(localizeAgentError("model_provider_model_protocol_invalid:grpc", t)).toContain("grpc");
    expect(localizeAgentError("model_provider_model_not_found:k2", t)).toContain("k2");
    expect(localizeAgentError("model_provider_model_disabled:k2", t)).toContain("k2");
    expect(localizeAgentError("model_provider_model_protocol:k2", t)).toContain("k2");
    expect(localizeAgentError("agent_override_name_empty", t)).toContain("不能为空");
    expect(localizeAgentError("agent_override_name_separator:a/b", t)).toContain("a/b");
    expect(localizeAgentError("agent_override_name_too_long:xyz", t)).toContain("xyz");
    // codex catalog 收敛警告(2026-10-07 review R1)
    expect(localizeAgentError("agent_model_catalog_warning:no_binary", t)).toContain(
      "未找到 codex 二进制",
    );
    expect(localizeAgentError("agent_model_catalog_warning:run_failed", t)).toContain("超时");
    expect(localizeAgentError("agent_model_catalog_warning:not_json", t)).toContain("JSON");
    expect(localizeAgentError("agent_model_catalog_warning:no_donor", t)).toContain("donor");
    expect(localizeAgentError("agent_model_catalog_warning:serialize_failed", t)).toContain(
      "序列化",
    );
    expect(
      localizeAgentError("agent_model_catalog_warning:write_failed:/tmp/x.json", t),
    ).toContain("/tmp/x.json");
    // 网关无 key 撤除 warn(2026-10-14 复审 Important-5;严格边界改名 revoked)
    expect(localizeAgentError("gateway_no_key_revoked:claude-code", t)).toContain("claude-code");
    expect(localizeAgentError("gateway_no_key_revoked:claude-code", t)).toContain("撤除");
    // 写后读回校验失败(2026-10-15,Phase A G3)
    expect(localizeAgentError("verify_failed:claude-code", t)).toContain("claude-code");
    expect(localizeAgentError("verify_failed:claude-code", t)).toContain("校验");
    // 快照/恢复 warn 类 sentinel(2026-10-15,spec §4.2):不露裸 sentinel
    expect(localizeAgentError("snapshot_missing:claude-code", t)).toContain("claude-code");
    expect(localizeAgentError("snapshot_missing:claude-code", t)).toContain("快照");
    expect(localizeAgentError("snapshot_capture_failed:kimi-code", t)).toContain("kimi-code");
    expect(localizeAgentError("snapshot_restore_failed:kimi-code", t)).toContain("恢复");
    expect(localizeAgentError("snapshot_path_moved:claude-code", t)).toContain("搬移");
    // 2026-10-20(最终评审收口):v1 快照无条目快照 / 严格接管降级 / claude
    // 保留用户 API_KEY —— 三条都是「降级但用户必须看得见」的 sentinel。
    expect(localizeAgentError("snapshot_v1_no_sections:kimi-code", t)).toContain("kimi-code");
    expect(localizeAgentError("snapshot_v1_no_sections:kimi-code", t)).toContain("旧版");
    expect(localizeAgentError("snapshot_corrupt:kimi-code", t)).toContain("kimi-code");
    expect(localizeAgentError("snapshot_corrupt:kimi-code", t)).toContain("损坏");
    expect(localizeAgentError("codex_base_unreadable:codex", t)).toContain("codex");
    expect(localizeAgentError("codex_base_unreadable:codex", t)).toContain("无法读取");
    expect(localizeAgentError("opencode_gate_overwritten:opencode", t)).toContain("模型白名单");
    expect(localizeAgentError("takeover_not_restorable:claude-code", t)).toContain("claude-code");
    expect(localizeAgentError("takeover_not_restorable:claude-code", t)).toContain("未覆写");
    expect(localizeAgentError("kimi_takeover_no_snapshot:kimi-code", t)).toContain("kimi-code");
    expect(localizeAgentError("kimi_takeover_no_snapshot:kimi-code", t)).toContain("未接管");
    expect(localizeAgentError("opencode_takeover_no_snapshot:opencode", t)).toContain("opencode");
    expect(localizeAgentError("opencode_takeover_no_snapshot:opencode", t)).toContain("未接管");
    expect(localizeAgentError("claude_user_api_key_kept:claude-code", t)).toContain("claude-code");
    expect(localizeAgentError("claude_user_api_key_kept:claude-code", t)).toContain(
      "ANTHROPIC_API_KEY",
    );
    // Phase 3 Task 4(2026-10-17):OAuth 凭据 sentinel(Rust provider_auth /
    // provider_oauth / kaya-core oauth::device_code 的固定哨兵;payload 是
    // provider id)+ v2 缺 key 哨兵 —— 不映射会在 zh 界面露裸英文。
    expect(localizeAgentError("model_provider_oauth_unsupported:kimi-code-plan-cn", t)).toContain(
      "kimi-code-plan-cn",
    );
    expect(localizeAgentError("model_provider_oauth_unsupported:kimi-code-plan-cn", t)).toContain(
      "不支持 OAuth",
    );
    expect(localizeAgentError("model_provider_endpoint_unconfirmed:p_123", t)).toContain("重新输入 API Key");
    expect(localizeAgentError("model_provider_configuration_changed:p_123", t)).toContain("重试");
    expect(localizeAgentError("model_provider_credential_update_incomplete:p_123", t)).toContain("重新输入或清除");
    expect(localizeAgentError("model_provider_no_api_key:p_123", t)).toContain("p_123");
    expect(localizeAgentError("model_provider_no_api_key:p_123", t)).toContain("API Key");
    expect(localizeAgentError("oauth_not_logged_in", t)).toContain("未登录");
    expect(localizeAgentError("oauth_expired", t)).toContain("过期");
    expect(localizeAgentError("oauth_begin_failed", t)).toContain("登录失败");
    expect(localizeAgentError("oauth_poll_failed", t)).toContain("网络");
    expect(localizeAgentError("oauth_poll_denied", t)).toContain("拒绝");
    expect(localizeAgentError("oauth_poll_expired", t)).toContain("过期");
    expect(localizeAgentError("oauth_refresh_failed", t)).toContain("网络");
    expect(localizeAgentError("oauth_refresh_rejected", t)).toContain("重新登录");
    // 2026-10-18 review:永久失效码与端点白名单 / poll 拒绝
    expect(localizeAgentError("oauth_refresh_invalid_grant", t)).toContain("重新登录");
    expect(localizeAgentError("oauth_poll_rejected", t)).toContain("拒绝");
    expect(localizeAgentError("oauth_endpoint_not_allowlisted", t)).toContain("端点");
    expect(
      localizeAgentError("model_provider_oauth_endpoint_not_allowlisted:p_123", t),
    ).toContain("p_123");
    expect(
      localizeAgentError("model_provider_oauth_endpoint_not_allowlisted:p_123", t),
    ).toContain("白名单");
    expect(localizeAgentError("oauth_not_startable", t)).toContain("OAuth");
    expect(localizeAgentError("oauth_provider_not_oauth", t)).toContain("OAuth");
    expect(localizeAgentError("oauth_logout_failed", t)).toContain("退出登录");
    expect(localizeAgentError("oauth_token_persist_failed", t)).toContain("钥匙串");
    expect(localizeAgentError("oauth_invalid_verification_url", t)).toContain("验证链接");
    expect(localizeAgentError("oauth_invalid_response", t)).toContain("响应");
    // 2026-10-28(复审):ChatGPT 浏览器 PKCE flow 与 token 交换的新哨兵。
    // 它们经 `provider_oauth_start` 的 reject 或 flow 终态上屏
    // (settings OAuth 卡的 localizeAgentError),不映射即露裸英文。
    expect(localizeAgentError("oauth_browser_begin_failed", t)).toContain("本机回调端口");
    expect(localizeAgentError("oauth_browser_state_mismatch", t)).toContain("重新登录");
    expect(localizeAgentError("oauth_browser_no_code", t)).toContain("授权码");
    expect(localizeAgentError("oauth_browser_callback_failed", t)).toContain("回调");
    expect(localizeAgentError("oauth_exchange_failed", t)).toContain("网络");
    expect(localizeAgentError("oauth_account_id_missing", t)).toContain("账号身份");
    // 2026-10-28(review M2):oauth-only 目录条目(ChatGPT 订阅)不得落为
    // api_key —— 落库哨兵带 provider id,保存失败时上屏。
    expect(
      localizeAgentError("model_provider_api_key_unsupported:p_cgpt0001", t),
    ).toContain("p_cgpt0001");
    expect(
      localizeAgentError("model_provider_api_key_unsupported:p_cgpt0001", t),
    ).toContain("OAuth");
  });

  it("maps sentinels to the en catalog", () => {
    setTestLocale("en");
    const t = tOf();
    expect(localizeAgentError("agents_task_busy", t)).toContain("already running");
    expect(localizeAgentError("agents_no_method:install", t)).toContain("No install method");
    expect(localizeAgentError("agents_timeout:install:10", t)).toContain("10 minutes");
    expect(
      localizeAgentError("agents_attempts_failed:install:3:npm: exit code: 1", t),
    ).toBe("Tried all 3 methods (npm: exit code: 1)");
    // 命令名校验:修复前 en 界面原样看到中文
    expect(localizeAgentError("agent_override_name_separator:a/b", t)).toContain(
      'Command name "a/b"',
    );
    expect(localizeAgentError("model_provider_wire_not_responses", t)).toContain("Responses");
    expect(localizeAgentError("model_provider_responses_via_chat_unavailable", t)).toContain(
      "Responses via Chat",
    );
    expect(localizeAgentError("model_provider_duplicate_base_urls", t)).toContain("duplicate account");
    expect(localizeAgentError("model_provider_key_unverifiable", t)).toContain("keychain");
    // 校验错误 sentinel 的 en 侧(与 zh 同覆盖率)
    expect(localizeAgentError("model_provider_name_empty", t)).toContain("name must not be empty");
    expect(localizeAgentError("model_provider_empty", t)).toContain(
      "At least one enabled endpoint",
    );
    expect(localizeAgentError("model_provider_endpoint_incomplete:chat:base_url", t)).toBe(
      "The chat endpoint's base URL is missing.",
    );
    expect(localizeAgentError("model_provider_invalid_base_url:openai", t)).toContain("openai");
    expect(localizeAgentError("model_provider_thinking_invalid:x", t)).toContain("x");
    expect(localizeAgentError("model_provider_model_not_found:k2", t)).toContain("k2");
    expect(localizeAgentError("model_provider_model_disabled:k2", t)).toContain("disabled");
    expect(localizeAgentError("agent_model_catalog_warning:no_binary", t)).toContain(
      "codex binary not found",
    );
    expect(
      localizeAgentError("agent_model_catalog_warning:write_failed:/tmp/x.json", t),
    ).toContain("(/tmp/x.json)");
    // gateway no-key revoked warn (en mirror)
    expect(localizeAgentError("gateway_no_key_revoked:kimi-code", t)).toContain("kimi-code");
    expect(localizeAgentError("gateway_no_key_revoked:kimi-code", t)).toContain("revoked");
    // read-back verify_failed (en mirror)
    expect(localizeAgentError("verify_failed:kimi-code", t)).toContain("kimi-code");
    expect(localizeAgentError("verify_failed:kimi-code", t)).toContain("verification");
    // snapshot warn-class sentinels (en mirror)
    expect(localizeAgentError("snapshot_missing:claude-code", t)).toContain("claude-code");
    expect(localizeAgentError("snapshot_missing:claude-code", t)).toContain("snapshot");
    expect(localizeAgentError("snapshot_capture_failed:kimi-code", t)).toContain("snapshot");
    expect(localizeAgentError("snapshot_restore_failed:kimi-code", t)).toContain("restore");
    expect(localizeAgentError("snapshot_path_moved:claude-code", t)).toContain("moved");
    // 2026-10-20 收口(en mirror):v1 快照 / 接管降级 / 保留用户 API_KEY
    expect(localizeAgentError("snapshot_v1_no_sections:kimi-code", t)).toContain("kimi-code");
    expect(localizeAgentError("snapshot_v1_no_sections:kimi-code", t)).toContain("old format");
    expect(localizeAgentError("snapshot_corrupt:kimi-code", t)).toContain("kimi-code");
    expect(localizeAgentError("snapshot_corrupt:kimi-code", t)).toContain("corrupt");
    expect(localizeAgentError("kimi_takeover_no_snapshot:kimi-code", t)).toContain("kimi-code");
    expect(localizeAgentError("opencode_takeover_no_snapshot:opencode", t)).toContain("opencode");
    expect(localizeAgentError("claude_user_api_key_kept:claude-code", t)).toContain(
      "ANTHROPIC_API_KEY",
    );
    expect(localizeAgentError("opencode_gate_overwritten:opencode", t)).toContain("opencode");
    expect(localizeAgentError("opencode_gate_overwritten:opencode", t)).toContain("allowlist");
    expect(localizeAgentError("takeover_not_restorable:claude-code", t)).toContain("claude-code");
    expect(localizeAgentError("takeover_not_restorable:claude-code", t)).toContain("not overwritten");
    // OAuth sentinels (en mirror, Phase 3 Task 4)
    expect(localizeAgentError("model_provider_oauth_unsupported:kimi-code-plan-cn", t)).toContain(
      "OAuth",
    );
    expect(localizeAgentError("model_provider_no_api_key:p_1", t)).toContain("p_1");
    expect(localizeAgentError("oauth_not_logged_in", t)).toContain("Not signed in");
    expect(localizeAgentError("oauth_expired", t)).toContain("expired");
    expect(localizeAgentError("oauth_begin_failed", t)).toContain("sign-in");
    expect(localizeAgentError("oauth_poll_failed", t)).toContain("network");
    expect(localizeAgentError("oauth_poll_denied", t)).toContain("denied");
    expect(localizeAgentError("oauth_poll_expired", t)).toContain("expired");
    expect(localizeAgentError("oauth_refresh_failed", t)).toContain("network");
    expect(localizeAgentError("oauth_refresh_rejected", t)).toContain("sign in again");
    expect(localizeAgentError("oauth_refresh_invalid_grant", t)).toContain("sign in again");
    expect(localizeAgentError("oauth_poll_rejected", t)).toContain("rejected");
    expect(localizeAgentError("oauth_endpoint_not_allowlisted", t)).toContain("endpoints");
    expect(
      localizeAgentError("model_provider_oauth_endpoint_not_allowlisted:p_1", t),
    ).toContain("p_1");
    expect(localizeAgentError("oauth_not_startable", t)).toContain("OAuth");
    expect(localizeAgentError("oauth_provider_not_oauth", t)).toContain("OAuth");
    expect(localizeAgentError("oauth_logout_failed", t)).toContain("Sign-out");
    expect(localizeAgentError("oauth_token_persist_failed", t)).toContain("keychain");
    expect(localizeAgentError("oauth_invalid_verification_url", t)).toContain("verification");
    expect(localizeAgentError("oauth_invalid_response", t)).toContain("response");
    // 2026-10-28(复审):浏览器 PKCE flow / token 交换的新哨兵(英文文案)。
    expect(localizeAgentError("oauth_browser_begin_failed", t)).toContain("callback port");
    expect(localizeAgentError("oauth_browser_state_mismatch", t)).toContain("sign in again");
    expect(localizeAgentError("oauth_browser_no_code", t)).toContain("authorization code");
    expect(localizeAgentError("oauth_browser_callback_failed", t)).toContain("callback");
    expect(localizeAgentError("oauth_exchange_failed", t)).toContain("network");
    expect(localizeAgentError("oauth_account_id_missing", t)).toContain("account identity");
    // 2026-10-28(review M2):oauth-only 条目不得落为 api_key(英文文案)。
    expect(
      localizeAgentError("model_provider_api_key_unsupported:p_cgpt0001", t),
    ).toContain("p_cgpt0001");
    expect(
      localizeAgentError("model_provider_api_key_unsupported:p_cgpt0001", t),
    ).toContain("OAuth");
    // 未知 reason 不硬映射,原样透传(新增 reason 忘加 key 时可见)
    expect(localizeAgentError("agent_model_catalog_warning:bogus", t)).toBe(
      "agent_model_catalog_warning:bogus",
    );
  });

  // Phase 3 Task 5 review M5:两条 Chat 哨兵用专用文案与专用插值槽
  // (provider id 不再塞进 {{protocol}});模型 id 含冒号时按**第一个**
  // 冒号切分。
  it("Chat 路由哨兵:专用文案 + 冒号安全切分(M5)", () => {
    const t = tOf();
    const noEndpoint = localizeAgentError("model_provider_chat_no_endpoint:p_00000001", t);
    expect(noEndpoint).toContain("p_00000001");
    expect(noEndpoint).not.toContain("{{"); // 插值已替换
    expect(noEndpoint).not.toContain("protocol");

    const unavailable = localizeAgentError(
      "model_provider_chat_model_unavailable:p_00000001:kimi:for-coding",
      t,
    );
    // provider 段 = 第一个冒号前;模型 id 保留完整(含内部冒号)。
    expect(unavailable).toContain("kimi:for-coding");
    expect(unavailable).toContain("p_00000001");
    expect(unavailable).not.toContain("for-coding;");
  });

  it("passes through non-sentinel errors verbatim", () => {
    const t = tOf();
    expect(localizeAgentError("exit code: 1", t)).toBe("exit code: 1");
    expect(localizeAgentError("agents_timeout:install:abc", t)).toBe("agents_timeout:install:abc");
    expect(localizeAgentError("agents_no_method:explode", t)).toBe("agents_no_method:explode");
    expect(localizeAgentError("", t)).toBe("");
  });
});

// Phase 3 Task 5(review I3):运行期凭据哨兵经 `LlmError::Api` 上抛,文本是
// "API error: <哨兵>"(client.rs 的 Display)—— 剥前缀后走同一套映射;
// 未命中哨兵时**原样返回原文本**(含前缀,旧行为逐字不变)。
describe("localizeChatError", () => {
  it("剥掉 'API error: ' 前缀后按哨兵本地化", () => {
    const t = tOf();
    // zh
    expect(localizeChatError("API error: oauth_expired", t)).toBe("登录已过期,请重新登录");
    expect(localizeChatError("API error: oauth_not_logged_in", t)).toContain("尚未登录");
    expect(localizeChatError("API error: model_provider_not_found:p_123", t)).toContain("p_123");
    // 无前缀的哨兵同样命中(chat_finished 之外的调用面)
    expect(localizeChatError("oauth_expired", t)).toBe("登录已过期,请重新登录");
  });

  it("en locale 同样本地化(不露裸哨兵)", () => {
    setTestLocale("en");
    const t = tOf();
    const localized = localizeChatError("API error: oauth_expired", t);
    expect(localized).toContain("expired");
    expect(localized).not.toContain("oauth_expired");
  });

  it("非哨兵文本原样保留(含前缀与空值)", () => {
    const t = tOf();
    expect(localizeChatError("API error: upstream 500", t)).toBe("API error: upstream 500");
    expect(localizeChatError("exit code: 1", t)).toBe("exit code: 1");
    expect(localizeChatError(undefined, t)).toBe("");
    expect(localizeChatError("", t)).toBe("");
  });
});

// 2026-10-22 台账 #122:`localizeConfigOptimizeError` 从组件文件迁入 lib,
// 并补齐两处缺陷 —— `:<suffix>` 形态的哨兵先抽本体再查表;未命中(裸哨兵 /
// 裸英文技术错误)给通用兜底文案。后端已本地化的指导性文案必须原样透传
// (那是「请手动编辑 …」的处置指引,吞掉就白修了)。
describe("localizeConfigOptimizeError", () => {
  /** 组件侧的真实调用形态:useTranslation("chat") 绑定的 t。 */
  function chatT(): TFunction {
    return (useTranslation("chat") as unknown as { t: TFunction }).t;
  }

  it("命中哨兵 → 中文文案;剥掉 Error 前缀与 <suffix> 后缀", () => {
    const t = chatT();
    expect(localizeConfigOptimizeError("config_optimize_not_authorized", t)).toContain(
      "授权已失效",
    );
    // 壳层可能把原因拼在哨兵后面(如 `:p_1f2e`):整串查表必 miss,先抽本体。
    expect(
      localizeConfigOptimizeError("config_optimize_unknown_proposal:p_1f2e", t),
    ).toContain("找不到这份建议");
    expect(localizeConfigOptimizeError("Error: config_optimize_stale_proposal", t)).toContain(
      "内容已经变了",
    );
  });

  it("未命中(裸哨兵 / 裸英文技术串)→ 通用兜底,不露英文原文", () => {
    const t = chatT();
    for (const raw of [
      "config_optimize_some_future_sentinel",
      "agent_config_apply_proposal join error: task 42 panicked",
      // 2026-10-24:`write: config read failed` 是后端**已不再产出**的旧形态
      // (现为 `write: parse <path>` 等,走诊断前缀透传)。裸技术串仍兜底。
      "some_bare_technical_error",
      "",
    ]) {
      const out = localizeConfigOptimizeError(raw, t);
      expect(out).toContain("配置操作失败");
      expect(out).not.toContain("config_optimize_");
      expect(out).not.toContain("join error");
      expect(out).not.toContain("config read failed");
    }
  });

  it("后端已本地化的指导性文案原样透传(不含配置值,是处置指引)", () => {
    const t = chatT();
    const guidance =
      '顶层键 "hooks" 不允许经 agent_config 修改(该键可让 agent 执行任意命令或提升权限);请提示用户手动编辑 /home/u/.kimi-code/config.toml';
    expect(localizeConfigOptimizeError(guidance, t)).toBe(guidance);
  });

  it("ASCII 诊断串(read/write/parse/restore 前缀)透传路径与类别", () => {
    const t = chatT();
    // Rust 侧已在 sanitize 里剥掉源文本,只留类别 + 路径 —— 吞成通用兜底会
    // 让用户失去「哪个文件 / 什么权限问题」。
    for (const diag of [
      "write: parse /home/u/.kimi-code/config.toml",
      "read /home/u/.kimi-code/config.toml: Permission denied",
      "rename /home/u/.kimi-code/config.toml: No space left",
    ]) {
      expect(localizeConfigOptimizeError(diag, t)).toBe(diag);
    }
    // 非白名单前缀的裸技术串仍走通用兜底(不透出英文原文)。
    const unknown = localizeConfigOptimizeError("some_bare_technical_error", t);
    expect(unknown).not.toContain("some_bare_technical_error");
  });

  it("lib 侧全局 i18n.t(defaultNS=common)也能命中(走 chat: 前缀)", () => {
    expect(localizeConfigOptimizeError("config_optimize_empty_selection", i18n.t)).toContain(
      "还没有勾选",
    );
    expect(localizeConfigOptimizeError("unknown_sentinel", i18n.t)).toContain("配置操作失败");
  });

  it("en locale:兜底文案同样本地化", () => {
    setTestLocale("en");
    const t = chatT();
    const out = localizeConfigOptimizeError("config_optimize_some_future_sentinel", t);
    expect(out).toContain("The config operation failed");
    expect(out).not.toContain("config_optimize_");
  });
});

describe("minor Task4 固定错误链", () => {
  for (const locale of ["zh-CN", "en"] as const) it(`本地化 wrapper 和前缀 (${locale})`, () => {
    setTestLocale(locale);
    for (const code of ["model_provider_model_capability_invalid:bad", "model_provider_model_thinking_effort_invalid:bad", "model_provider_model_thinking_default_invalid:bad", "model_fetch_migration_read_failed", "model_fetch_migration_write_failed", "keychain_vault_schema_unsupported", "keychain_vault_lock_timeout", "keychain_vault_lock_unavailable", "drift_conflict:opencode", "agent_model_sync_conflict:opencode", "agent_model_sync_foreign_owned", "model_library_migration_pending", "agent_model_sync_persist_failed", "snapshot_restore_failed:opencode"]) {
      const raw = code.startsWith("keychain_vault_") ? `Error: keychain set llm_api_key_p_fake: ${code}` : `Error: keychain error: ${code}`;
      const out = localizeAgentError(raw, tOf());
      expect(out).not.toBe(raw);
      expect(out).not.toContain("agents.errors.");
    }
  });
});

describe("P1b Task 5: Native Chat 网关错误哨兵本地化", () => {
  const gatewaySentinels = [
    {
      sentinel: "gateway_unavailable",
      key: "gatewayUnavailable",
      zhHint: "网关",
      enHint: "gateway",
    },
    {
      sentinel: "gateway_route_revoked",
      key: "gatewayRouteRevoked",
      zhHint: "路由",
      enHint: "route",
    },
    {
      sentinel: "chatgpt_subscription_unqualified",
      key: "chatgptSubscriptionUnqualified",
      zhHint: "ChatGPT",
      enHint: "ChatGPT",
    },
  ] as const;

  it("zh-CN 与 en 的真实 settings.json 均存在对应文案且不含裸哨兵", async () => {
    const zhJson = await import("../../../public/locales/zh-CN/settings.json");
    const enJson = await import("../../../public/locales/en/settings.json");
    const zhErrors = zhJson.agents.errors as Record<string, unknown>;
    const enErrors = enJson.agents.errors as Record<string, unknown>;
    for (const item of gatewaySentinels) {
      const zhText = zhErrors[item.key];
      const enText = enErrors[item.key];
      expect(typeof zhText).toBe("string");
      expect(typeof enText).toBe("string");
      expect((zhText as string).length).toBeGreaterThan(0);
      expect((enText as string).length).toBeGreaterThan(0);
      expect(zhText as string).not.toContain(item.sentinel);
      expect(enText as string).not.toContain(item.sentinel);
    }
  });

  for (const locale of ["zh-CN", "en"] as const) {
    it(`localizeAgentError 与 localizeChatError 在 ${locale} 下本地化原始及前缀形态`, () => {
      setTestLocale(locale);
      const t = tOf();
      for (const item of gatewaySentinels) {
        const expectedHint = locale === "zh-CN" ? item.zhHint : item.enHint;
        for (const raw of [
          item.sentinel,
          `Error: ${item.sentinel}`,
          `API error: ${item.sentinel}`,
        ]) {
          const viaAgent = localizeAgentError(raw, t);
          expect(viaAgent).not.toBe(raw);
          expect(viaAgent).not.toContain(item.sentinel);
          expect(viaAgent).not.toContain("agents.errors.");
          expect(viaAgent.toLowerCase()).toContain(expectedHint.toLowerCase());

          // lib 层全局 i18n.t (defaultNS = common) 与绑定 settings 的 t 均应命中
          for (const chatT of [t, i18n.t]) {
            const viaChat = localizeChatError(raw, chatT);
            expect(viaChat).not.toBe(raw);
            expect(viaChat).not.toContain(item.sentinel);
            expect(viaChat).not.toContain("agents.errors.");
            expect(viaChat.toLowerCase()).toContain(expectedHint.toLowerCase());
          }
        }
      }
      setTestLocale("zh-CN");
    });
  }
});

describe("R1-4: 裸模型/凭据哨兵 (model_disabled / model_unsupported / credential_missing) 本地化", () => {
  const bareSentinels = [
    {
      sentinel: "model_disabled",
      key: "modelDisabledBare",
      zhHint: "停用",
      enHint: "disabled",
    },
    {
      sentinel: "model_unsupported",
      key: "modelUnsupported",
      zhHint: "不受支持",
      enHint: "unsupported",
    },
    {
      sentinel: "credential_missing",
      key: "credentialMissing",
      zhHint: "凭据",
      enHint: "credentials",
    },
  ] as const;

  it("zh-CN 与 en 的 settings.json 和 kaya-cli settings.yml 保持键存在且文案一致", async () => {
    const { readFileSync } = await import("node:fs");
    const { resolve } = await import("node:path");
    const zhJson = await import("../../../public/locales/zh-CN/settings.json");
    const enJson = await import("../../../public/locales/en/settings.json");
    const zhErrors = zhJson.agents.errors as Record<string, unknown>;
    const enErrors = enJson.agents.errors as Record<string, unknown>;
    const zhYml = readFileSync(
      resolve(__dirname, "../../../crates/kaya-cli/locales/zh-CN/settings.yml"),
      "utf8",
    );
    const enYml = readFileSync(
      resolve(__dirname, "../../../crates/kaya-cli/locales/en/settings.yml"),
      "utf8",
    );

    for (const item of bareSentinels) {
      const zhText = zhErrors[item.key];
      const enText = enErrors[item.key];
      expect(typeof zhText).toBe("string");
      expect(typeof enText).toBe("string");
      expect((zhText as string).length).toBeGreaterThan(0);
      expect((enText as string).length).toBeGreaterThan(0);
      expect(zhText as string).not.toContain(item.sentinel);
      expect(enText as string).not.toContain(item.sentinel);
      expect(zhYml).toContain(`    ${item.key}: ${zhText as string}`);
      expect(enYml).toContain(`    ${item.key}: ${enText as string}`);
    }
  });

  for (const locale of ["zh-CN", "en"] as const) {
    it(`localizeAgentError 与 localizeChatError 在 ${locale} 下本地化三种裸哨兵`, () => {
      setTestLocale(locale);
      const t = tOf();
      for (const item of bareSentinels) {
        const expectedHint = locale === "zh-CN" ? item.zhHint : item.enHint;
        for (const raw of [
          item.sentinel,
          `Error: ${item.sentinel}`,
          `API error: ${item.sentinel}`,
        ]) {
          const viaAgent = localizeAgentError(raw, t);
          expect(viaAgent).not.toBe(raw);
          expect(viaAgent).not.toContain(item.sentinel);
          expect(viaAgent).not.toContain("agents.errors.");
          expect(viaAgent.toLowerCase()).toContain(expectedHint.toLowerCase());

          for (const chatT of [t, i18n.t]) {
            const viaChat = localizeChatError(raw, chatT);
            expect(viaChat).not.toBe(raw);
            expect(viaChat).not.toContain(item.sentinel);
            expect(viaChat).not.toContain("agents.errors.");
            expect(viaChat.toLowerCase()).toContain(expectedHint.toLowerCase());
          }
        }
      }
      setTestLocale("zh-CN");
    });
  }
});
