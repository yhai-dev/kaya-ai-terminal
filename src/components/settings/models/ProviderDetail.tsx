// 供应商分层 Task 12(2026-10-16)—— 设置页「模型」tab 右栏供应商详情,
// 三个分区:
//   1. 认证:auth_kind 选择器(2026-10-17 Phase 3 Task 4 起可两态切换 ——
//      目录条目声明 oauth 且非 coming 才可选)+ API Key 输入 / OAuth 状态卡
//      (登录 → pending(user_code + 验证链接)→ authorized;token 绝不进
//      前端,只渲染状态与哨兵文案)。
//   2. 协议端点:chat / anthropic / openai 三切片(base_url + enabled;
//      chat 带思考 / 上下文条数附加字段,openai 带 wire 能力)。
//      (推理模型表单项已删,2026-10-19 —— Rust 聊天链路从不读
//      reasoning_model,仅审计 judge 消费,空值走 buildJudgeModel fallback;
//      数据结构不动。)
//   3. 模型列表:行级增删 + enabled + vision 三态;支持目录预填与显式在线
//      查找,结果只进草稿;最近获取时间与固定错误类别走本地化文案。
// 纯展示组件:草稿状态与保存 / 删除 / 抓取 / OAuth 动作的副作用都在壳
// (SettingsModels);本组件只做目录查询(共享缓存)与 pending 轮询。
// 例外:连通性自检(2026-10-20 批次一 Task 7)的 invoke 就地发生 —— 它是
// 只读一次性探测(不写库、无状态),组件自带 testing / 结果 state,不必
// 经壳中转。

import { useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import { litellmVisionLookup, effectiveVisionSupport, catalogProviderFor, catalogThinkingEfforts } from "../../../lib/imageCapability";
import {
  endpointEnabled,
  formatContextWindow,
  gatewayOpenAiSlices,
  isChatgptUpstreamProvider,
  modelProtocolCovers,
  modelProviderTestConnection,
  parseContextWindowTokens,
  type TestConnectionOutcome,
  type VisionKind,
  type WireKind,
} from "../../../lib/modelLibrary";
import { useProviderCatalog } from "../../../lib/providerCatalog";
import { localizeAgentError } from "../../../lib/agentErrors";
import {
  OAUTH_POLL_INTERVAL_MS,
  refreshOAuthStatus,
} from "../../../lib/oauthStates";
import type { ProviderOAuthStatus } from "../../../lib/providerOauth";
import { openExternalUrl } from "../../../lib/tauri";
import {
  DEFAULT_CHAT_SLICE,
  catalogToProvider,
  draftModelId,
  providerToDraft,
  type ModelRowDraft,
  THINKING_EFFORT_WORDS,
  orderCapabilities,
  orderEfforts,
  stripThinkingCapabilities,
  type ProviderDraft,
} from "./providerDraft";
import { ModelCandidatePicker } from "./ModelCandidatePicker";
import { ProviderGatewayStatus } from "./ProviderGatewayStatus";

/**
 * Task 2 固定错误码 → i18n reason key(去掉 `model_fetch_` 前缀后的形态)。
 * 覆盖**用户可达**的错误码全集;`unsupported_protocol` 是内部不可达护栏
 * (只有 merge 的探测协议参数被改错才会出现,不来自任何用户配置 / 上游
 * 响应),不映射,走通用文案。
 */
const FETCH_ERROR_REASONS: Record<string, string> = {
  timeout: "timeout",
  network: "network",
  auth: "auth",
  http_status: "httpStatus",
  missing_key: "missingKey",
  no_endpoint: "noEndpoint",
  auth_unsupported: "authUnsupported",
  response_too_large: "responseTooLarge",
  invalid_response: "invalidResponse",
  paginated: "paginated",
  empty: "empty",
  too_many_models: "tooManyModels",
  invalid_model_id: "invalidModelId",
  // 2026-10-22(#127):整份响应全是凭据形态 id —— 与「id 真的非法」分开,
  // 否则用户拿不到「上游配置错了」这一可行动信号。
  secret_like_ids_only: "secretLikeIdsOnly",
  duplicate_model: "duplicateModel",
  invalid_base_url: "invalidBaseUrl",
  // OAuth 凭据预检(Phase 3 review Important):Rust 侧归一到 fetch 码族,
  // 此前这些码没有映射 → 用户看到「未知原因」。
  oauth_not_logged_in: "oauthNotLoggedIn",
  oauth_expired: "oauthExpired",
  oauth_reauth_required: "oauthReauthRequired",
  oauth_refresh_failed: "oauthRefreshFailed",
  oauth_endpoint_not_allowlisted: "oauthEndpointNotAllowlisted",
  oauth_unavailable: "oauthUnavailable",
  // 2026-10-21(review Important #1):连通性自检的**本地**失败哨兵 ——
  // 读库失败 / keychain 读失败与网络无关,不得显示成「网络请求失败」。
  library_read_failed: "libraryReadFailed",
  keychain_failed: "keychainFailed",
  migration_failed: "migrationFailed",
  migration_read_failed: "migrationReadFailed",
  migration_write_failed: "migrationWriteFailed",
  // 2026-10-27(OpenAI ChatGPT 订阅):该上游没有可依赖的模型清单端点 ——
  // 在线发现零网络拒绝,模型清单走编译期静态目录。
  static_catalog_only: "staticCatalogOnly",
  stale: "stale",
  busy: "busy",
  model_library_migration_pending: "migrationFailed",
};

/** 早期版本把 provider_auth 的哨兵原样写进 models_fetch_error —— 旧库值
 *  的兼容映射(无需用户清库)。 */
const LEGACY_OAUTH_FETCH_REASONS: Record<string, string> = {
  oauth_not_logged_in: "oauthNotLoggedIn",
  oauth_expired: "oauthExpired",
  oauth_refresh_rejected: "oauthReauthRequired",
  oauth_refresh_invalid_grant: "oauthReauthRequired",
  oauth_refresh_failed: "oauthRefreshFailed",
  oauth_endpoint_not_allowlisted: "oauthEndpointNotAllowlisted",
  oauth_not_startable: "oauthUnavailable",
};

/**
 * fetch 结果 / 拒绝错误码 → 用户可见文案(2026-10-17 Phase 2 Task 3)。
 * 覆盖 Task 2 用户可达固定错误码;`model_provider_not_found:<id>`(未保存 /
 * 已被删的条目上点刷新)与未识别码(含内部护栏 `unsupported_protocol`)回落
 * 通用文案 —— 永不把裸 sentinel 上屏。
 */
function localizeFetchError(code: string, t: TFunction): string {
  if (code.trim().startsWith("model_provider_not_found:")) {
    return t("llm.modelsFetchErrorReason.notFound");
  }
  const trimmed = code.trim();
  const bare = trimmed.replace(/^model_fetch_/, "");
  const reason =
    FETCH_ERROR_REASONS[bare] ?? LEGACY_OAUTH_FETCH_REASONS[trimmed];
  return t(`llm.modelsFetchErrorReason.${reason ?? "unknown"}`);
}

/**
 * 连通性自检结果 → 用户可见文案(2026-10-20 批次一 Task 7)。
 * 语义照 CC Switch `stream_check.rs`:**任何 HTTP 响应都算端点可达** ——
 * 401/403 归「端点可达,凭据可能无效」,不判「连不上」。
 * 预检类失败(无端点 / 非法 base_url / 远程缺 key)**根本没发请求**,
 * 复用模型发现那套 `model_fetch_*` reason 文案(比笼统的「网络不可达」
 * 更可诊断)。
 */
function testConnectionBadgeText(
  outcome: TestConnectionOutcome,
  t: TFunction,
): string {
  switch (outcome.status) {
    case "ok":
      return t("llm.testConnectionOk", { ms: outcome.latency_ms ?? 0 });
    case "auth":
      return t("llm.testConnectionAuth");
    case "http_status": {
      // error 形如 "http_status:500" —— 拆出 code 插值;形状异常时兜底 "-"。
      const matched = /^http_status:(\d+)$/.exec(outcome.error ?? "");
      return t("llm.testConnectionHttpStatus", { code: matched?.[1] ?? "-" });
    }
    case "timeout":
      return t("llm.testConnectionTimeout");
    case "skipped_oauth":
      // 2026-10-21(review I6):带哨兵的跳过(端点不在官方白名单等)——
      // 「再登录也修不好」的原因必须显示精确文案,不能一律说「请先登录」
      // (用户反复登录仍不见好 = 死循环)。哨兵复用模型发现那套 reason 表。
      if (outcome.error) {
        return localizeFetchError(outcome.error, t);
      }
      return t("llm.testConnectionSkippedOauth");
    case "skipped_static_catalog":
      // 2026-10-28(复审 Important #2):static-only provider(ChatGPT 订阅)没有
      // 可依赖的模型清单端点 —— 中性说明,不显示成网络 / HTTP 失败。
      return t("llm.testConnectionSkippedStaticCatalog");
    case "network":
    default:
      // 预检类失败(无端点 / 非法 base_url / 远程缺 key / 认证方式不支持 /
      // 本地读库失败 / keychain 失败)**根本没发请求** —— 复用模型发现那套
      // reason 文案(比笼统的「网络不可达」可诊断:本地故障说成「网络不可达」
      // 是**事实性错误**)。传输类失败(model_fetch_network /
      // model_fetch_timeout)走各自的六态文案,不进这套映射。
      if (isPreflightFetchError(outcome.error)) {
        return localizeFetchError(outcome.error ?? "", t);
      }
      return t("llm.testConnectionNetwork");
  }
}

/**
 * 预检类失败哨兵(零网络,请求根本没发出去)—— 复用模型发现的 reason 文案。
 *
 * `model_provider_not_found:<id>` 是**前缀**形态(带 id 插值),集合查表
 * 匹配不到 —— 单列前缀判定(2026-10-21 review Important #1:此前它落到
 * 笼统的「网络不可达」,而 `localizeFetchError` 本来就有 `notFound` 文案
 * 「供应商尚未保存或已被删除」,只是被集合闸挡住了)。
 */
const PREFLIGHT_FETCH_ERRORS = new Set([
  "model_fetch_no_endpoint",
  "model_fetch_missing_key",
  "model_fetch_invalid_base_url",
  "model_fetch_auth_unsupported",
  "model_fetch_library_read_failed",
  "model_fetch_keychain_failed",
  "model_fetch_migration_failed",
  "model_fetch_migration_read_failed",
  "model_fetch_migration_write_failed",
  // 2026-10-27(OpenAI ChatGPT 订阅):无模型清单端点 —— 零网络拒绝,不是
  // 「网络不可达」。
  "model_fetch_static_catalog_only",
]);

/** 预检失败哨兵判定:精确集合 + not-found 前缀形态。 */
function isPreflightFetchError(error: string | null | undefined): boolean {
  if (!error) return false;
  if (error.startsWith("model_provider_not_found:")) return true;
  return PREFLIGHT_FETCH_ERRORS.has(error);
}

/**
 * OAuth 状态卡(Phase 3 Task 4 裁决 6)—— draft.authKind === "oauth" 时
 * 显示。状态机:
 *   idle          → 「登录」(草稿脏 / 未保存 → disabled + 「请先保存」);
 *   pending       → user_code(可复制)+ 验证链接(外链打开)+ 取消;
 *   authorized    → 「已登录」+ 重新登录 + 退出登录;
 *   denied / expired / error → 对应文案(error 走 localizeAgentError)+ 重新登录。
 * UI 只渲染 user_code / verification_url / 本地化哨兵 —— 结构上无 token。
 */
function OAuthCard({
  status,
  busy,
  needsSave,
  onLogin,
  onCancel,
  onLogout,
}: {
  status: ProviderOAuthStatus | null;
  /** start / cancel / logout 在途(按钮禁用,防连点)。 */
  busy: boolean;
  /** 草稿脏 / 条目未保存:start 读的是库状态,先保存才能登录。 */
  needsSave: boolean;
  onLogin: () => void;
  onCancel: () => void;
  onLogout: () => void;
}) {
  const { t } = useTranslation(["settings", "errors"]);
  const state = status?.state ?? "idle";
  const loginDisabled = busy || needsSave;
  return (
    <div className="settings-oauth-card" data-testid="settings-oauth-card">
      {state === "pending" ? (
        <>
          {/* pending 但 user_code 缺失(防御:非状态形状 / 未来 Rust 侧
              变化)时,user_code 行整行不渲染 —— 但 hint 与取消入口恒在,
              用户不会卡在既无对照码又无取消的死角(review M-3)。 */}
          {status?.user_code && (
            <div className="form-row">
              <label>{t("llm.oauthUserCode")}</label>
              <div className="input-with-btn">
                <code
                  className="settings-oauth-code"
                  data-testid="settings-oauth-user-code"
                >
                  {status.user_code}
                </code>
                <button
                  className="ghost-btn"
                  data-testid="settings-oauth-copy-code"
                  onClick={() => {
                    // 复制失败(无 clipboard 权限 / 非安全上下文)静默 —— 码本体
                    // 已上屏,可手抄。
                    navigator.clipboard
                      ?.writeText(status.user_code ?? "")
                      .catch(() => {});
                  }}
                >
                  {t("llm.oauthCopyCode")}
                </button>
              </div>
            </div>
          )}
          {status?.verification_url && (
            <div className="form-row">
              <button
                className="ghost-btn"
                data-testid="settings-oauth-open-url"
                onClick={() => {
                  // 外链统一出口(tauri.ts 的 scheme allowlist + fire-and-forget);
                  // 返回 false(被拒 / 打开失败)不弹错,用户可手动复制链接。
                  void openExternalUrl(status.verification_url ?? "");
                }}
              >
                {t("llm.oauthOpenUrl")}
              </button>
            </div>
          )}
          <div className="hint hint--sub" data-testid="settings-oauth-pending-hint">
            {/* 2026-10-27(OpenAI ChatGPT 订阅):浏览器 PKCE flow 没有
                对照码 —— 提示文案换成「在浏览器里登录」那一版。 */}
            {status?.user_code
              ? t("llm.oauthPendingHint")
              : t("llm.oauthPendingHintBrowser")}
          </div>
          <div className="settings-oauth-actions">
            <button
              className="ghost-btn"
              data-testid="settings-oauth-cancel"
              disabled={busy}
              onClick={onCancel}
            >
              {t("llm.oauthCancel")}
            </button>
          </div>
        </>
      ) : state === "authorized" ? (
        <>
          <div className="hint" data-testid="settings-oauth-authorized">
            {t("llm.oauthAuthorized")}
          </div>
          <div className="settings-oauth-actions">
            <button
              className="ghost-btn"
              data-testid="settings-oauth-relogin"
              disabled={loginDisabled}
              onClick={onLogin}
            >
              {t("llm.oauthRelogin")}
            </button>
            <button
              className="ghost-btn ghost-btn--danger"
              data-testid="settings-oauth-logout"
              disabled={busy}
              onClick={onLogout}
            >
              {t("llm.oauthLogout")}
            </button>
          </div>
          {/* review M-4:authorized + 草稿脏(needsSave)时「重新登录」禁用 ——
              同分支给原因提示,不让用户面对无解释的灰按钮(分支互斥,
              testid 与末分支不会同时出现)。 */}
          {needsSave && (
            <div className="hint hint--sub" data-testid="settings-oauth-save-first">
              {t("llm.oauthSaveFirst")}
            </div>
          )}
        </>
      ) : (
        <>
          {state === "denied" && (
            <div className="hint" data-testid="settings-oauth-denied">
              {t("llm.oauthDenied")}
            </div>
          )}
          {state === "expired" && (
            <div className="hint" data-testid="settings-oauth-expired">
              {t("llm.oauthExpired")}
            </div>
          )}
          {state === "error" && (
            <div className="hint" data-testid="settings-oauth-error">
              {status?.error ? localizeAgentError(status.error, t) : t("llm.oauthError")}
            </div>
          )}
          <div className="settings-oauth-actions">
            <button
              className="primary-btn"
              data-testid={state === "idle" ? "settings-oauth-login" : "settings-oauth-relogin"}
              disabled={loginDisabled}
              onClick={onLogin}
            >
              {state === "idle" ? t("llm.oauthLogin") : t("llm.oauthRelogin")}
            </button>
            {/* review I:过期 / 出错 / 被拒时也给一条本地清理出口 —— 凭据
                状态若损坏(重启后不再自动重登),否则用户只能删整个
                provider。logout 幂等,不碰库里的 auth_kind。 */}
            {(state === "expired" || state === "error" || state === "denied") && (
              <button
                className="ghost-btn ghost-btn--danger"
                data-testid="settings-oauth-clear"
                disabled={busy}
                onClick={onLogout}
              >
                {t("llm.oauthLogout")}
              </button>
            )}
          </div>
          {needsSave && (
            <div className="hint hint--sub" data-testid="settings-oauth-save-first">
              {t("llm.oauthSaveFirst")}
            </div>
          )}
        </>
      )}
      <div className="hint hint--sub">{t("llm.oauthLoginHint")}</div>
    </div>
  );
}

export function ProviderDetail({
  draft,
  saving,
  fetching,
  showKey,
  modelsFetchedAt,
  modelsFetchError,
  onlineIds,
  savedRows = [],
  boundModelIds = [],
  excludedIds = [],
  discoveryNeedsSave,
  onPickModels,
  candidateEpoch,
  saveBlocked,
  skippedSecretIds,
  oauthStatus,
  oauthBusy,
  oauthNeedsSave,
  existsInLibrary,
  onDraftChange,
  onAuthKindChange,
  onApiKeyEdit,
  onToggleShowKey,
  onRefreshModels,
  onOAuthLogin,
  onOAuthCancel,
  onOAuthLogout,
  onSave,
  onDelete,
  paidAccess,
  builtinThinkingAvailable,
}: {
  draft: ProviderDraft;
  saving: boolean;
  /** 本 provider 的在线抓取在途(按钮禁用 + 「刷新中…」)。 */
  fetching: boolean;
  showKey: boolean;
  /** 模型清单最近获取时间 / 失败原因(库里的持久值 + 壳侧 reject 覆盖)。 */
  modelsFetchedAt?: string | null;
  modelsFetchError?: string | null;
  onlineIds?: string[] | null;
  savedRows?: ModelRowDraft[];
  boundModelIds?: string[];
  excludedIds?: string[];
  discoveryNeedsSave?: boolean;
  onPickModels?: (rows: ModelRowDraft[], restoring: boolean) => void;
  candidateEpoch?: number;
  saveBlocked?: boolean;
  /** 最近一次抓取中因「key 形态」被定向拒绝而跳过的条目数(2026-10-22):
   *  wire 上只有计数、没有 id 原文 —— 本组件只报数,不列条目。
   *  0 / 缺省 = 本次刷新没有跳过条目。 */
  skippedSecretIds?: number;
  /** 本 provider 的 OAuth 状态(易失缓存,壳侧读取;null = 未载)。 */
  oauthStatus: ProviderOAuthStatus | null;
  /** OAuth 动作在途(start / cancel / logout)。 */
  oauthBusy: boolean;
  /** 条目已在库(草稿 id 能在库镜像里找到)。刷新模型走的是库命令,
   *  未落库的新条目不提供刷新(避免必然的 not-found 文案)。 */
  existsInLibrary: boolean;
  /** 草稿脏 / 条目未保存 → 登录禁用(start 读库状态)。 */
  oauthNeedsSave: boolean;
  /** 内置条目详情的升级指引(付费门)与 thinking 开关可用性。 */
  paidAccess: boolean;
  builtinThinkingAvailable: boolean;
  onDraftChange: (next: ProviderDraft) => void;
  /** 认证方式显式切换(壳侧记 auth_kind dirty 标记 —— 未脏时 upsert 不回
   *  传该键,防把既存 oauth 洗成 api_key)。 */
  onAuthKindChange: (kind: ProviderDraft["authKind"]) => void;
  /** key 输入框编辑(壳侧记 dirty 标记 —— 在途回填不得覆盖手输)。 */
  onApiKeyEdit: (value: string) => void;
  onToggleShowKey: () => void;
  /** 手动刷新模型清单(壳侧单飞;无 timer、无轮询)。 */
  onRefreshModels: () => void;
  /** OAuth 动作(副作用全在壳:start / cancel / logout;重新登录同 start)。 */
  onOAuthLogin: () => void;
  onOAuthCancel: () => void;
  onOAuthLogout: () => void;
  onSave: () => void;
  onDelete: () => void;
}) {
  const { t } = useTranslation(["settings", "errors"]);
  const isBuiltin = draft.id === "builtin";
  // 无 preset 的自定义供应商也要加载目录:视觉能力会按完整 base_url
  // 反查;订阅共享缓存保证冷启动加载完成后本组件重新渲染。
  const providerCatalog = useProviderCatalog();
  const lookupContext = useMemo(() => catalogProviderFor(providerCatalog ?? [], draft.preset_id,
    [draft.chat?.base_url, draft.openai?.base_url, draft.anthropic?.base_url]) ?? null,
    [providerCatalog, draft.preset_id, draft.chat?.base_url, draft.openai?.base_url, draft.anthropic?.base_url]);
  const contractPending = !!draft.preset_id && providerCatalog === null;
  const catalogEntry =
    lookupContext?.id === draft.preset_id ? lookupContext : null;
  // pending 期间每 2s 拉一次状态(仅 pending;落定 / 卸载即停)。轮询只在
  // 用户登录 flow 存活期间跑,与 Rust 侧 poll 任务的生命周期一致。
  const oauthState = oauthStatus?.state;
  useEffect(() => {
    if (draft.authKind !== "oauth" || oauthState !== "pending") return;
    const id = setInterval(() => {
      void refreshOAuthStatus(draft.id);
    }, OAUTH_POLL_INTERVAL_MS);
    return () => clearInterval(id);
  }, [draft.id, draft.authKind, oauthState]);
  // 认证方式可选两态的条件(裁决 5):目录条目声明 oauth,且非 coming 才能
  // 选 oauth;coming 只置灰留位。已是 oauth 的既存条目即使目录快照缺项也
  // 保留两态(否则用户无法切回去)。
  const oauthComing = catalogEntry?.oauth?.coming === true;
  // 2026-10-28(OpenAI ChatGPT 订阅固定契约):ChatGPT 订阅的端点与协议是**固定
  // 契约**(唯一上游 = ChatGPT Responses backend;Codex 原生 Responses,
  // Kimi Code / OpenCode Chat→Responses,Claude Code Anthropic→Responses)
  // —— 不渲染可编辑 / 可停用的三切片控件(改坏了整条接入就废了)。
  // 草稿数据仍保留并照常保存(Rust 写盘漏斗另有一道强制)。
  // 特殊上游事实来自目录,未加载时先锁住 preset 编辑并显示占位。
  const chatgptContract = isChatgptUpstreamProvider(draft);
  const [candidatePicker, setCandidatePicker] = useState<{ source: "catalog" | "online"; epoch?: number } | null>(null);
  const candidateSource = candidatePicker?.epoch === candidateEpoch ? candidatePicker?.source : undefined;
  const savedExactIds = new Set(savedRows.map((row) => row.id.trim()));
  const savedPlanIds = new Set(savedRows.map((row) => draftModelId(draft, row)));
  const draftPlanIds = new Set(draft.models.map((row) => draftModelId(draft, row)));
  const excluded = new Set(excludedIds);
  const onlineRows: ModelRowDraft[] = (onlineIds ?? []).map((id) => ({ id, source: "auto", enabled: true, vision: "auto" }));
  const catalogRows = catalogEntry && candidateSource === "catalog"
    ? providerToDraft(catalogToProvider(catalogEntry, draft.id)).models : [];
  const candidates = (candidateSource === "catalog" ? catalogRows : onlineRows)
    .filter((row) => {
      const id = row.id.trim();
      return !draftPlanIds.has(id) && !savedPlanIds.has(id) && !savedExactIds.has(id) && !excluded.has(id);
    });
  const removedInDraft = savedRows.filter((row) => !draftPlanIds.has(draftModelId(draft, row)));
  const restoreRow = (id: string): ModelRowDraft => draft.models.find((row) => draftModelId(draft, row) === id)
    ?? { id, source: "auto", enabled: true, vision: "auto" };
  // 2026-10-27(OpenAI ChatGPT 订阅):**oauth-only** 目录条目没有 API Key
  // 那条路 —— 选择器不渲染 api_key 选项(否则用户能切到一个永远登录不了
  // 的形态)。同时支持两种认证方式的条目(如 Kimi Coding Plan)两态都在。
  //
  // 冷缓存不推断认证方式,目录就绪再提供真实选项。
  const oauthOnly =
    contractPending || chatgptContract ||
    (catalogEntry?.auth_kinds?.includes("oauth") === true &&
      !catalogEntry?.auth_kinds?.includes("api_key"));
  const catalogSupportsOauth = catalogEntry?.auth_kinds?.includes("oauth") === true;
  const canSwitchAuthKind = draft.authKind === "oauth" || catalogSupportsOauth;
  // chat Base URL 占位符(2026-10-22):优先取该 preset 在目录里的真实端点
  // (chat → openai → anthropic 首个声明)作提示;无 preset / 目录缺端点时
  // 回退中性示例值。此前通用占位符逐字等于 `https://api.openai.com/v1` —
  // 与 OpenAI 预设的真实填入值一模一样,空输入框会被误读成「已预设」。
  const chatBaseUrlPlaceholder =
    catalogEntry?.endpoints.chat?.base_url ||
    catalogEntry?.endpoints.openai?.base_url ||
    catalogEntry?.endpoints.anthropic?.base_url ||
    t("llm.baseUrlPlaceholder");
  // 固定契约只展示目录 canonical 值,不回显可能已漂移的草稿 URL。
  const chatgptUpstreamUrl =
    catalogEntry?.endpoints.openai?.base_url ||
    t("llm.catalogLoading");

  // —— 连通性自检(2026-10-20 批次一 Task 7)——
  // 手动触发(无 timer、无轮询);命令恒 resolve,失败语义在 status / error。
  // OAuth provider 未登录 / 过期 → 按钮禁用 + 直接显示「请先登录」,
  // **不发请求**(零网络);命令侧的 skipped_oauth 是兜底(IPC 直调路径)。
  const [testing, setTesting] = useState(false);
  const [testResult, setTestResult] = useState<TestConnectionOutcome | null>(null);
  // 切换供应商时清掉上一家的结果(避免旧徽标挂在新条目上)。
  const testProviderIdRef = useRef(draft.id);
  // 同 tick 连点闸(ref 而非 state —— setState 同 tick 不生效)。
  const testingRef = useRef(false);
  useEffect(() => {
    if (testProviderIdRef.current === draft.id) return;
    testProviderIdRef.current = draft.id;
    setTestResult(null);
    setTesting(false);
    // 2026-10-21 review Minor #4:ref 闸也要复位 —— 否则上一次请求未落定
    // 时切到新供应商,新供应商的第一次点击会被 testingRef 静默吞掉
    // (按钮不响应、无任何反馈)。
    testingRef.current = false;
  }, [draft.id]);
  // OAuth 登录态(与 OAuth 卡同数据源):null = 未载 → 视同「未登录」。
  const oauthLoggedIn = (oauthStatus?.state ?? "idle") === "authorized";
  const oauthSkipTest = draft.authKind === "oauth" && !oauthLoggedIn;

  const runTestConnection = async () => {
    // ref 闸(不只是 state):React 的 setState 在同一 tick 内不生效,
    // 连点两下会用同一个陈旧的 testing=false 闭包各发一次请求。
    if (testingRef.current || !existsInLibrary || oauthSkipTest) return;
    const providerId = draft.id;
    testingRef.current = true;
    setTesting(true);
    try {
      const outcome = await modelProviderTestConnection(providerId);
      // 迟到结果(用户已切到别的供应商)丢弃。
      if (testProviderIdRef.current === providerId) setTestResult(outcome);
    } catch {
      // 命令恒 resolve,走到这里是 IPC 层异常(join error 等)—— 不把原始
      // 错误串上屏,统一落「网络不可达」。
      if (testProviderIdRef.current === providerId) {
        setTestResult({ status: "network", latency_ms: null, error: null });
      }
    } finally {
      testingRef.current = false;
      if (testProviderIdRef.current === providerId) setTesting(false);
    }
  };

  // 「测试连接」入口(渲染进「接入状态」卡内 —— 2026-10-21 review
  // Minor #3:同卡,不再是卡外的孤儿行)。
  const testConnectionRow = (
    <div className="settings-models-fetch-row" data-testid="settings-test-connection-row">
      <button
        className="ghost-btn"
        data-testid="settings-test-connection"
        disabled={
          testing || !existsInLibrary || oauthSkipTest || chatgptContract
        }
        onClick={() => void runTestConnection()}
      >
        {testing ? t("llm.testingConnection") : t("llm.testConnection")}
      </button>
      {(oauthSkipTest || chatgptContract || testResult) && (
        <span
          className="hint hint--sub"
          data-testid="settings-test-connection-result"
        >
          {chatgptContract
            ? // static-only(ChatGPT 订阅):零网络,中性说明(优先于「请先登录」
              // —— 登录后也测不了,别让用户反复登录)。
              t("llm.testConnectionSkippedStaticCatalog")
            : oauthSkipTest
              ? t("llm.testConnectionSkippedOauth")
              : testResult
                ? testConnectionBadgeText(testResult, t)
                : ""}
        </span>
      )}
    </div>
  );

  const setChat = (patch: Partial<NonNullable<ProviderDraft["chat"]>>) =>
    onDraftChange({ ...draft, chat: { ...(draft.chat ?? DEFAULT_CHAT_SLICE), ...patch } });
  const setAnthropic = (
    patch: Partial<NonNullable<ProviderDraft["anthropic"]>>,
  ) =>
    onDraftChange({
      ...draft,
      anthropic: { ...(draft.anthropic ?? { base_url: "" }), ...patch },
    });
  const setOpenai = (patch: Partial<NonNullable<ProviderDraft["openai"]>>) =>
    onDraftChange({
      ...draft,
      openai: { ...(draft.openai ?? { base_url: "" }), ...patch },
    });
  /** 切片启用 / 停用:停用保留字段值(enabled:false,重新启用原样恢复);
   *  启用 null 切片给空默认让用户填。 */
  const setSliceEnabled = (
    slice: "chat" | "anthropic" | "openai",
    on: boolean,
  ) => {
    if (slice === "chat") {
      onDraftChange({
        ...draft,
        chat: on
          ? { ...(draft.chat ?? { ...DEFAULT_CHAT_SLICE }), enabled: true }
          : draft.chat
            ? { ...draft.chat, enabled: false }
            : null,
      });
    } else if (slice === "anthropic") {
      onDraftChange({
        ...draft,
        anthropic: on
          ? { ...(draft.anthropic ?? { base_url: "" }), enabled: true }
          : draft.anthropic
            ? { ...draft.anthropic, enabled: false }
            : null,
      });
    } else {
      onDraftChange({
        ...draft,
        openai: on
          ? { ...(draft.openai ?? { base_url: "" }), enabled: true }
          : draft.openai
            ? { ...draft.openai, enabled: false }
            : null,
      });
    }
  };

  const setModelRow = (i: number, patch: Partial<ProviderDraft["models"][number]>) =>
    onDraftChange({
      ...draft,
      models: draft.models.map((m, j) => (j === i ? { ...m, ...patch } : m)),
    });

  /** 清除全部思考显式来源,保留视频 / 音频等其它能力;计算字段也删除,
   *  等保存后的 Rust 读路径按目录重新填充,避免旧的显式结果残留在草稿。 */
  const clearThinkingDeclaration = (i: number) =>
    onDraftChange({
      ...draft,
      models: draft.models.map((m, j) => {
        if (j !== i) return m;
        const next = { ...m };
        delete next.thinking;
        delete next.thinking_efforts;
        delete next.thinking_default;
        delete next.effective_thinking;
        delete next.effective_thinking_efforts;
        const caps = stripThinkingCapabilities(next.capabilities);
        if (caps) next.capabilities = caps;
        else delete next.capabilities;
        return next;
      }),
    });

  // —— 思考档位 / 能力编辑(2026-10-24)——
  // 「当前生效的档位」:显式声明非空取显式;否则按草稿目录上下文重算,
  // 不复用可能来自旧显式集合的 Rust 副本。点任一颗 chip 把**当前生效集合**
  // 固化成显式声明(与服务端优先级链同口径:显式 > 目录)。
  const effectiveEfforts = (m: ProviderDraft["models"][number]) =>
    m.thinking_efforts && m.thinking_efforts.length > 0
      ? m.thinking_efforts
      : catalogThinkingEfforts(lookupContext, m.id);

  const toggleEffort = (i: number, word: string) => {
    const m = draft.models[i];
    if (!m) return;
    const base = effectiveEfforts(m);
    const next = base.includes(word)
      ? base.filter((w) => w !== word)
      : [...base, word];
    const ordered = orderEfforts(next);
    // 默认档不在新集合里 → 一并清掉(Rust 侧会拒「默认档不在集合内」)。
    const clearDefault = m.thinking_default != null && !ordered.includes(m.thinking_default);
    setModelRow(i, {
      thinking_efforts: ordered,
      ...(clearDefault ? { thinking_default: null } : {}),
    });
  };

  const setDefaultEffort = (i: number, value: string) => {
    const m = draft.models[i];
    if (!m) return;
    // Rust 校验「默认档必须落在档位集合内」:没显式集合时先把当前生效
    // 集合固化下来;选中的档位不在集合里就补进去。
    const base = effectiveEfforts(m);
    const next = value && !base.includes(value) ? [...base, value] : base;
    setModelRow(i, {
      thinking_efforts: orderEfforts(next),
      thinking_default: value || null,
    });
  };

  const toggleCapability = (i: number, word: string) => {
    const m = draft.models[i];
    if (!m) return;
    const caps = new Set(m.capabilities ?? []);
    if (caps.has(word)) caps.delete(word);
    else caps.add(word);
    setModelRow(i, { capabilities: orderCapabilities(caps) });
  };

  // 能力勾选态(视频 / 音频是**可编辑**声明;图片 / 工具 / 思考是**派生**
  // 只读展示 —— 与服务端 `projection_capabilities` 同一套派生规则:恒含
  // tool_use、image_in 由视觉有效值派生、thinking 由思考能力派生)。
  const hasCapability = (m: ProviderDraft["models"][number], word: string) =>
    (m.capabilities ?? []).some((c) => c === word);

  const visionSupport = (
    m: ProviderDraft["models"][number],
  ): ReturnType<typeof litellmVisionLookup> => {
    return effectiveVisionSupport(m.id, m.vision ?? "auto", undefined, lookupContext);
  };

  const visionYes = (m: ProviderDraft["models"][number]) => visionSupport(m) === "yes";

  // —— 上下文窗口编辑(2026-10-21 上下文窗口修复)——
  // 输入框接受**精确 token 数或 K/M 后缀**(`256K` / `1M` 一律按 1024
  // 进制解析);旁边徽标只是人类可读显示(`formatContextWindow` 的
  // 1024/1000 混合形态不反解析),不是输入格式限制。编辑期文本(按行索引 + 行 id 双闸)
  // 让用户自由键入,**失焦 / 回车才提交** —— 不在每次按键时写草稿,
  // 否则键入 "1M" 的中间态("1")会被解析成 1 token(2026-10-21 review
  // I3);解析不出合法值时保留上一次的有效值(不写垃圾)。
  const [ctxEdit, setCtxEdit] = useState<Record<number, { forId: string; text: string }>>({});
  // 切换供应商时清掉上一家的编辑期文本(草稿整体换人,行索引不再对应)。
  useEffect(() => {
    setCtxEdit({});
  }, [draft.id]);
  // 行被**卸载**(删行 / 在线抓取 rebase 摘行)不会触发 blur —— 编辑期
  // 文本会残留到切供应商;更糟的是同 id 模型日后回到同索引时残留文本会
  // 复活并在 blur 时提交(2026-10-21 review Minor)。清理判据按 **id 存在
  // 性**(不是索引匹配):行只是被 rebase 换了位置时条目保留 —— 但此时
  // `ctxTextFor` 的 id 双闸会判定该文本不可见、也不可提交,只有同 id 回到
  // 同索引时才会复原(刻意如此:按 id 重排索引会让「编辑中的行」跳位)。
  useEffect(() => {
    setCtxEdit((prev) => {
      const ids = new Set(draft.models.map((m) => m.id));
      let next: Record<number, { forId: string; text: string }> | null = null;
      for (const [key, edit] of Object.entries(prev)) {
        if (ids.has(edit.forId)) continue;
        next ??= { ...prev };
        delete next[Number(key)];
      }
      return next ?? prev;
    });
  }, [draft.models]);

  const ctxTextFor = (i: number, m: ProviderDraft["models"][number]) => {
    const edit = ctxEdit[i];
    // 行 id 双闸(review M1):删行 / 列表变化导致索引前移时,残留的
    // 编辑期文本不得落到别的行 —— id 对不上就不用这份文本。
    if (edit && edit.forId === m.id) return edit.text;
    return m.context_window != null ? String(m.context_window) : "";
  };

  const onCtxEdit = (i: number, raw: string) => {
    const forId = draft.models[i]?.id ?? "";
    setCtxEdit((prev) => ({ ...prev, [i]: { forId, text: raw } }));
  };

  const onCtxCommit = (i: number) => {
    const edit = ctxEdit[i];
    setCtxEdit((prev) => {
      if (prev[i] === undefined) return prev;
      const next = { ...prev };
      delete next[i];
      return next;
    });
    // 没编辑过(纯聚焦 + 失焦)不动模型值 —— 避免把显示值重新解析一遍。
    if (edit === undefined) return;
    // 行 id 双闸(review N1):键入与失焦之间草稿的 models 可能被重建
    // (在线抓取落定 rebase 会让 auto 行增删、行序前移)—— 陈旧编辑的
    // forId 对不上当前行就丢弃,不得把文本提交到同索引的另一个模型。
    if (edit.forId !== (draft.models[i]?.id ?? "")) return;
    const raw = edit.text.trim();
    if (raw === "") {
      // 显式清空 = 未知(下游回退缺省常量)。
      setModelRow(i, { context_window: null });
      return;
    }
    const parsed = parseContextWindowTokens(raw);
    // 解析失败 / < 1K 一律拒绝,保留上一次的有效值(输入回弹成原值)。
    if (parsed != null) {
      setModelRow(i, { context_window: parsed });
    }
  };

  return (
    <div className="settings-models-detail-col" data-testid="settings-provider-detail">
      {isBuiltin ? (
        <>
          <div className="hint hint--sub" data-testid="settings-builtin-hint">
            {t("llm.builtinHint")}
          </div>
          {/* 付费门:非付费选中内置模型时给升级指引(不禁用选择 —— Rust
              llm_chat 硬门兜底,且用户可能马上去付费)。 */}
          {!paidAccess && (
            <p className="hint hint--sub" data-testid="settings-builtin-upgrade-cta">
              {t("llm.builtinUpgradeCta")}
            </p>
          )}
          <div className="form-row">
            <label className="form-row-checkbox">
              <input
                type="checkbox"
                checked={
                  builtinThinkingAvailable && draft.chat?.thinking !== "off"
                }
                disabled={!builtinThinkingAvailable}
                onChange={(e) =>
                  setChat({ thinking: e.target.checked ? "on" : "off" })
                }
                data-testid="settings-thinking"
              />
              {t("llm.thinking")}
            </label>
            <span className="hint ml-8">
              {builtinThinkingAvailable
                ? t("llm.thinkingHint")
                : t("llm.thinkingUnsupportedByModel")}
            </span>
          </div>
          <div className="form-row">
            <label>{t("llm.maxContextMessages")}</label>
            <input
              type="number"
              min={4}
              max={200}
              value={
                draft.chat?.max_context_messages ??
                DEFAULT_CHAT_SLICE.max_context_messages ??
                50
              }
              onChange={(e) =>
                setChat({ max_context_messages: Number(e.target.value) || 50 })
              }
            />
          </div>
        </>
      ) : (
        <>
          <div className="form-row">
            <label>{t("llm.profileName")}</label>
            <input
              type="text"
              value={draft.name}
              onChange={(e) => onDraftChange({ ...draft, name: e.target.value })}
              placeholder={t("llm.profileNamePlaceholder")}
              data-testid="settings-profile-name"
            />
          </div>

          {/* —— 1. 认证 —— */}
          <h4 className="settings-models-section-title">{t("llm.authSection")}</h4>
          <div className="form-row">
            <label>{t("llm.authKind")}</label>
            {/* auth_kind 选择器(Phase 3 Task 4 裁决 5):目录声明 oauth
                且非 coming 才可两态切换;coming 只置灰留位;无 preset /
                目录无 oauth → 维持单态 disabled(自定义供应商第一期只
                支持 api_key,Rust validate_oauth_switch 同样 fail-closed)。 */}
            <select
              value={draft.authKind}
              disabled={!canSwitchAuthKind}
              onChange={(e) =>
                onAuthKindChange(e.target.value as ProviderDraft["authKind"])
              }
              data-testid="settings-auth-kind"
            >
              {!oauthOnly && (
                <option value="api_key">{t("llm.authKindApiKey")}</option>
              )}
              {canSwitchAuthKind && (
                <option value="oauth" disabled={oauthComing}>
                  {t("llm.authKindOauth")}
                </option>
              )}
            </select>
          </div>
          {canSwitchAuthKind && oauthComing && (
            <div className="hint hint--sub" data-testid="settings-auth-kind-oauth-coming">
              {t("llm.authKindOauthComing")}
            </div>
          )}
          {draft.authKind === "oauth" ? (
            /* OAuth 形态:凭据来自登录(keychain 里的 oauth token 包),
               API Key 输入无意义 —— 隐藏;退出登录是独立动作。 */
            <OAuthCard
              status={oauthStatus}
              busy={oauthBusy}
              needsSave={oauthNeedsSave}
              onLogin={onOAuthLogin}
              onCancel={onOAuthCancel}
              onLogout={onOAuthLogout}
            />
          ) : (
            <div className="form-row">
              <label>{t("llm.apiKey")}</label>
              <div className="input-with-btn">
                <input
                  type={showKey ? "text" : "password"}
                  value={draft.apiKey}
                  onChange={(e) => onApiKeyEdit(e.target.value)}
                  placeholder={t("llm.apiKeyPlaceholder")}
                  data-testid="settings-api-key"
                />
                <button className="ghost-btn" onClick={onToggleShowKey}>
                  {showKey ? t("llm.hide") : t("llm.show")}
                </button>
              </div>
            </div>
          )}

          {/* —— 2. 协议端点 —— */}
          <h4 className="settings-models-section-title">{t("llm.endpointsSection")}</h4>

          {/* 2026-10-28(OpenAI ChatGPT 订阅固定契约):只读说明块,
              三切片控件(端点地址 / 启用开关 / wire)一律不渲染。 */}
          {contractPending ? (
            <div className="hint" data-testid="settings-catalog-loading">{t("llm.catalogLoading")}</div>
          ) : chatgptContract ? (
            <div className="settings-models-slice" data-testid="settings-chatgpt-contract">
              <div className="settings-models-contract-title">
                {t("llm.chatgptContractTitle")}
              </div>
              <div className="form-row">
                <label>{t("llm.chatgptContractUpstream")}</label>
                <code
                  className="settings-chatgpt-upstream"
                  data-testid="settings-chatgpt-upstream"
                >
                  {chatgptUpstreamUrl}
                </code>
              </div>
              <div className="form-row">
                <label>{t("llm.chatgptContractMapping")}</label>
                <ul className="settings-chatgpt-mapping">
                  <li>{t("llm.chatgptContractCodex")}</li>
                  <li>{t("llm.chatgptContractChat")}</li>
                  <li>{t("llm.chatgptContractAnthropic")}</li>
                </ul>
              </div>
              <div className="hint hint--sub">{t("llm.chatgptContractHint")}</div>
            </div>
          ) : (
            <>
              <div className="settings-models-slice">
                <div className="form-row">
                  <label className="form-row-checkbox">
                    <input
                      type="checkbox"
                      checked={endpointEnabled(draft.chat)}
                      onChange={(e) => setSliceEnabled("chat", e.target.checked)}
                      data-testid="settings-chat-enabled"
                    />
                    {t("llm.endpointChat")}
                  </label>
                </div>
                {draft.chat && draft.chat.enabled === false && draft.chat.base_url.trim() && (
                  <div className="hint hint--sub" data-testid="settings-chat-disabled-hint">
                    {t("llm.endpointDisabledHint")}
                  </div>
                )}
                {/* chat 未启用而 openai 已启用时,Chat 自动回退用 OpenAI 兼容
                    端点(providerModelToProfile 的回退语义)—— 需要可见。 */}
                {!endpointEnabled(draft.chat) && endpointEnabled(draft.openai) && (
                  <div className="hint hint--sub" data-testid="settings-chat-openai-fallback-hint">
                    {t("llm.endpointChatOpenaiFallbackHint")}
                  </div>
                )}
                {draft.chat && draft.chat.enabled !== false && (
                  <>
                    <div className="form-row">
                      <label>{t("llm.baseUrl")}</label>
                      <input
                        type="text"
                        value={draft.chat.base_url}
                        onChange={(e) => setChat({ base_url: e.target.value })}
                        placeholder={chatBaseUrlPlaceholder}
                        data-testid="settings-base-url"
                      />
                    </div>
                    <div className="form-row">
                      <label className="form-row-checkbox">
                        <input
                          type="checkbox"
                          checked={draft.chat.thinking !== "off"}
                          onChange={(e) =>
                            setChat({ thinking: e.target.checked ? "on" : "off" })
                          }
                          data-testid="settings-thinking"
                        />
                        {t("llm.thinking")}
                      </label>
                      <span className="hint ml-8">{t("llm.thinkingHint")}</span>
                    </div>
                    {/* 推理模型表单项已删(2026-10-19):Rust 聊天链路从不读
                        reasoning_model(dead wire),唯一消费者是审计 judge,空值
                        走 buildJudgeModel 现成 fallback(用 chat 模型 + warn);
                        数据结构 / wire / 存量值不动,老用户已填值仍被 judge 读到。 */}
                    <div className="form-row">
                      <label>{t("llm.maxContextMessages")}</label>
                      <input
                        type="number"
                        min={4}
                        max={200}
                        value={draft.chat.max_context_messages ?? 50}
                        onChange={(e) =>
                          setChat({
                            max_context_messages: Number(e.target.value) || 50,
                          })
                        }
                      />
                    </div>
                  </>
                )}
              </div>

              <div className="settings-models-slice">
                <div className="form-row">
                  <label className="form-row-checkbox">
                    <input
                      type="checkbox"
                      checked={endpointEnabled(draft.anthropic)}
                      onChange={(e) => setSliceEnabled("anthropic", e.target.checked)}
                      data-testid="settings-anthropic-enabled"
                    />
                    {t("llm.endpointAnthropic")}
                  </label>
                </div>
                {draft.anthropic &&
                  draft.anthropic.enabled === false &&
                  draft.anthropic.base_url.trim() && (
                    <div className="hint hint--sub" data-testid="settings-anthropic-disabled-hint">
                      {t("llm.endpointDisabledHint")}
                    </div>
                  )}
                {draft.anthropic && draft.anthropic.enabled !== false && (
                  <div className="form-row">
                    <label>{t("llm.baseUrl")}</label>
                    <input
                      type="text"
                      value={draft.anthropic.base_url}
                      onChange={(e) => setAnthropic({ base_url: e.target.value })}
                      placeholder="https://api.example.com/anthropic"
                      data-testid="settings-anthropic-base-url"
                    />
                  </div>
                )}
              </div>

              <div className="settings-models-slice">
                <div className="form-row">
                  <label className="form-row-checkbox">
                    <input
                      type="checkbox"
                      checked={endpointEnabled(draft.openai)}
                      onChange={(e) => setSliceEnabled("openai", e.target.checked)}
                      data-testid="settings-openai-enabled"
                    />
                    {t("llm.endpointOpenai")}
                  </label>
                </div>
                {draft.openai &&
                  draft.openai.enabled === false &&
                  draft.openai.base_url.trim() && (
                    <div className="hint hint--sub" data-testid="settings-openai-disabled-hint">
                      {t("llm.endpointDisabledHint")}
                    </div>
                  )}
                {draft.openai && draft.openai.enabled !== false && (
                  <>
                    <div className="form-row">
                      <label>{t("llm.baseUrl")}</label>
                      <input
                        type="text"
                        value={draft.openai.base_url}
                        onChange={(e) => setOpenai({ base_url: e.target.value })}
                        placeholder="https://api.example.com/v1"
                        data-testid="settings-openai-base-url"
                      />
                    </div>
                    <div className="form-row">
                      <label>{t("llm.wireCapability")}</label>
                      <select
                        value={draft.openai.wire ?? "chat"}
                        onChange={(e) =>
                          setOpenai({ wire: e.target.value as WireKind })
                        }
                        data-testid="settings-openai-wire"
                      >
                        <option value="chat">{t("llm.wireChat")}</option>
                        <option value="responses">{t("llm.wireResponses")}</option>
                        <option value="both">{t("llm.wireBoth")}</option>
                      </select>
                    </div>
                    <div className="hint hint--sub" data-testid="settings-openai-wire-hint">
                      {t("llm.wireHint")}
                    </div>
                  </>
                )}
              </div>
            </>
          )}

          {/* —— 3. 模型列表 —— */}
          {/* 2026-10-20(批次一 Task 5,spec §5.2 + Task 7,spec §9):「接入状态」
              **卡** —— 按 provider 过滤四个 agent 的投影诊断(逐 agent 列
              「已接入 / 未接入 + 原因」)+ OAuth 凭据态联动提示 + Task 7 的
              「测试连接」入口(同卡)。诊断**明细**只在条目已落库
              (existsInLibrary)且有可展示内容时渲染(草稿期间 projection_diag
              还没有,未落库条目在投影里查不到 —— 挂上去只会展示「无数据」或
              假象);卡本身(标题 + 测试连接入口)恒在 —— 2026-10-21 review
              Minor #3:卡若整体自隐,按钮会变成没有标题的孤儿行。 */}
          <ProviderGatewayStatus
            providerId={draft.id}
            existsInLibrary={existsInLibrary}
          >
            {testConnectionRow}
          </ProviderGatewayStatus>
          <h4 className="settings-models-section-title">{t("llm.modelsSection")}</h4>
          <div className="settings-models-fetch-row">
            <div className="hint hint--sub" data-testid="settings-models-fetched">
              {chatgptContract ? t("llm.modelsStaticCatalog") : discoveryNeedsSave ? t("llm.discoverySaveConnection")
                : modelsFetchError ? t("llm.modelsFetchError", { error: localizeFetchError(modelsFetchError, t) })
                  : modelsFetchedAt ? t("llm.modelsFetchedAt", { time: modelsFetchedAt }) : t("llm.modelsNotFetched")}
            </div>
            {catalogEntry && onPickModels && <button type="button" className="ghost-btn"
              data-testid="settings-models-add-from-catalog"
              onClick={() => setCandidatePicker({ source: "catalog", epoch: candidateEpoch })}>
              {t("llm.addFromCatalog")}
            </button>}
            {!chatgptContract && <button type="button" className="ghost-btn" data-testid="settings-models-discover"
              disabled={fetching || !existsInLibrary || discoveryNeedsSave || oauthBusy || saveBlocked}
              onClick={() => { setCandidatePicker({ source: "online", epoch: candidateEpoch === undefined ? undefined : candidateEpoch + 1 }); onRefreshModels(); }}>
              {fetching ? t("llm.modelsRefreshing") : t("llm.discoverModels")}
            </button>}
          </div>
          {candidateSource && onPickModels && (candidateSource === "catalog" || onlineIds != null) &&
            <ModelCandidatePicker key={`${candidateSource}:${candidateEpoch}`} rows={candidates}
              onClose={() => setCandidatePicker(null)} onAdd={(rows) => { onPickModels(rows, false); setCandidatePicker(null); }} />}
          {savedRows.some((row) => boundModelIds.includes(row.id.trim()) && !draftPlanIds.has(row.id.trim())) && (
            <p className="hint" role="status" data-testid="settings-model-bound-removal">{t("llm.removingBoundModel")}</p>
          )}
          {onPickModels && (excludedIds.length > 0 || removedInDraft.length > 0) && <details className="settings-section" data-testid="settings-models-removed">
            <summary>{t("llm.removedModels")}</summary>
            <div className="model-candidate-list">
              {removedInDraft.map((row) => <div key={row.id}>{row.id} <button className="ghost-btn" type="button"
                onClick={() => onPickModels([row], false)}>{t("llm.undoModelRemoval")}</button></div>)}
              {excludedIds.map((id) => <div key={id}>{id} <button className="ghost-btn" type="button"
                onClick={() => onPickModels([restoreRow(id)], true)}>{t("llm.restoreModel")}</button></div>)}
            </div>
          </details>}
          {/* 2026-10-22:本次刷新有条目因「key 形态」被定向拒绝而跳过(不入库)。
              只报数、不列条目(id 原文不上 wire,隐私口径)。 */}
          {skippedSecretIds != null && skippedSecretIds > 0 && (
            <div
              className="hint hint--sub"
              data-testid="settings-models-skipped-secret-ids"
            >
              {t("llm.modelsSkippedSecretIds", { count: skippedSecretIds })}
            </div>
          )}
          <div data-testid="settings-models-section">
            {draft.models.map((m, i) => (
              <div className="form-row settings-model-row" key={i} data-testid={`settings-model-row-${i}`}
                data-model-id={m.id} tabIndex={-1}>
                {/* 行 1(横排):启用 · model-id(flex) · vision · 删除 */}
                <input
                  type="checkbox"
                  checked={m.enabled}
                  title={t("llm.modelEnabled")}
                  onChange={(e) => setModelRow(i, { enabled: e.target.checked })}
                  data-testid={`settings-model-enabled-${i}`}
                />
                <input
                  type="text"
                  className="settings-model-row-id"
                  value={m.id}
                  onChange={(e) => setModelRow(i, { id: e.target.value })}
                  placeholder="model-id"
                  data-testid={`settings-model-id-${i}`}
                />
                <select
                  className="settings-model-row-vision"
                  value={m.vision}
                  onChange={(e) =>
                    setModelRow(i, { vision: e.target.value as VisionKind })
                  }
                  data-testid={`settings-model-vision-${i}`}
                >
                  <option value="auto">{t("llm.visionAuto")}</option>
                  <option value="on">{t("llm.visionOn")}</option>
                  <option value="off">{t("llm.visionOff")}</option>
                </select>
                <button
                  className="ghost-btn settings-model-row-delete"
                  title={t("llm.deleteProfile")}
                  onClick={() =>
                    onDraftChange({
                      ...draft,
                      models: draft.models.filter((_, j) => j !== i),
                    })
                  }
                  data-testid={`settings-model-delete-${i}`}
                >
                  ✕
                </button>
                {/* 行 2:有效视觉判定(仅 auto+非空 id)+ 来源标签,与图片
                    能力勾选项共用同一份目录优先、LiteLLM 兜底的结果。 */}
                <span className="settings-model-row-meta">
                  {m.vision === "auto" && m.id.trim() && (
                    <span
                      className="hint settings-model-row-vision-resolved"
                      data-testid={`settings-model-vision-resolved-${i}`}
                    >
                      {t(
                        {
                          yes: "llm.visionAutoResolvedYes",
                          no: "llm.visionAutoResolvedNo",
                          unknown: "llm.visionAutoResolvedUnknown",
                        }[visionSupport(m)],
                      )}
                    </span>
                  )}
                  <span
                    className="hint settings-model-row-source"
                    data-testid={`settings-model-source-${i}`}
                  >
                    {m.source === "auto" ? t("llm.modelSourceAuto") : t("llm.modelSourceManual")}
                  </span>
                  {/* 上下文窗口(2026-10-21):留空 = 未知 = 下游回退缺省
                      常量。输入框是**精确 token 数**;徽标给 K/M 人类可读
                      形态(只读,`formatContextWindow`)。失焦 / 回车才提交;
                      可接受 K/M 后缀(1024 进制),< 1K 拒绝。 */}
                  <label
                    className="settings-model-row-ctx-label"
                    htmlFor={`settings-model-context-${i}`}
                  >
                    {t("llm.modelContextWindow")}
                  </label>
                  <input
                    type="text"
                    inputMode="numeric"
                    className="settings-model-row-ctx"
                    id={`settings-model-context-${i}`}
                    value={ctxTextFor(i, m)}
                    onChange={(e) => onCtxEdit(i, e.target.value)}
                    onBlur={() => onCtxCommit(i)}
                    onKeyDown={(e) => {
                      if (e.key === "Enter") {
                        (e.target as HTMLInputElement).blur();
                      }
                    }}
                    placeholder={t("llm.modelContextWindowPlaceholder")}
                    data-testid={`settings-model-context-${i}`}
                  />
                  {m.context_window != null && (
                    <span
                      className="hint settings-model-row-ctx-readout"
                      data-testid={`settings-model-context-readout-${i}`}
                    >
                      {formatContextWindow(m.context_window)}
                    </span>
                  )}
                  {/* 思考能力声明(2026-10-22,review F6):勾选 / 取消勾选
                      写的是**显式声明** `thinking`(true / false)。勾选态
                      取 Rust 算出的有效值 `effective_thinking`(显式声明 >
                      capabilities > 目录 reasoning 蒸馏)—— 控件状态必须
                      与实际行为一致:取消勾选 = 显式否定,压过目录蒸馏,
                      否则会出现「显示未勾选、系统按支持处理」的矛盾状态
                      (该结论会被写进 kimi 的 agent 配置)。 */}
                  <label
                    className="settings-model-row-thinking"
                    title={t("llm.modelThinkingHint")}
                    data-testid={`settings-model-thinking-label-${i}`}
                  >
                    <input
                      type="checkbox"
                      // 勾选态 = 有效值。优先取**用户自己的显式声明**
                      // (`thinking`):Rust 的优先级链就是「显式声明 >
                      // capabilities > 目录蒸馏」(model_supports_thinking),
                      // 显式声明在场时有效值必然等于它 —— 取它只是让草稿
                      // 态(刚改完、库还没回读)也立刻自洽;库回读的
                      // `effective_thinking` 是同一口径算出来的值。
                      // 前端**不**自己从 capabilities / 目录推导 thinking。
                      checked={m.thinking ?? m.effective_thinking ?? false}
                      onChange={(e) =>
                        // 只写**显式声明** `thinking`:`checked` 的取值是
                        // `m.thinking ?? m.effective_thinking ?? false`,
                        // 显式声明在场时它就是勾选态的唯一来源,不必再
                        // 同步写 `effective_thinking` —— 写了反而会在
                        // 「清除声明」时留下一条**乐观覆盖过的**有效值
                        // (用户自己改的),回不到「按目录自动判断」。
                        setModelRow(i, { thinking: e.target.checked })
                      }
                      data-testid={`settings-model-thinking-${i}`}
                    />
                    {t("llm.modelThinking")}
                  </label>
                  {/* 「未声明」态提示(2026-10-22):行上没有显式声明 →
                      有效值由 capabilities / 目录 reasoning 蒸馏决定,
                      复选框的勾选态此时跟着 `effective_thinking` 走。
                      「清除声明」后本地把有效值清成「未知」→ 复选框回到
                      未勾选 + 本提示,保存后 Rust 回读会按目录填回真实
                      值(目录标注支持时仍显示为支持)。 */}
                  {m.thinking === undefined && (
                    <span
                      className="hint settings-model-row-thinking-auto"
                      data-testid={`settings-model-thinking-auto-${i}`}
                    >
                      {t("llm.modelThinkingAuto")}
                    </span>
                  )}
                  {/* 「清除声明」出口(2026-10-22 review S2-7):复选框是
                      二态的 —— 勾 / 取消分别写 thinking: true / false,
                      一旦有过显式声明就再也回不到「未声明(按目录自动判断)」。
                      误点一次取消即把该模型永久显式标为「不支持思考」,
                      压过目录蒸馏且不可逆。给三态留一个出口:仅在行上有
                      显式声明时出现,点击把该键 + capabilities 里的思考
                      词条一并摘掉(见 clearThinkingDeclaration)。 */}
                  {(m.thinking !== undefined || !!m.thinking_efforts?.length || m.thinking_default != null) && (
                    <button
                      className="ghost-btn settings-model-row-thinking-clear"
                      title={t("llm.modelThinkingClearHint")}
                      onClick={() => clearThinkingDeclaration(i)}
                      data-testid={`settings-model-thinking-clear-${i}`}
                    >
                      {t("llm.modelThinkingClear")}
                    </button>
                  )}
                </span>
                {/* 行 3(2026-10-24):思考档位 + 能力。档位只在「思考能力
                    有效」时出现 —— 不支持思考的模型没有档位可选(不去写
                    一个模型不认的键);能力行恒在(视频 / 音频按渠道实况
                    勾选,图片 / 工具 / 思考是派生只读)。 */}
                <span className="settings-model-row-extra">
                  {(m.thinking ?? m.effective_thinking ?? false) && (
                    <>
                      <span className="hint" data-testid={`settings-model-efforts-label-${i}`}>
                        {t("llm.modelThinkingEfforts")}
                      </span>
                      <span className="settings-model-effort-chips">
                        {THINKING_EFFORT_WORDS.map((word) => {
                          const on = effectiveEfforts(m).includes(word);
                          return (
                            <button
                              key={word}
                              type="button"
                              className={`settings-model-chip${on ? " is-on" : ""}`}
                              onClick={() => toggleEffort(i, word)}
                              data-testid={`settings-model-effort-${i}-${word}`}
                              aria-pressed={on}
                            >
                              {word}
                            </button>
                          );
                        })}
                      </span>
                      <label
                        className="settings-model-effort-default"
                        htmlFor={`settings-model-effort-default-${i}`}
                      >
                        {t("llm.modelThinkingDefault")}
                      </label>
                      <select
                        className="settings-model-row-vision"
                        id={`settings-model-effort-default-${i}`}
                        value={m.thinking_default ?? ""}
                        onChange={(e) => setDefaultEffort(i, e.target.value)}
                        data-testid={`settings-model-effort-default-${i}`}
                      >
                        <option value="">{t("llm.modelThinkingDefaultUnset")}</option>
                        {effectiveEfforts(m).map((word) => (
                          <option key={word} value={word}>
                            {word}
                          </option>
                        ))}
                      </select>
                      {!(m.thinking_efforts && m.thinking_efforts.length > 0) && (
                        <span
                          className="hint"
                          data-testid={`settings-model-efforts-auto-${i}`}
                        >
                          {t("llm.modelThinkingEffortsAuto")}
                        </span>
                      )}
                    </>
                  )}
                  {/* 2026-11-21(Responses→Chat):模型行「Responses 经 Chat
                      转发」开关 —— 只影响**该模型行**经网关收到的入站
                      Responses 请求(显式偏好,与 Rust 仅 true 落盘同口径)。
                      展示闸:非内置、目录契约不在加载、非 ChatGPT 固定契约、
                      模型协议归属覆盖 openai(Anthropic-only 行勾了也会被
                      后端按协议归属拒绝,不给走不通的选项);仅当此行能
                      同时使用 Chat 与原生 Responses,或已有显式 true(即便
                      端点现不符,仍可点击清除)。可用性用合成的「清除
                      override」模型参数求(行级偏好不反向影响原生判定)。 */}
                  {!contractPending &&
                    !chatgptContract &&
                    modelProtocolCovers(m, "openai") &&
                    (() => {
                      const cleared: typeof m = { ...m };
                      delete cleared.responses_via_chat;
                      const clearedSlices = gatewayOpenAiSlices(
                        {
                          chat: draft.chat,
                          openai: draft.openai,
                          preset_id: draft.preset_id,
                        },
                        cleared,
                      );
                      const bothAvailable =
                        clearedSlices.chatBaseUrl !== null &&
                        clearedSlices.responsesBaseUrl !== null &&
                        !clearedSlices.responsesViaChat;
                      if (!bothAvailable && m.responses_via_chat !== true) {
                        return null;
                      }
                      return (
                        <label
                          className="settings-model-capability"
                          title={t("llm.modelResponsesViaChatHint")}
                        >
                          <input
                            type="checkbox"
                            checked={m.responses_via_chat === true}
                            onChange={(event) =>
                              setModelRow(i, {
                                responses_via_chat: event.target.checked || undefined,
                              })
                            }
                            data-testid={`settings-model-responses-via-chat-${i}`}
                          />
                          {t("llm.modelResponsesViaChat")}
                        </label>
                      );
                    })()}
                  <span className="hint" data-testid={`settings-model-capabilities-label-${i}`}>
                    {t("llm.modelCapabilities")}
                  </span>
                  <label className="settings-model-capability" title={t("llm.modelCapabilityDerivedHint")}>
                    <input type="checkbox" checked={visionYes(m)} disabled readOnly />
                    {t("llm.modelCapabilityImageIn")}
                  </label>
                  <label className="settings-model-capability">
                    <input
                      type="checkbox"
                      checked={hasCapability(m, "video_in")}
                      onChange={() => toggleCapability(i, "video_in")}
                      data-testid={`settings-model-capability-video-${i}`}
                    />
                    {t("llm.modelCapabilityVideoIn")}
                  </label>
                  <label className="settings-model-capability">
                    <input
                      type="checkbox"
                      checked={hasCapability(m, "audio_in")}
                      onChange={() => toggleCapability(i, "audio_in")}
                      data-testid={`settings-model-capability-audio-${i}`}
                    />
                    {t("llm.modelCapabilityAudioIn")}
                  </label>
                  <label className="settings-model-capability" title={t("llm.modelCapabilityDerivedHint")}>
                    <input type="checkbox" checked disabled readOnly />
                    {t("llm.modelCapabilityToolUse")}
                  </label>
                  <span className="hint settings-model-row-capability-hint">
                    {t("llm.modelCapabilitiesHint")}
                  </span>
                </span>
              </div>
            ))}
            <button
              className="ghost-btn"
              data-testid="settings-model-add"
              onClick={() =>
                onDraftChange({
                  ...draft,
                  models: [...draft.models, { id: "", enabled: true, vision: "auto" }],
                })
              }
            >
              {t("llm.addModel")}
            </button>
          </div>
        </>
      )}

      {/* 操作条:删除(内置不可删)+ 保存 */}
      <div className="settings-detail-actions" data-testid="settings-detail-actions">
        {isBuiltin ? (
          <span />
        ) : (
          <button
            className="ghost-btn ghost-btn--danger"
            data-testid="settings-detail-delete"
            disabled={saving || saveBlocked}
            onClick={onDelete}
          >
            {t("llm.deleteProfile")}
          </button>
        )}
        <button
          className="primary-btn"
          data-testid="settings-detail-save"
          disabled={saving || saveBlocked}
          onClick={onSave}
        >
          {saving ? t("saving") : t("save")}
        </button>
      </div>
    </div>
  );
}
