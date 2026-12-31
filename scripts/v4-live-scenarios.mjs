// Kaya v4.0.0 macOS 真机场景执行器（preflight + V1–V6）与脱敏报告生成器。
// 硬边界：
// - 只通过 WebDriver + readOnly 桥（window.__verifyReadOnly）+ 只读日志/沙箱目录观察；
// - 绝不把 API key、proxy token、OAuth token 或对话原始正文写进报告与日志；
// - 所有耗时真机断言返回结构化 { status, checks, findings, screenshots, duration_ms }。
import { spawnSync } from "node:child_process";
import { createServer as createHttpServer } from "node:http";
import { connect as netConnect } from "node:net";
import { deflateSync } from "node:zlib";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  lstatSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  renameSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { activePaneId, openSettingsTab, paneCwd, snapshotHasPaidAccess, terminalType } from "../tests/live/webdriver-page.mjs";
import { loginViaPasteToken } from "../tests/live/scenarios/boot.mjs";
import { activateDesktopForTest } from "./dev-verify-desktop.mjs";
import { detectInstalledClis } from "./v4-live-fixtures.mjs";

export const V4_SCENARIOS = Object.freeze([
  "preflight",
  "v1",
  "v2",
  "v3",
  "v4",
  "v5",
  "v6",
  "v7",
  "v8",
  "v9",
  "v10",
  "v11",
  "v12",
]);

export const V4_VERDICTS = Object.freeze([
  "proven",
  "needs_user_setup",
  "failed",
  "not_run",
]);

function nowIso() {
  return new Date().toISOString();
}

function safeDurationMs(startedAtMs) {
  return Math.max(0, Date.now() - startedAtMs);
}

/**
 * 原子写入 JSON（0600）与 Markdown 摘要报告；报告不含任何凭据或原始 key。
 */
export function renderMarkdownReport(report) {
  const lines = [
    `# Kaya v4.0.0 macOS 真机验证报告`,
    ``,
    `- Run ID: \`${report.run_id}\``,
    `- Checkout ID: \`${report.checkout_id}\``,
    `- Started At: \`${report.started_at}\``,
    `- Updated At: \`${report.updated_at}\``,
    `- Overall Result: \`${report.overall_status}\``,
    ``,
    `## 场景汇总`,
    ``,
    `| 场景 | 状态 | 耗时 (ms) | 摘要 / 关键发现 |`,
    `|---|---|---|---|`,
  ];
  for (const scenarioId of V4_SCENARIOS) {
    const entry = report.scenarios?.[scenarioId];
    if (!entry) continue;
    const summary = (entry.summary || "-").replace(/\|/g, "\\|").replace(/\n/g, " ");
    lines.push(`| ${scenarioId} | \`${entry.status}\` | ${entry.duration_ms ?? 0} | ${summary} |`);
  }
  lines.push("");
  for (const scenarioId of V4_SCENARIOS) {
    const entry = report.scenarios?.[scenarioId];
    if (!entry || entry.status === "not_run") continue;
    lines.push(`## ${scenarioId.toUpperCase()} (${entry.status})`);
    lines.push("");
    if (Array.isArray(entry.checks) && entry.checks.length > 0) {
      for (const check of entry.checks) {
        lines.push(`- [${check.ok ? "x" : " "}] \`${check.name}\`: ${check.detail || (check.ok ? "ok" : "failed")}`);
      }
      lines.push("");
    }
    if (Array.isArray(entry.findings) && entry.findings.length > 0) {
      lines.push("### 发现的问题 / 观察项");
      for (const item of entry.findings) {
        lines.push(`- \`${item.severity || "info"}\` **${item.code || "finding"}**: ${item.detail}`);
      }
      lines.push("");
    }
    if (Array.isArray(entry.screenshots) && entry.screenshots.length > 0) {
      lines.push("### 截图锚点");
      for (const shot of entry.screenshots) {
        lines.push(`- \`${shot}\``);
      }
      lines.push("");
    }
  }
  return `${lines.join("\n")}\n`;
}

function atomicWrite0600(filePath, content) {
  mkdirSync(join(filePath, ".."), { recursive: true, mode: 0o700 });
  const tmp = `${filePath}.tmp-${process.pid}-${Date.now()}`;
  writeFileSync(tmp, content, { mode: 0o600 });
  chmodSync(tmp, 0o600);
  renameSync(tmp, filePath);
}

export function writeV4Report({ reportDir, runId, report }) {
  mkdirSync(reportDir, { recursive: true, mode: 0o700 });
  const jsonPath = join(reportDir, `v4-live-${runId}.json`);
  const mdPath = join(reportDir, `v4-live-${runId}.md`);
  atomicWrite0600(jsonPath, `${JSON.stringify(report, null, 2)}\n`);
  atomicWrite0600(mdPath, renderMarkdownReport(report));
  return { jsonPath, mdPath };
}

/**
 * 纯函数检查 DeepSeek + 本地网关就绪状态（绝不读取或输出密钥本体）。
 */
export function inspectDeepSeekReadiness({ providers = [], overview = null, gateway = null, activeModelId = null } = {}) {
  const keyPresentMap = overview?.key_present && typeof overview.key_present === "object"
    ? overview.key_present
    : {};
  const list = Array.isArray(providers) ? providers : [];
  const deepseekProviders = [];
  for (const provider of list) {
    if (!provider || typeof provider !== "object") continue;
    const id = String(provider.id || "");
    const name = String(provider.name || "");
    const preset = String(provider.preset_id || "");
    const chatUrl = String(provider.chat?.base_url || "");
    const openaiUrl = String(provider.openai?.base_url || "");
    const models = Array.isArray(provider.models) ? provider.models.map((m) => String(m?.id || "")).filter(Boolean) : [];
    const looksDeepSeek = preset.toLowerCase().includes("deepseek")
      || name.toLowerCase().includes("deepseek")
      || chatUrl.toLowerCase().includes("deepseek")
      || openaiUrl.toLowerCase().includes("deepseek")
      || models.some((m) => m.toLowerCase().includes("deepseek"));
    if (looksDeepSeek) {
      const hasKey = Boolean(keyPresentMap[id]);
      const hasFlash = models.some((m) => m === "deepseek-flash" || m === "deepseek-v4.1-flash" || m.includes("flash"));
      deepseekProviders.push({
        provider_id: id,
        name,
        preset_id: preset || null,
        has_key: hasKey,
        has_flash: hasFlash,
        models,
        openai_wire: provider.openai?.wire || null,
        openai_enabled: provider.openai ? provider.openai.enabled !== false : false,
        chat_enabled: provider.chat ? provider.chat.enabled !== false : false,
      });
    }
  }
  const readyDeepSeek = deepseekProviders.filter((p) => p.has_key);
  const gatewayRunning = Boolean(gateway?.running && Number.isInteger(gateway?.port) && gateway.port > 0);
  return {
    ready: gatewayRunning && readyDeepSeek.length > 0,
    gateway_running: gatewayRunning,
    gateway_port: gateway?.port ?? null,
    gateway_enabled: Boolean(gateway?.enabled),
    deepseek_configured: readyDeepSeek.length > 0,
    deepseek_providers: deepseekProviders,
    active_model_id: activeModelId ?? null,
    provider_count: list.length,
  };
}

/**
 * 核实模型 ID 满足自配模型库 `<provider_id>:<model_id>` 复合结构（非 builtin / 空值）。
 */
export function isLibraryCompoundModelId(modelId) {
  if (typeof modelId !== "string") return false;
  const trimmed = modelId.trim();
  if (!trimmed || trimmed === "builtin" || trimmed.startsWith("builtin:") || trimmed.startsWith("builtin-")) {
    return false;
  }
  const colonIdx = trimmed.indexOf(":");
  if (colonIdx <= 0 || colonIdx >= trimmed.length - 1) return false;
  const providerId = trimmed.slice(0, colonIdx);
  const modelName = trimmed.slice(colonIdx + 1);
  return Boolean(providerId && modelName && providerId !== "builtin" && !providerId.startsWith("builtin-"));
}

/**
 * 核实模型 ID 属于已配置、含有效凭据且在非空模型清单内明确命中的 DeepSeek 模型库条目
 *（绝不接受 builtin / 空值 / 未就绪供应商 / 模型清单为空的中间态）。
 */
export function isConfirmedDeepSeekLibraryModelId(modelId, readiness = null) {
  if (!isLibraryCompoundModelId(modelId)) return false;
  const trimmed = modelId.trim();
  const colonIdx = trimmed.indexOf(":");
  const providerId = trimmed.slice(0, colonIdx);
  const modelName = trimmed.slice(colonIdx + 1);
  if (readiness !== null && readiness !== undefined) {
    if (!Array.isArray(readiness.deepseek_providers)) return false;
    const provider = readiness.deepseek_providers.find(
      (p) => p && p.has_key === true && p.provider_id === providerId,
    );
    if (!provider) return false;
    if (!Array.isArray(provider.models) || provider.models.length === 0 || !provider.models.includes(modelName)) {
      return false;
    }
  }
  return true;
}

/**
 * 从全量模型库供应商中筛选已配置有效凭据且在 Chat 模型切换器中可选的视觉模型候选（Z1）：
 * - 优先以权威 `modelLibraryOverview().key_present` 布尔映射判定任意供应商（含非 DeepSeek）是否已配置凭据；
 * - 仅当 `overview` 不可用时，回退至 `readiness.deepseek_providers` 中已证实 `has_key === true` 的供应商集合（fail-closed）；
 * - 严格要求至少存在一个可用 `chat`/`openai` 端点且模型 `protocols` 覆盖对应协议；
 * - 过滤掉 `openai-chatgpt`、空模型清单、停用模型（`enabled === false`）或真实 `VisionKind` 显式关闭看图（`vision === "off"`）的条目；
 * - 优先命中模型 ID 含 `vision` 的条目，其次回退真实 `VisionKind` 显式声明 `vision === "on"` 的条目。
 */
export function pickConfirmedLibraryVisionModelId({
  providers = [],
  overview = null,
  readiness = null,
} = {}) {
  const hasOverviewKeyMap = Boolean(
    overview
    && typeof overview === "object"
    && overview.key_present
    && typeof overview.key_present === "object"
    && !Array.isArray(overview.key_present),
  );
  const readyDeepSeekIds = new Set(
    (readiness?.deepseek_providers || [])
      .filter((dp) => dp && dp.has_key === true && typeof dp.provider_id === "string" && dp.provider_id.trim())
      .map((dp) => dp.provider_id.trim()),
  );
  const eligible = [];
  for (const p of Array.isArray(providers) ? providers : []) {
    if (!p || typeof p !== "object") continue;
    const providerId = typeof p.id === "string" ? p.id.trim() : "";
    if (!providerId || providerId === "builtin" || providerId.startsWith("builtin-") || providerId.includes(":")) {
      continue;
    }
    if (String(p.preset_id || "").trim() === "openai-chatgpt") continue;
    const providerHasKey = hasOverviewKeyMap
      ? overview.key_present[providerId] === true
      : readyDeepSeekIds.has(providerId);
    if (!providerHasKey) continue;

    const chatUsable = Boolean(
      p.chat && p.chat.enabled !== false && typeof p.chat.base_url === "string" && p.chat.base_url.trim() !== "",
    );
    const openaiUsable = Boolean(
      p.openai && p.openai.enabled !== false && typeof p.openai.base_url === "string" && p.openai.base_url.trim() !== "",
    );
    if (!chatUsable && !openaiUsable) continue;

    const models = Array.isArray(p.models) ? p.models : [];
    for (const m of models) {
      if (!m || typeof m !== "object" || m.enabled === false) continue;
      const rawVision = typeof m.vision === "string" ? m.vision.trim() : "";
      const visionKind = rawVision === "on" || rawVision === "off" ? rawVision : "auto";
      if (visionKind === "off") continue;
      const modelId = typeof m.id === "string" ? m.id.trim() : "";
      if (!modelId) continue;
      const protocols = Array.isArray(m.protocols) ? m.protocols : [];
      const coversChat = protocols.length === 0 || protocols.includes("chat");
      const coversOpenai = protocols.length === 0 || protocols.includes("openai") || protocols.includes("chat");
      if (!(chatUsable && coversChat) && !(openaiUsable && coversOpenai)) continue;
      eligible.push({
        compoundId: `${providerId}:${modelId}`,
        modelId,
        explicitVisionOn: visionKind === "on",
      });
    }
  }
  const byName = eligible.find((item) => item.modelId.toLowerCase().includes("vision"));
  if (byName) return byName.compoundId;
  const byExplicitFlag = eligible.find((item) => item.explicitVisionOn);
  return byExplicitFlag ? byExplicitFlag.compoundId : null;
}

/**
 * V7 发送前受控门禁：仅当目标模型已确认为就绪的模型库条目时才执行实际消息发送回调，否则零发送短路。
 */
export async function runGuardedV7LibrarySend(activeModelId, readiness, sendFn) {
  if (!readiness || !isConfirmedDeepSeekLibraryModelId(activeModelId, readiness)) {
    return { allowed: false, modelId: null, value: null };
  }
  const confirmedId = activeModelId.trim();
  const value = typeof sendFn === "function" ? await sendFn(confirmedId) : null;
  return { allowed: true, modelId: confirmedId, value };
}

/**
 * V7 模型切换器验收判定：
 * - 当前激活模型必须已确认为就绪的模型库条目（绝不允许 builtin 条目自证为模型库候选）；
 * - 下拉菜单必须同时包含该激活的模型库条目与至少一项内置模型分组条目。
 */
export function evaluateV7ModelPickerMenu(testIds, activeModelId, readiness = null) {
  const list = Array.isArray(testIds) ? testIds : [];
  const isLibraryActive = isConfirmedDeepSeekLibraryModelId(activeModelId, readiness);
  const activeItemId = isLibraryActive ? `model-item-${activeModelId.trim()}` : null;
  const hasActiveLibrary = Boolean(
    activeItemId
    && !activeItemId.startsWith("model-item-builtin")
    && list.includes(activeItemId),
  );
  const builtinTestIds = list.filter(
    (id) => typeof id === "string" && id.startsWith("model-item-builtin"),
  );
  const hasBuiltinGroup = builtinTestIds.length > 0;
  return {
    ok: isLibraryActive && hasActiveLibrary && hasBuiltinGroup,
    isLibraryActive,
    hasActiveLibrary,
    hasBuiltinGroup,
    builtinCount: builtinTestIds.length,
  };
}

/**
 * V7 模型库请求路由归属验收判定：
 * - 菜单与当前激活模型库身份均已确认；
 * - 对话回复无错误且含预期验收标记；
 * - 网关记账中目标模型库 route_entry 必须至少有一条 outcome === "completed" 的成功事件；
 * - 同一单回合观察窗口内不得混入其它 route_entry 的 kaya_codex_chat 事件（防止失败后回退其它路由或串台自证）。
 */
export function evaluateV7LibraryGatewayRouting({
  pickerMenu,
  activeModelId,
  readiness = null,
  routed,
  requestEvents,
} = {}) {
  const menuOk = Boolean(pickerMenu && pickerMenu.ok === true && pickerMenu.isLibraryActive === true);
  const routeId = typeof activeModelId === "string" ? activeModelId.trim() : "";
  const validRouteId = readiness !== null && readiness !== undefined
    ? isConfirmedDeepSeekLibraryModelId(routeId, readiness)
    : isConfirmedDeepSeekLibraryModelId(routeId);
  const events = Array.isArray(requestEvents) ? requestEvents : [];
  const chatEvents = events.filter((e) => e && e.agent === "kaya_codex_chat");
  const matchedRouteEvents = validRouteId
    ? chatEvents.filter((e) => e.route_entry === routeId)
    : [];
  const completedRouteEvents = matchedRouteEvents.filter((e) => e.outcome === "completed");
  const conflictingRouteEvents = validRouteId
    ? chatEvents.filter((e) => e.route_entry !== routeId)
    : chatEvents;
  const replyOk = Boolean(
    routed
    && !routed.has_error
    && typeof routed.text === "string"
    && routed.text.includes("V7_CHAT_OK"),
  );
  return {
    ok: menuOk
      && validRouteId
      && replyOk
      && completedRouteEvents.length > 0
      && conflictingRouteEvents.length === 0,
    menuOk,
    replyOk,
    chatRequestCount: chatEvents.length,
    matchedRouteCount: matchedRouteEvents.length,
    completedRouteCount: completedRouteEvents.length,
    conflictingRouteCount: conflictingRouteEvents.length,
  };
}

/**
 * V8 内置模型与 Supervisor 准入验收判定：
 * - Chat 侧内置模型须通过 ResponsesToChat 适配，标记为 limited + adapter_responses_to_chat + usable_in_codex=true；
 * - Supervisor 侧独立限定仅允许 BYOK 模型库，选中内置模型时展开监督区不得渲染启动表单、须展示模型要求提示且零监督请求。
 */
export function evaluateV8BuiltinAndSupervisorGate({
  compatibility,
  builtinSelected,
  supervisionExpanded,
  supervisionHasForm,
  supervisionHasNotice,
  supervisorReqDelta,
  restoredLibraryOk = true,
} = {}) {
  const builtin = Array.isArray(compatibility)
    ? compatibility.find((model) => model && model.is_builtin === true)
    : null;
  const chatBuiltinOk = Boolean(
    builtin
    && builtin.usable_in_codex === true
    && builtin.status === "limited"
    && builtin.reason_code === "adapter_responses_to_chat",
  );
  const supervisorRejectsBuiltin = Boolean(
    builtinSelected === true
    && supervisionExpanded === true
    && supervisionHasForm === false
    && supervisionHasNotice === true
    && supervisorReqDelta === 0,
  );
  const restoredOk = restoredLibraryOk === true;
  return {
    ok: chatBuiltinOk && supervisorRejectsBuiltin && restoredOk,
    chatBuiltinOk,
    supervisorRejectsBuiltin,
    restoredLibraryOk: restoredOk,
  };
}


/**
 * AA10: 精确判定模型兼容徽标是否为 verified（优先以 data-compat-status 枚举为准，
 * 杜绝英文 "Unverified" 转小写后被 includes("verified") 误判通过）。
 */
export function isModelCompatBadgeVerified({ compatStatus = "", compatText = "" } = {}) {
  const status = typeof compatStatus === "string" ? compatStatus.trim().toLowerCase() : "";
  if (status) {
    return status === "verified";
  }
  const text = typeof compatText === "string" ? compatText.trim() : "";
  return text.toLowerCase() === "verified" || text === "已验证";
}

/**
 * AA14: 闭集判定单色图片识别回答是否精确表示红色（兼容中英文、允许首尾空白与常规标点，
 * 拒绝否定词如 "not red" / "不是红色"、多颜色并列回答如 "red, green, or blue" 及提示词复述）。
 */
export function isExactRedColorReply(rawText) {
  if (typeof rawText !== "string") return false;
  const cleaned = rawText
    .trim()
    .replace(/^[\s"'`.,!?;:()[\]{}。，！？；：“”‘’【】（）「」『』《》〈〉-]+|[\s"'`.,!?;:()[\]{}。，！？；：“”‘’【】（）「」『』《》〈〉-]+$/g, "")
    .trim();
  if (!cleaned || cleaned.length > 24) return false;
  if (/\b(?:not|no|non|never|isn't|aren't|or|and|green|blue|yellow|black|white|orange|purple)\b/i.test(cleaned)) {
    return false;
  }
  if (/(?:不是|并非|非|不|或者|或|和|以及|绿|蓝|黄|黑|白|橙|紫)/.test(cleaned)) {
    return false;
  }
  return /^(?:red|crimson|scarlet|红|红色|纯红|纯红色|大红|鲜红)$/i.test(cleaned);
}

/**
 * AA12: 从真实模型库与权威 key_present 映射中挑选具备可用 Chat 端点的辅助任务目标模型
 *（替代硬编码 "deepseek-flash"，兼容仅配置 "deepseek-v4.1-flash" 或自定义模型 ID 的供应商）。
 */
export function pickConfirmedLibraryChatAuxTarget({
  providers = [],
  overview = null,
  readiness = null,
} = {}) {
  const hasOverviewKeyMap = Boolean(
    overview
    && typeof overview === "object"
    && overview.key_present
    && typeof overview.key_present === "object"
    && !Array.isArray(overview.key_present),
  );
  const keyMap = hasOverviewKeyMap ? overview.key_present : null;
  const fallbackReadyIds = new Set(
    Array.isArray(readiness?.deepseek_providers)
      ? readiness.deepseek_providers
          .filter((p) => p && p.has_key === true && typeof p.provider_id === "string" && p.provider_id.trim())
          .map((p) => p.provider_id.trim())
      : [],
  );
  const hasKey = (pid) => (keyMap ? keyMap[pid] === true : fallbackReadyIds.has(pid));

  const candidates = [];
  for (const p of Array.isArray(providers) ? providers : []) {
    if (!p || typeof p !== "object") continue;
    const pid = typeof p.id === "string" ? p.id.trim() : "";
    if (!pid || pid === "builtin" || p.preset_id === "openai-chatgpt" || !hasKey(pid)) continue;
    const chatEpOk = Boolean(
      p.chat && typeof p.chat === "object" && p.chat.enabled !== false
      && typeof p.chat.base_url === "string" && p.chat.base_url.trim(),
    );
    const openaiWire = p.openai?.wire ?? "chat";
    const openaiChatOk = Boolean(
      p.openai && typeof p.openai === "object" && p.openai.enabled !== false
      && typeof p.openai.base_url === "string" && p.openai.base_url.trim()
      && (openaiWire === "chat" || openaiWire === "both"),
    );
    if (!chatEpOk && !openaiChatOk) continue;

    const looksDs = String(p.preset_id || "").toLowerCase().includes("deepseek")
      || String(p.name || "").toLowerCase().includes("deepseek")
      || String(p.chat?.base_url || "").toLowerCase().includes("deepseek")
      || String(p.openai?.base_url || "").toLowerCase().includes("deepseek");

    for (const m of Array.isArray(p.models) ? p.models : []) {
      if (!m || typeof m !== "object" || m.enabled === false) continue;
      const mid = typeof m.id === "string" ? m.id.trim() : "";
      if (!mid) continue;
      const protos = Array.isArray(m.protocols)
        ? m.protocols.filter((x) => typeof x === "string" && x.trim()).map((x) => x.trim().toLowerCase())
        : [];
      const protoCoversChat = protos.length === 0
        ? (chatEpOk || openaiChatOk)
        : ((chatEpOk && protos.includes("chat")) || (openaiChatOk && (protos.includes("openai") || protos.includes("chat"))));
      if (!protoCoversChat) continue;
      const isFlash = mid === "deepseek-flash" || mid === "deepseek-v4.1-flash" || mid.toLowerCase().includes("flash");
      candidates.push({
        providerId: pid,
        modelId: mid,
        rank: (looksDs ? 0 : 2) + (isFlash ? 0 : 1),
      });
    }
  }
  candidates.sort((a, b) => a.rank - b.rank);
  return candidates[0] ? { providerId: candidates[0].providerId, modelId: candidates[0].modelId } : null;
}

/**
 * AA12: 核验 V7 辅助任务（llm_extract_tasks & llm_decide）真实经本机网关转发：
 * 必须命中 kaya_native_aux、精确 `<provider_id>:<model_id>` route_entry 且 outcome === "completed" 至少两条；
 * 同供应商不同模型、builtin 或其他供应商均计入 conflictingAux。
 */
export function evaluateV7AuxGatewayRouting({
  eventsBeforeCount = 0,
  allEvents = [],
  targetProviderId = "",
  targetModelId = "",
  extracted = null,
  decided = null,
} = {}) {
  const pid = typeof targetProviderId === "string" ? targetProviderId.trim() : "";
  const mid = typeof targetModelId === "string" ? targetModelId.trim() : "";
  const expectedRoute = pid && mid ? `${pid}:${mid}` : "";
  const safeStart = Number.isInteger(eventsBeforeCount) && eventsBeforeCount >= 0 ? eventsBeforeCount : 0;
  const slice = Array.isArray(allEvents) ? allEvents.slice(safeStart) : [];
  const auxEvents = slice.filter((ev) => ev && ev.agent === "kaya_native_aux");
  const matchedCompleted = expectedRoute
    ? auxEvents.filter(
        (ev) => ev.outcome === "completed" && ev.route_entry === expectedRoute,
      )
    : [];
  const conflictingAux = expectedRoute
    ? auxEvents.filter((ev) => ev.route_entry !== expectedRoute)
    : auxEvents;
  const payloadsOk = Array.isArray(extracted) && extracted.length >= 1
    && Array.isArray(decided?.answers) && decided.answers.length === 1;
  return {
    ok: Boolean(expectedRoute && payloadsOk && matchedCompleted.length >= 2 && conflictingAux.length === 0),
    expectedRoute,
    auxEventCount: auxEvents.length,
    matchedCompletedCount: matchedCompleted.length,
    conflictingAuxCount: conflictingAux.length,
  };
}

/**
 * AA12: 从网关状态实时目录（真实 `GatewayCatalogRowWire`：enabled / credential_ready / openai_responses）
 * 解析 V5 外部 Responses 请求应使用的真实 `kaya/<alias>` 别名，并与同一恢复后快照的实时监听端口绑定。
 */
export function pickConfirmedExternalGatewayAlias({ gatewayStatus = null, readiness = null } = {}) {
  const catalog = Array.isArray(gatewayStatus?.catalog) ? gatewayStatus.catalog : [];
  const readyIds = new Set(
    Array.isArray(readiness?.deepseek_providers)
      ? readiness.deepseek_providers.filter((p) => p?.has_key).map((p) => p.provider_id)
      : [],
  );
  const matching = catalog.filter((row) => {
    if (!row || typeof row !== "object") return false;
    const alias = typeof row.alias === "string" ? row.alias.trim() : "";
    if (!alias || alias === "builtin" || alias === "kaya/builtin") return false;
    if (row.provider_id === "builtin" || row.provider_id === "__kaya_builtin__") return false;
    if (row.enabled !== true || row.credential_ready !== true || row.openai_responses !== true) {
      return false;
    }
    return true;
  });
  const readyFiltered = readyIds.size > 0
    ? matching.filter((row) => readyIds.has(row.provider_id))
    : matching;
  const preferred = readyFiltered.find((row) => String(row.model_id || row.alias || "").toLowerCase().includes("flash"))
    || readyFiltered[0];
  if (preferred) {
    const raw = String(preferred.alias).trim();
    return raw.startsWith("kaya/") ? raw : `kaya/${raw}`;
  }
  return null;
}

export function resolveV5LiveGatewayTarget({
  liveGwStatus = null,
  fallbackPort = 0,
  readiness = null,
} = {}) {
  const liveRunning = liveGwStatus?.running === true;
  const livePort = Number.isInteger(liveGwStatus?.port) && liveGwStatus.port > 0
    ? liveGwStatus.port
    : (!liveGwStatus && Number.isInteger(fallbackPort) && fallbackPort > 0 ? fallbackPort : 0);
  const externalAlias = liveRunning || !liveGwStatus
    ? pickConfirmedExternalGatewayAlias({ gatewayStatus: liveGwStatus, readiness })
    : null;
  return {
    port: liveRunning ? livePort : 0,
    externalAlias,
  };
}

export function extractLibraryModelRoute(activeModelId = "") {
  let raw = typeof activeModelId === "string" ? activeModelId.trim() : "";
  if (!raw) return null;
  if (raw.startsWith("library:")) {
    raw = raw.slice("library:".length).trim();
  }
  const idx = raw.indexOf(":");
  if (idx <= 0 || idx >= raw.length - 1) return null;
  const providerId = raw.slice(0, idx).trim();
  const modelId = raw.slice(idx + 1).trim();
  if (
    !providerId
    || !modelId
    || providerId.toLowerCase() === "builtin"
    || providerId === "__kaya_builtin__"
  ) {
    return null;
  }
  return {
    providerId,
    modelId,
    expectedRoute: `${providerId}:${modelId}`,
  };
}

export function extractProviderTargetHosts(providers = [], providerId = "") {
  const pid = typeof providerId === "string" ? providerId.trim() : "";
  if (!pid) return [];
  const p = (Array.isArray(providers) ? providers : []).find((x) => x && x.id === pid);
  if (!p) return [];
  const hosts = new Set();
  for (const ep of [p.chat, p.openai, p.anthropic]) {
    const raw = typeof ep?.base_url === "string" ? ep.base_url.trim() : "";
    if (!raw) continue;
    try {
      const h = new URL(raw).hostname.trim().toLowerCase();
      if (h) hosts.add(h);
    } catch {
      /* ignore invalid url */
    }
  }
  return [...hosts];
}

export function countAttributedProxyHits(proxyEvents = [], startSeq = 0, expectedHosts = []) {
  const allowed = new Set(
    (Array.isArray(expectedHosts) ? expectedHosts : [])
      .filter((h) => typeof h === "string" && h.trim())
      .map((h) => h.trim().toLowerCase()),
  );
  if (allowed.size === 0) return 0;
  return (Array.isArray(proxyEvents) ? proxyEvents : []).filter(
    (ev) => ev && typeof ev.seq === "number" && ev.seq > startSeq && typeof ev.host === "string" && allowed.has(ev.host.toLowerCase()),
  ).length;
}

/**
 * AA11: 核验 ProxyScope::Models（NativeAux）与 ProxyScope::Gateway（CodexMainChat）的互斥直连隔离（按目标主机精确归属，排除无关后台代理命中）：
 * - 阶段 A（direct_scopes: ["gateway"]）：NativeAux（Models）必须命中目标供应商主机代理（hits > 0）且网关事件 completed，桌面 Codex Chat（Gateway）目标主机代理命中 === 0；
 * - 阶段 B（direct_scopes: ["models"]）：桌面 Codex Chat（Gateway）必须命中目标供应商主机代理（hits > 0）且网关事件 completed，NativeAux（Models）目标主机代理命中 === 0。
 */
export function evaluateV7ProxyScopeIsolation({
  modelsProxiedHits = 0,
  gatewayDirectHits = -1,
  gatewayProxiedHits = 0,
  modelsDirectHits = -1,
  modelsAuxOk = false,
  gatewayChatOk = false,
  proxyRestoredOk = true,
  auxExpectedHosts = null,
  chatExpectedHostsA = null,
  chatExpectedHostsB = null,
} = {}) {
  const hostsProven = (auxExpectedHosts === null || (Array.isArray(auxExpectedHosts) && auxExpectedHosts.length > 0))
    && (chatExpectedHostsA === null || (Array.isArray(chatExpectedHostsA) && chatExpectedHostsA.length > 0))
    && (chatExpectedHostsB === null || (Array.isArray(chatExpectedHostsB) && chatExpectedHostsB.length > 0));
  const modelsScopeProven = Boolean(hostsProven && modelsAuxOk && modelsProxiedHits > 0 && modelsDirectHits === 0);
  const gatewayScopeProven = Boolean(hostsProven && gatewayChatOk && gatewayProxiedHits > 0 && gatewayDirectHits === 0);
  return {
    ok: Boolean(proxyRestoredOk && hostsProven && modelsScopeProven && gatewayScopeProven),
    hostsProven,
    modelsScopeProven,
    gatewayScopeProven,
    proxyRestoredOk: Boolean(proxyRestoredOk),
  };
}

export function isProxySnapshotUnavailable(snap) {
  if (!snap || typeof snap !== "object") return true;
  if (typeof snap.unavailable === "string") return snap.unavailable.trim().length > 0;
  return Boolean(snap.unavailable);
}

export function isProxySnapshotHealthyAndConfirmable(snap) {
  return Boolean(
    snap
    && typeof snap === "object"
    && snap.config
    && typeof snap.config === "object"
    && typeof snap.revision === "string"
    && snap.revision.trim().length > 0
    && snap.needs_apply !== true
    && !isProxySnapshotUnavailable(snap),
  );
}

export function buildV7ProxyRestoreFailureResult(checks = [], detail = "") {
  return {
    status: "failed",
    ok: false,
    proxy_policy_unconfirmed: true,
    checks,
    findings: [
      {
        severity: "error",
        code: "v7_proxy_restore_failed",
        detail: detail || "proxy_restore_failed",
      },
    ],
    screenshots: [],
    summary: "V7 代理配置恢复或运行态核验失败，已阻断后续模型外发。",
  };
}

export async function restoreOriginalProxyConfigSafely({
  origProxy = null,
  lastAppliedRevision = null,
  uncertainTestProxyConfig = null,
  getProxyConfig,
  setProxyConfig,
} = {}) {
  if (!origProxy?.config) {
    return { restored: true, detail: "no_initial_snapshot" };
  }
  const origRevision = typeof origProxy.revision === "string" ? origProxy.revision.trim() : "";
  if (!origRevision || origProxy.needs_apply === true || isProxySnapshotUnavailable(origProxy)) {
    return {
      restored: false,
      detail: `unconfirmable_initial_snapshot:rev=${origRevision || "empty"},needs_apply=${Boolean(origProxy.needs_apply)},unavailable=${String(origProxy.unavailable ?? "null")}`,
    };
  }
  const normalizeScopes = (arr) => JSON.stringify([...(Array.isArray(arr) ? arr : [])].map(String).sort());
  const normalizeList = (arr) => JSON.stringify([...(Array.isArray(arr) ? arr : [])].map(String));
  const normalizeSubEndpoint = (ep) => (ep && typeof ep === "object"
    ? JSON.stringify({
        enabled: Boolean(ep.enabled),
        protocol: String(ep.protocol ?? ""),
        host: String(ep.host ?? ""),
        port: Number(ep.port ?? 0),
        auth_enabled: Boolean(ep.auth_enabled),
        username: String(ep.username ?? ""),
      })
    : "null");
  const matchesOrig = (cfg) => Boolean(
    cfg
    && Boolean(cfg.enabled) === Boolean(origProxy.config.enabled)
    && String(cfg.protocol ?? "http") === String(origProxy.config.protocol ?? "http")
    && String(cfg.host ?? "") === String(origProxy.config.host ?? "")
    && Number(cfg.port ?? 0) === Number(origProxy.config.port ?? 0)
    && Boolean(cfg.auth_enabled) === Boolean(origProxy.config.auth_enabled)
    && String(cfg.username ?? "") === String(origProxy.config.username ?? "")
    && Boolean(cfg.per_protocol) === Boolean(origProxy.config.per_protocol)
    && normalizeList(cfg.bypass) === normalizeList(origProxy.config.bypass)
    && normalizeScopes(cfg.direct_scopes) === normalizeScopes(origProxy.config.direct_scopes)
    && normalizeSubEndpoint(cfg.http) === normalizeSubEndpoint(origProxy.config.http)
    && normalizeSubEndpoint(cfg.https) === normalizeSubEndpoint(origProxy.config.https)
    && normalizeSubEndpoint(cfg.socks5) === normalizeSubEndpoint(origProxy.config.socks5),
  );
  const normalizeAttemptedConfig = (cfg) => (cfg && typeof cfg === "object"
    ? JSON.stringify({
        enabled: Boolean(cfg.enabled),
        protocol: String(cfg.protocol ?? "http"),
        host: String(cfg.host ?? ""),
        port: Number(cfg.port ?? 0),
        auth_enabled: Boolean(cfg.auth_enabled),
        username: String(cfg.username ?? ""),
        per_protocol: Boolean(cfg.per_protocol),
        bypass: [...(Array.isArray(cfg.bypass) ? cfg.bypass : [])].map(String).sort(),
        direct_scopes: [...(Array.isArray(cfg.direct_scopes) ? cfg.direct_scopes : [])].map(String).sort(),
        http: normalizeSubEndpoint(cfg.http),
        https: normalizeSubEndpoint(cfg.https),
        socks5: normalizeSubEndpoint(cfg.socks5),
      })
    : "null");
  const matchesAttemptedTestProxy = (cfg) => Boolean(
    uncertainTestProxyConfig
    && normalizeAttemptedConfig(cfg) === normalizeAttemptedConfig(uncertainTestProxyConfig),
  );
  const runtimeAppliedOk = (snap) => Boolean(
    snap
    && typeof snap.revision === "string"
    && snap.revision.trim().length > 0
    && snap.needs_apply !== true
    && !isProxySnapshotUnavailable(snap),
  );
  let latest;
  try {
    latest = await getProxyConfig();
  } catch (err) {
    return { restored: false, detail: `read_latest_failed:${String(err)}` };
  }
  const latestRevision = typeof latest?.revision === "string" ? latest.revision.trim() : "";
  if (!latestRevision) {
    return { restored: false, detail: "latest_revision_empty" };
  }
  let expectedRev = lastAppliedRevision ?? origRevision;
  if (lastAppliedRevision != null && latestRevision !== lastAppliedRevision) {
    // 仅当首次/在途 SET 抛出 IPC 异常但磁盘实际已完成本次测试代理写入时，允许按最新严格版本恢复原始快照；任何其他配置变化一律视为外部并发漂移拒绝覆盖。
    if (matchesAttemptedTestProxy(latest?.config)) {
      expectedRev = latestRevision;
    } else {
      return {
        restored: false,
        detail: `concurrent_revision_drift:${latestRevision}!=${lastAppliedRevision}`,
      };
    }
  }
  if (matchesOrig(latest?.config) && runtimeAppliedOk(latest)) {
    if (uncertainTestProxyConfig == null) {
      return { restored: true, detail: "already_matches_original" };
    }
    // 首次 SET 结果不确定而回读仍是原配置：原 SET 可能尚未获得锁并在恢复后迟到提交。
    // 用 strict_expected_revision 条件提交同一原配置推进 revision，使仍持旧 revision 的迟到 SET 必然被拒绝。
    try {
      await setProxyConfig({
        config: origProxy.config,
        password: null,
        clear_password: false,
        expected_revision: latestRevision,
        strict_expected_revision: true,
      });
    } catch (err) {
      return { restored: false, detail: `uncertain_seal_set_failed:${String(err)}` };
    }
    try {
      const sealed = await getProxyConfig();
      if (matchesOrig(sealed?.config) && runtimeAppliedOk(sealed)
          && typeof sealed?.revision === "string" && sealed.revision.trim()
          && sealed.revision.trim() !== latestRevision) {
        return { restored: true, detail: `sealed_original_revision=${sealed.revision.trim()}` };
      }
      return { restored: false, detail: "uncertain_seal_verification_mismatch" };
    } catch (err) {
      return { restored: false, detail: `uncertain_seal_verify_failed:${String(err)}` };
    }
  }
  try {
    await setProxyConfig({
      config: origProxy.config,
      password: null,
      clear_password: false,
      expected_revision: expectedRev,
      strict_expected_revision: true,
    });
  } catch (err) {
    return { restored: false, detail: `set_failed:${String(err)}` };
  }
  try {
    const verified = await getProxyConfig();
    if (!matchesOrig(verified?.config)) {
      return { restored: false, detail: "post_set_verification_mismatch" };
    }
    if (!runtimeAppliedOk(verified)) {
      return {
        restored: false,
        detail: `post_set_runtime_not_applied:needs_apply=${Boolean(verified?.needs_apply)},unavailable=${String(verified?.unavailable ?? "null")}`,
      };
    }
    return { restored: true, detail: `restored_rev=${verified.revision}` };
  } catch (err) {
    return { restored: false, detail: `verify_failed:${String(err)}` };
  }
}

export async function runGuardedV7ProxyStage({
  origProxy = null,
  proxyPort = null,
  getProxyConfig,
  setProxyConfig,
  closeProxyServer = async () => {},
  runStage,
} = {}) {
  if (!isProxySnapshotHealthyAndConfirmable(origProxy)) {
    await closeProxyServer().catch(() => {});
    return {
      proxyOk: false,
      proxyRestoredOk: false,
      proxyDetail: `proxy_port=${proxyPort ?? "none"}, skipped_send=initial_proxy_unconfirmable(rev=${String(origProxy?.revision ?? "")},needs_apply=${Boolean(origProxy?.needs_apply)},unavailable=${String(origProxy?.unavailable ?? "null")})`,
    };
  }
  let ownedProxyRevision = origProxy.revision.trim();
  let lastAppliedProxyRevision = ownedProxyRevision;
  let proxyMutationAttempted = false;
  let inFlightSetUncertain = false;
  let lastAttemptedTestProxyConfig = null;
  let proxyPolicyUnconfirmed = false;
  let proxyOk = false;
  let proxyDetail = "";
  let proxyRestoredOk = true;

  const isDefinitiveProxySetRejection = (err) => /proxy_(?:credential_)?revision_mismatch/.test(String(err?.message || err));

  const applyProxyDirectScopes = async (directScopes) => {
    let cur = null;
    try {
      cur = await getProxyConfig();
    } catch (err) {
      proxyPolicyUnconfirmed = true;
      throw new Error(`proxy_precheck_read_failed:${err?.message || String(err)}`);
    }
    if (!isProxySnapshotHealthyAndConfirmable(cur)) {
      proxyPolicyUnconfirmed = true;
      throw new Error(`proxy_precheck_unconfirmable:rev=${String(cur?.revision ?? "")},needs_apply=${Boolean(cur?.needs_apply)},unavailable=${String(cur?.unavailable ?? "null")}`);
    }
    const curRev = cur.revision.trim();
    if (curRev !== ownedProxyRevision) {
      proxyPolicyUnconfirmed = true;
      throw new Error(`proxy_concurrent_revision_drift:${curRev || "empty"}!=${ownedProxyRevision}`);
    }
    const nextConfig = {
      ...origProxy.config,
      enabled: true,
      protocol: "http",
      host: "127.0.0.1",
      port: proxyPort,
      auth_enabled: false,
      username: "",
      per_protocol: false,
      bypass: [],
      direct_scopes: directScopes,
    };
    // 在实际发起 SET 之前即标记已尝试改写：即使 IPC 超时或重命名后 fsync 报错，finally 也必须执行恢复确认。
    proxyMutationAttempted = true;
    inFlightSetUncertain = true;
    lastAttemptedTestProxyConfig = nextConfig;
    let updated;
    try {
      updated = await setProxyConfig({
        config: nextConfig,
        password: null,
        clear_password: false,
        expected_revision: ownedProxyRevision,
        strict_expected_revision: true,
      });
    } catch (err) {
      if (isDefinitiveProxySetRejection(err)) inFlightSetUncertain = false;
      throw err;
    }
    inFlightSetUncertain = false;
    const post = typeof updated?.revision === "string" && updated.revision.trim().length > 0
      ? updated
      : await getProxyConfig();
    if (typeof post?.revision === "string" && post.revision.trim().length > 0) {
      ownedProxyRevision = post.revision.trim();
      lastAppliedProxyRevision = ownedProxyRevision;
    }
    if (!isProxySnapshotHealthyAndConfirmable(post)) {
      throw new Error(`proxy_runtime_not_applied:needs_apply=${Boolean(post?.needs_apply)},unavailable=${String(post?.unavailable ?? "null")}`);
    }
    return post;
  };

  try {
    const stageOut = await runStage({ applyProxyDirectScopes });
    proxyOk = Boolean(stageOut?.proxyOk);
    proxyDetail = String(stageOut?.proxyDetail ?? "");
  } catch (stageErr) {
    proxyOk = false;
    const errMsg = stageErr?.message || String(stageErr);
    proxyDetail = `${proxyDetail ? `${proxyDetail}, ` : ""}proxy_stage_exception=${errMsg}`;
  } finally {
    if (proxyMutationAttempted) {
      const restoreRes = await restoreOriginalProxyConfigSafely({
        origProxy,
        lastAppliedRevision: lastAppliedProxyRevision,
        uncertainTestProxyConfig: inFlightSetUncertain ? lastAttemptedTestProxyConfig : null,
        getProxyConfig,
        setProxyConfig,
      });
      proxyRestoredOk = restoreRes.restored;
      if (!restoreRes.restored) {
        proxyOk = false;
        proxyDetail = `${proxyDetail ? `${proxyDetail}, ` : ""}proxy_restore_failed=${restoreRes.detail}`;
      }
    }
    await closeProxyServer().catch(() => {});
  }

  if (proxyPolicyUnconfirmed) proxyRestoredOk = false;

  return {
    proxyOk: Boolean(proxyOk && proxyRestoredOk),
    proxyRestoredOk,
    proxyDetail,
  };
}

export function findTicketBoundLiveHolder(turns = [], ticket = null) {
  if (
    !ticket
    || typeof ticket !== "object"
    || typeof ticket.turn_id !== "string" || !ticket.turn_id
    || typeof ticket.owner_view_id !== "string" || !ticket.owner_view_id
    || typeof ticket.conversation_id !== "string" || !ticket.conversation_id
  ) {
    return null;
  }
  return (Array.isArray(turns) ? turns : []).find((t) => {
    const id = t?.identity;
    if (!t || !id || t.live !== true || t.current_holder !== true || t.ui_finished) return false;
    if (id.turn_origin !== "desktop" || id.inline_optimize_attempt_id) return false;
    if (id.conversation_id !== ticket.conversation_id) return false;
    if (id.owner_view_id !== ticket.owner_view_id) return false;
    if (id.turn_id !== ticket.turn_id) return false;
    if (ticket.chat_session_id && id.chat_session_id && id.chat_session_id !== ticket.chat_session_id) return false;
    if (ticket.runtime_turn_id && id.runtime_turn_id !== ticket.runtime_turn_id) return false;
    if (ticket.process_epoch && id.process_epoch !== ticket.process_epoch) return false;
    return true;
  }) || null;
}

export function hasReloadEndMarkerAtTail(text = "", requiredEndMarker = "V7_RELOAD_END") {
  const trimmed = typeof text === "string" ? text.trim() : "";
  const escapedMarker = String(requiredEndMarker || "").replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  return Boolean(
    escapedMarker && new RegExp(`${escapedMarker}[.!?。！？"'\`*)\\]]*$`).test(trimmed),
  );
}

export function checkV7PostReloadPollStep({
  stopping = false,
  snapNow = null,
  targetReloadTurnId = "",
  targetReloadEpoch = "",
  targetReloadConv = "",
  readPersistedMatch = null,
  persistedMatch = null,
  requiredEndMarker = "V7_RELOAD_END",
} = {}) {
  const foundTurn = Array.isArray(snapNow?.turns)
    ? snapNow.turns.find(
        (t) => t?.identity?.runtime_turn_id === targetReloadTurnId
          && t?.identity?.process_epoch === targetReloadEpoch
          && t?.identity?.conversation_id === targetReloadConv,
      ) || null
    : null;
  if (stopping || !foundTurn || foundTurn.live !== false || foundTurn.ui_finished !== true) {
    return null;
  }
  const match = typeof readPersistedMatch === "function" ? readPersistedMatch() : persistedMatch;
  if (match && typeof match.content === "string" && hasReloadEndMarkerAtTail(match.content, requiredEndMarker)) {
    return {
      foundTurn,
      attributedMsgIdentity: match.turnIdentity || null,
      content: match.content,
    };
  }
  return null;
}

/**
 * AA13: 核验 V7 流式重载恢复：从本次发送新签发的 ticket 精确绑定 holder，锁定同一 process_epoch + runtime_turn_id + conversation_id，
 * 要求重载后到达成功完成终态（live === false && ui_finished === true && ui_succeeded === true && !ui_failed）、
 * 归属该运行时身份的助手消息正文推进并以约定标记 V7_RELOAD_END 结尾（仅允许末尾标点/空白），且无新增错误/警告。
 */
export function evaluateV7ReloadRecovery({
  streamingStarted = false,
  targetConversationId = "",
  preSendTicketTurnId = null,
  preReloadTicket = null,
  preReloadTurn = null,
  postReloadTurn = null,
  attributedMessageIdentity = null,
  preAssistantChars = 0,
  settledText = "",
  requiredEndMarker = "V7_RELOAD_END",
  hasErrAfterReload = false,
  hasWarnAfterReload = false,
} = {}) {
  const preId = preReloadTurn?.identity || preReloadTurn || null;
  const postId = postReloadTurn?.identity || postReloadTurn || null;
  const ticketFresh = !preSendTicketTurnId || preReloadTicket?.turn_id !== preSendTicketTurnId;
  const ticketBound = preReloadTicket && ticketFresh
    ? Boolean(
        typeof preReloadTicket.turn_id === "string" && preReloadTicket.turn_id.length > 0
        && typeof preReloadTicket.owner_view_id === "string" && preReloadTicket.owner_view_id.length > 0
        && typeof preReloadTicket.conversation_id === "string" && preReloadTicket.conversation_id.length > 0
        && preId
        && preId.turn_origin === "desktop"
        && !preId.inline_optimize_attempt_id
        && preId.turn_id === preReloadTicket.turn_id
        && preId.owner_view_id === preReloadTicket.owner_view_id
        && preId.conversation_id === preReloadTicket.conversation_id
        && (!preReloadTicket.runtime_turn_id || preId.runtime_turn_id === preReloadTicket.runtime_turn_id)
        && (!preReloadTicket.process_epoch || preId.process_epoch === preReloadTicket.process_epoch),
      )
    : false;
  const validPreIdentity = Boolean(
    ticketBound
    && preId
    && typeof preId.process_epoch === "string" && preId.process_epoch.length > 0
    && typeof preId.runtime_turn_id === "string" && preId.runtime_turn_id.length > 0
    && typeof preId.conversation_id === "string" && preId.conversation_id.length > 0
    && (!targetConversationId || preId.conversation_id === targetConversationId),
  );
  const sameTurnIdentity = Boolean(
    validPreIdentity
    && postId
    && postId.process_epoch === preId.process_epoch
    && postId.runtime_turn_id === preId.runtime_turn_id
    && postId.conversation_id === preId.conversation_id
    && (!preId.turn_id || postId.turn_id === preId.turn_id)
    && (!preId.owner_view_id || postId.owner_view_id === preId.owner_view_id),
  );
  const messageIdentityBound = Boolean(
    sameTurnIdentity
    && attributedMessageIdentity
    && attributedMessageIdentity.process_epoch === preId.process_epoch
    && attributedMessageIdentity.runtime_turn_id === preId.runtime_turn_id
    && attributedMessageIdentity.conversation_id === preId.conversation_id,
  );
  const postTerminal = Boolean(
    postReloadTurn
    && postReloadTurn.live === false
    && postReloadTurn.ui_finished === true
    && postReloadTurn.ui_succeeded === true
    && postReloadTurn.ui_failed !== true,
  );
  const text = typeof settledText === "string" ? settledText.trim() : "";
  const markerAtEnd = hasReloadEndMarkerAtTail(text, requiredEndMarker);
  const contentAdvanced = text.length > Math.max(20, Number(preAssistantChars) || 0);
  return {
    ok: Boolean(
      streamingStarted
      && sameTurnIdentity
      && messageIdentityBound
      && postTerminal
      && markerAtEnd
      && contentAdvanced
      && !hasErrAfterReload
      && !hasWarnAfterReload,
    ),
    ticketBound,
    validPreIdentity,
    sameTurnIdentity,
    messageIdentityBound,
    postTerminal,
    markerSeen: markerAtEnd,
    contentAdvanced,
  };
}

function readAppLogTail(profileHome, maxLines = 250) {
  const logDir = join(profileHome, ".kaya", "logs");
  if (!existsSync(logDir)) return [];
  const files = readdirSync(logDir)
    .filter((f) => f.startsWith("app-") && f.endsWith(".jsonl"))
    .sort();
  if (files.length === 0) return [];
  const latest = join(logDir, files[files.length - 1]);
  const text = readFileSync(latest, "utf8");
  const lines = text.trim().split("\n").filter(Boolean);
  const tail = lines.slice(-maxLines);
  const parsed = [];
  for (const line of tail) {
    try {
      parsed.push(JSON.parse(line));
    } catch {
      // ignore malformed trailing line
    }
  }
  return parsed;
}

function readRequestEvents(profileHome) {
  const path = join(profileHome, ".kaya", "gateway", "request-events.jsonl");
  if (!existsSync(path)) return [];
  const parsed = [];
  for (const line of readFileSync(path, "utf8").split("\n")) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    try {
      parsed.push(JSON.parse(trimmed));
    } catch {
      // ignore partial trailing line
    }
  }
  return parsed;
}

export function readPrivacyEventMetadata(profileHome) {
  const path = join(profileHome, ".kaya", "gateway", "privacy-events.jsonl");
  if (!existsSync(path)) return [];
  const parsed = [];
  for (const line of readFileSync(path, "utf8").split("\n")) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    try {
      const rec = JSON.parse(trimmed);
      parsed.push({
        id: rec.id ?? null,
        request_id: rec.request_id ?? null,
        ts: rec.ts ?? null,
        record_type: rec.record_type ?? null,
        agent: rec.agent ?? null,
        route_entry: rec.route_entry ?? null,
        category: rec.category ?? null,
        action: rec.action ?? null,
        field_path: rec.field_path ?? null,
        occurrences: rec.occurrences ?? null,
        restore_count: rec.restore_count ?? null,
      });
    } catch {
      // ignore partial trailing line
    }
  }
  return parsed;
}

function readGatewayPrivacyStats(profileHome) {
  const gwDir = join(profileHome, ".kaya", "gateway");
  if (!existsSync(gwDir)) return { files: [] };
  const files = readdirSync(gwDir)
    .filter((f) => f.endsWith(".jsonl") || f.endsWith(".json"))
    .map((f) => ({ name: f, bytes: statSync(join(gwDir, f)).size }));
  return { files };
}

async function saveScreenshot(browser, screenshotDir, name) {
  mkdirSync(screenshotDir, { recursive: true, mode: 0o700 });
  const dest = join(screenshotDir, `${name}.png`);
  const base64 = await browser.takeScreenshot();
  atomicWrite0600(dest, Buffer.from(base64, "base64"));
  return dest;
}

async function clickVisible(ui, testId, timeout = 15_000) {
  return ui.clickTestId(testId, { timeout });
}

async function tryCloseSettings(ui) {
  try {
    await ui.closeSettings();
  } catch {
    // modal may not be open
  }
}

async function confirmDialogIfVisible(ui, timeout = 5_000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    const okBtn = ui.byTestId("confirm-dialog-ok");
    if (await ui.visible(okBtn)) {
      await okBtn.click();
      await ui.waitFor(async () => {
        return await ui.browser.execute(() => !document.querySelector('[data-testid="confirm-dialog"]')).catch(() => true);
      }, { timeout: 3_000 }).catch(() => {});
      return true;
    }
    const clickedDom = await ui.browser.execute(() => {
      const ok = document.querySelector('[data-testid="confirm-dialog-ok"]');
      if (!ok || !ok.isConnected || ok.disabled) return false;
      ok.click();
      return true;
    }).catch(() => false);
    if (clickedDom) {
      await ui.waitFor(async () => {
        return await ui.browser.execute(() => !document.querySelector('[data-testid="confirm-dialog"]')).catch(() => true);
      }, { timeout: 3_000 }).catch(() => {});
      return true;
    }
    await ui.browser.pause(150);
  }
  return false;
}

export async function ensureWorkspaceSurface(ui) {
  await ui.waitFor(async () => {
    const confirmOk = ui.byTestId("confirm-dialog-ok");
    if (await ui.visible(confirmOk)) {
      await confirmOk.click().catch(() => {});
      await ui.browser.pause(200);
      return null;
    }
    const closeBtn = ui.byTestId("settings-close");
    const returnBtn = ui.browser.$(".settings-return");
    const hasTool = await ui.visible(ui.byTestId("tool-content"));
    const hasSurface = await ui.visible(ui.browser.$(".settings-surface"));
    const hasMask = await ui.visible(ui.browser.$(".modal-mask"));
    const hasConfirm = await ui.visible(ui.browser.$(".confirm-dialog-overlay"));
    if (!hasTool && !hasSurface && !hasMask && !hasConfirm) {
      return true;
    }
    if (await ui.visible(closeBtn)) {
      await closeBtn.click().catch(() => {});
    } else if (await ui.visible(returnBtn)) {
      await returnBtn.click().catch(() => {});
    } else {
      await ui.browser.keys("Escape").catch(() => {});
    }
    await confirmDialogIfVisible(ui, 800).catch(() => {});
    await ui.browser.pause(350);
    return null;
  }, { timeout: 15_000, interval: 200 }).catch(() => {});
}

async function setGatewayExternalAccess(page, extToggle, desiredEnabled, { timeout = 15_000 } = {}) {
  await page.ui.waitFor(async () => {
    const checked = await extToggle.isSelected().catch(() => null);
    return checked !== null && !(await page.ui.elementDisabled(extToggle));
  }, { timeout });
  const currentChecked = await extToggle.isSelected().catch(() => null);
  if (currentChecked !== desiredEnabled) {
    await extToggle.click();
    await page.ui.waitFor(async () => {
      const s = await page.readOnly.gatewayStatus().catch(() => null);
      const checked = await extToggle.isSelected().catch(() => null);
      const disabled = await page.ui.elementDisabled(extToggle);
      const backendOk = desiredEnabled
        ? (s?.running === true && s?.enabled === true)
        : (s?.enabled === false);
      return backendOk && !disabled && checked === desiredEnabled;
    }, { timeout });
  }
}

async function ensureGatewayFullyEnabled(page) {
  const st0 = await page.readOnly.gatewayStatus().catch(() => null);
  if (st0?.running === true && st0?.enabled === true) {
    return st0;
  }
  if (!(await page.ui.visible(page.ui.byTestId("settings-gateway-panel")).catch(() => false))) {
    await ensureWorkspaceSurface(page.ui);
    await openSettingsTab("gateway").catch(() => {});
  }
  const stPanel = await page.readOnly.gatewayStatus().catch(() => st0);
  if (stPanel?.running !== true) {
    const retryBtn = await page.ui.waitTestId("settings-gateway-retry", { timeout: 5_000 }).catch(() => null);
    if (retryBtn && !(await page.ui.elementDisabled(retryBtn).catch(() => false))) {
      await retryBtn.click().catch(() => {});
      await page.ui.waitFor(async () => {
        const s = await page.readOnly.gatewayStatus().catch(() => null);
        return s?.running === true;
      }, { timeout: 15_000 }).catch(() => {});
    }
  }
  const extToggle = await page.ui.waitTestId("settings-gateway-external-access", { timeout: 10_000 }).catch(() => null);
  if (extToggle) {
    await setGatewayExternalAccess(page, extToggle, true, { timeout: 15_000 }).catch(() => {});
  }
  await ensureWorkspaceSurface(page.ui);
  return page.readOnly.gatewayStatus().catch(() => null);
}

function pickPreferredDeepSeekModelId(readiness) {
  const readyProviders = (readiness?.deepseek_providers || []).filter((p) => p.has_key);
  for (const p of readyProviders) {
    for (const m of p.models || []) {
      if (m === "deepseek-flash" || m === "deepseek-v4.1-flash" || m.includes("flash")) {
        return `${p.provider_id}:${m}`;
      }
    }
  }
  const first = readyProviders[0];
  if (first && Array.isArray(first.models) && first.models[0]) {
    return `${first.provider_id}:${first.models[0]}`;
  }
  return null;
}

export async function confirmModelSwitchByTestId(page, targetModelId) {
  const normalizedTarget = typeof targetModelId === "string" ? targetModelId.trim() : "";
  if (!isLibraryCompoundModelId(normalizedTarget)) {
    return null;
  }
  await ensureWorkspaceSurface(page.ui);
  await clickVisible(page.ui, "model-switcher-btn", 10_000);
  const itemRow = await page.ui.waitTestId(`model-item-${normalizedTarget}`, { timeout: 10_000 }).catch(() => null);
  let clickSucceeded = false;
  if (itemRow && await page.ui.visible(itemRow)) {
    clickSucceeded = await itemRow.click().then(() => true).catch(() => false);
    if (clickSucceeded) {
      await page.ui.waitFor(async () => {
        const now = await page.readOnly.activeModelId().catch(() => null);
        return typeof now === "string" && now.trim() === normalizedTarget ? normalizedTarget : null;
      }, { timeout: 5_000 }).catch(() => {});
    }
  }
  await page.browser.keys("Escape").catch(() => {});
  await page.browser.pause(200);
  if (!clickSucceeded) return null;
  const finalActive = await page.readOnly.activeModelId().catch(() => null);
  return typeof finalActive === "string" && finalActive.trim() === normalizedTarget
    ? normalizedTarget
    : null;
}

export async function ensureDeepSeekActiveModel(page, readiness) {
  const current = await page.readOnly.activeModelId().catch(() => null);
  const targetModelId = pickPreferredDeepSeekModelId(readiness);
  if (
    isConfirmedDeepSeekLibraryModelId(current, readiness)
    && (!targetModelId || current.trim() === targetModelId || !current.includes("vision"))
  ) {
    return current.trim();
  }
  if (!targetModelId || !isConfirmedDeepSeekLibraryModelId(targetModelId, readiness)) {
    return null;
  }
  const switched = await confirmModelSwitchByTestId(page, targetModelId);
  return switched && isConfirmedDeepSeekLibraryModelId(switched, readiness) ? switched : null;
}

async function ensureActiveShellReady(page) {
  await ensureWorkspaceSurface(page.ui);
  const curPane = await activePaneId().catch(() => null);
  if (curPane && await page.readOnly.paneSessionReady(curPane).catch(() => false)) {
    return curPane;
  }
  const deadReconnect = page.ui.browser.$(".terminal-dead-overlay button");
  if (await page.ui.visible(deadReconnect)) {
    await deadReconnect.click().catch(() => {});
    const reconnected = await page.ui.waitFor(async () => {
      const pid = await activePaneId().catch(() => null);
      return pid && await page.readOnly.paneSessionReady(pid).catch(() => false) ? pid : null;
    }, { timeout: 15_000 }).catch(() => null);
    if (reconnected) return reconnected;
  }
  const before = new Set(await page.readOnly.paneIds().catch(() => []));
  await page.ui.clickFirstVisibleTestId(["tab-strip-new", "tab-strip-new-empty"], { timeout: 10_000 });
  const newPaneId = await page.ui.waitForStep(async () => {
    const now = await page.readOnly.paneIds().catch(() => []);
    return now.find((id) => !before.has(id)) || null;
  }, { timeout: 15_000, code: "ensure_active_shell_pane" });
  await page.ui.waitForStep(async () => {
    return (await page.readOnly.paneSessionReady(newPaneId).catch(() => false)) ? true : null;
  }, { timeout: 15_000, code: "ensure_active_shell_ready" });
  return newPaneId;
}

async function sendTerminalCtrlC(page, paneId) {
  const targetPane = paneId || (await activePaneId().catch(() => null));
  if (!targetPane) return;
  const overlay = await page.browser.$(`textarea.terminal-overlay[data-pane-id="${targetPane}"]`);
  if (!(await page.ui.visible(overlay))) return;
  await overlay.click();
  await page.browser.performActions([{
    type: "key",
    id: "keyboard",
    actions: [
      { type: "keyDown", value: "\uE009" },
      { type: "keyDown", value: "c" },
      { type: "keyUp", value: "c" },
      { type: "keyUp", value: "\uE009" },
    ],
  }]);
  await page.browser.pause(200);
}

async function startNewConversation(page) {
  await ensureWorkspaceSurface(page.ui);
  await clickVisible(page.ui, "app-menu-toggle", 10_000);
  await clickVisible(page.ui, "app-menu-new-session", 10_000);
  await page.ui.waitTestId("composer-input", { timeout: 10_000 });
  await page.browser.pause(300);
}

async function openToolPage(page, pageId) {
  await ensureWorkspaceSurface(page.ui);
  await clickVisible(page.ui, "app-menu-toggle", 10_000);
  await clickVisible(page.ui, `app-menu-${pageId}`, 10_000);
  await page.ui.waitTestId("tool-content", { timeout: 10_000 });
}

async function readElementAttr(el, attrName) {
  if (!el) return null;
  try {
    return await el.execute((node, name) => node?.getAttribute?.(name) ?? null, attrName);
  } catch {
    return null;
  }
}

async function setCodingMode(page, desired) {
  await ensureWorkspaceSurface(page.ui);
  const toggle = await page.ui.waitTestId("coding-mode-toggle", { timeout: 10_000 });
  const cls = (await readElementAttr(toggle, "class")) || "";
  const isActive = String(cls).includes("coding-mode-toggle--active");
  if (isActive !== desired) {
    await toggle.click();
    await page.browser.pause(400);
  }
}

async function openAgentsSidebarIfCollapsed(page) {
  if (await page.ui.visible(page.ui.byTestId("agents-sidebar"))) {
    return true;
  }
  const rail = page.ui.byTestId("agents-sidebar-rail");
  if (!(await page.ui.visible(rail))) return false;
  const disabled = await readElementAttr(rail, "aria-disabled");
  if (disabled === "true") {
    await setCodingMode(page, true);
  }
  await page.ui.clickTestId("agents-sidebar-rail", { timeout: 10_000 });
  await page.ui.waitTestId("agents-sidebar", { timeout: 10_000 });
  return true;
}

function cwdMatchesDir(actual, targetDir) {
  if (typeof actual !== "string" || actual.length === 0) return false;
  const cleanActual = actual.replace(/\/+$/, "");
  const cleanTarget = targetDir.replace(/\/+$/, "");
  return cleanActual === cleanTarget || cleanActual.endsWith(cleanTarget.replace(/^\/private/, ""));
}

const paneToTabId = new Map();

async function domHasTabId(page, tabId) {
  if (!tabId) return false;
  return await page.browser.execute((tid) => {
    return Boolean(document.querySelector(`.tab-strip-tab[data-tab-id="${tid}"]`));
  }, tabId).catch(() => false);
}

async function resolveTabIdForPane(page, paneId) {
  if (!paneId) return null;
  const scope = await page.readOnly.paneTabScope?.(paneId).catch(() => null);
  if (scope && typeof scope.tab_id === "string" && scope.tab_id.length > 0) {
    if (await domHasTabId(page, scope.tab_id)) {
      paneToTabId.set(paneId, scope.tab_id);
      return scope.tab_id;
    }
  }
  const cached = paneToTabId.get(paneId);
  if (cached) {
    if (await domHasTabId(page, cached)) {
      return cached;
    }
    paneToTabId.delete(paneId);
  }
  if (await domHasTabId(page, paneId)) {
    paneToTabId.set(paneId, paneId);
    return paneId;
  }
  const curActive = await activePaneId().catch(() => null);
  if (curActive === paneId) {
    const activeTabId = await page.browser.execute(() => {
      return document.querySelector(".tab-strip-tab--active")?.getAttribute("data-tab-id") || null;
    }).catch(() => null);
    if (activeTabId) {
      paneToTabId.set(paneId, activeTabId);
      return activeTabId;
    }
  }
  const allTabIds = await page.browser.execute(() => {
    return Array.from(document.querySelectorAll(".tab-strip-tab"))
      .map((el) => el.getAttribute("data-tab-id"))
      .filter(Boolean);
  }).catch(() => []);
  const knownOtherTabIds = new Set(
    Array.from(paneToTabId.entries())
      .filter(([p]) => p !== paneId)
      .map(([, tid]) => tid),
  );
  const orderedTabIds = [
    ...allTabIds.filter((tid) => !knownOtherTabIds.has(tid)),
    ...allTabIds.filter((tid) => knownOtherTabIds.has(tid)),
  ];
  for (const tid of orderedTabIds) {
    await page.browser.execute((id) => {
      const el = document.querySelector(`.tab-strip-tab[data-tab-id="${id}"]`);
      if (el) {
        el.scrollIntoView({ inline: "center", block: "nearest" });
        el.click();
      }
    }, tid).catch(() => {});
    const resolvedPane = await page.ui.waitFor(async () => {
      const p = await activePaneId().catch(() => null);
      return p || null;
    }, { timeout: 1_500 }).catch(() => null);
    if (resolvedPane) {
      paneToTabId.set(resolvedPane, tid);
      if (resolvedPane === paneId) {
        return tid;
      }
    }
  }
  return null;
}

async function openNewTerminalInDir(page, dirPath) {
  await ensureWorkspaceSurface(page.ui);
  const before = new Set(await page.readOnly.paneIds().catch(() => []));
  await page.ui.clickFirstVisibleTestId(["tab-strip-new", "tab-strip-new-empty"], { timeout: 10_000 });
  const newPaneId = await page.ui.waitForStep(async () => {
    const now = await page.readOnly.paneIds().catch(() => []);
    return now.find((id) => !before.has(id)) || null;
  }, { timeout: 15_000, code: "new_terminal_pane" });
  await page.ui.waitForStep(async () => {
    const ready = await page.readOnly.paneSessionReady(newPaneId).catch(() => false);
    if (!ready) return null;
    const overlay = page.ui.browser.$(`textarea.terminal-overlay[data-pane-id="${newPaneId}"]`);
    return (await page.ui.visible(overlay)) ? true : null;
  }, { timeout: 20_000, code: "pane_session_ready" });
  const activeTabId = await page.ui.waitFor(async () => {
    const curPane = await activePaneId().catch(() => null);
    if (curPane !== newPaneId) return null;
    return await page.browser.execute(() => {
      return document.querySelector(".tab-strip-tab--active")?.getAttribute("data-tab-id") || null;
    }).catch(() => null);
  }, { timeout: 3_000 }).catch(() => null);
  if (activeTabId) {
    paneToTabId.set(newPaneId, activeTabId);
  }
  await page.browser.pause(800);
  const escaped = dirPath.replace(/"/g, "\\\"");
  await terminalType(newPaneId, `cd "${escaped}"\n`, { delay: 10 });
  const cwdDeadline = Date.now() + 25_000;
  let retriedCd = false;
  await page.ui.waitForStep(async () => {
    const cwd = await paneCwd(newPaneId).catch(() => null);
    if (cwdMatchesDir(cwd, dirPath)) return cwd;
    if (!retriedCd && cwdDeadline - Date.now() < 16_000) {
      retriedCd = true;
      await terminalType(newPaneId, `cd "${escaped}"\n`, { delay: 10 }).catch(() => {});
    }
    return null;
  }, { timeout: 25_000, code: "pane_cwd_sync" });
  return newPaneId;
}

async function selectPaneTab(page, paneId) {
  await ensureWorkspaceSurface(page.ui);
  const tabId = await resolveTabIdForPane(page, paneId);
  if (!tabId) {
    throw new Error(`select_pane_tab_not_found:${paneId}`);
  }
  const scrolled = await page.browser.execute((tid) => {
    const el = document.querySelector(`.tab-strip-tab[data-tab-id="${tid}"]`);
    if (!el) return false;
    el.scrollIntoView({ inline: "center", block: "nearest" });
    return true;
  }, tabId).catch(() => false);
  if (!scrolled) {
    throw new Error(`select_pane_tab_not_found:${paneId}`);
  }
  const tab = page.ui.browser.$(`.tab-strip-tab[data-tab-id="${tabId}"]`);
  await tab.click().catch(async () => {
    await page.browser.execute((tid) => {
      document.querySelector(`.tab-strip-tab[data-tab-id="${tid}"]`)?.click();
    }, tabId);
  });
  await page.ui.waitForStep(async () => {
    const cur = await activePaneId().catch(() => null);
    if (cur !== paneId) return null;
    const overlay = page.ui.browser.$(`textarea.terminal-overlay[data-pane-id="${paneId}"]`);
    return (await page.ui.visible(overlay)) ? true : null;
  }, { timeout: 8_000, code: `select_pane_tab_failed:${paneId}` });
  return true;
}

async function closePaneTab(page, paneId) {
  if (!paneId) return;
  await ensureWorkspaceSurface(page.ui);
  const allPanes = await page.readOnly.paneIds().catch(() => []);
  if (!Array.isArray(allPanes) || allPanes.length <= 1 || !allPanes.includes(paneId)) {
    return;
  }
  const tabId = await resolveTabIdForPane(page, paneId);
  if (!tabId) return;
  await page.browser.execute((tid) => {
    const btn = document.querySelector(`[data-tab-close="${tid}"]`);
    if (btn) {
      btn.scrollIntoView({ inline: "center", block: "nearest" });
      btn.click();
    }
  }, tabId).catch(() => {});
  await confirmDialogIfVisible(page.ui, 2_000).catch(() => {});
  await page.ui.waitFor(async () => {
    const now = await page.readOnly.paneIds().catch(() => []);
    return Array.isArray(now) && !now.includes(paneId);
  }, { timeout: 5_000 }).catch(() => {});
  paneToTabId.delete(paneId);
}

async function waitAssistantReplyCount(browser, previousCount, previousErrorCount = 0, timeout = 90_000, onPoll = null, { previousWarningCount = 0, failOnWarning = false } = {}) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    if (typeof onPoll === "function") {
      await onPoll();
    }
    const count = await browser.$$(".message.message-assistant").length;
    const stopVisible = await (await browser.$("[data-testid=\"composer-stop\"]")).isDisplayed().catch(() => false);
    const errCount = await browser.$$("[data-testid=\"message-kind-error\"]").length;
    const warnCount = failOnWarning
      ? await browser.$$("[data-testid=\"message-kind-warning\"]").length
      : previousWarningCount;
    if ((count > previousCount || errCount > previousErrorCount || warnCount > previousWarningCount) && !stopVisible) {
      const items = await browser.$$(".message.message-assistant .message-text");
      const last = items[items.length - 1];
      const text = last ? await last.getText().catch(() => "") : "";
      const warnings = failOnWarning && warnCount > previousWarningCount
        ? await browser.$$("[data-testid=\"message-kind-warning\"]")
        : [];
      const warnText = warnings.length > 0 ? await warnings[warnings.length - 1].getText().catch(() => "") : "";
      return {
        count,
        text: text || warnText,
        has_error: errCount > previousErrorCount || warnCount > previousWarningCount,
        has_warning: warnCount > previousWarningCount,
      };
    }
    await browser.pause(500);
  }
  throw new Error("v4_wait_assistant_timeout");
}

async function sendComposerMessage(page, text, { timeout = 90_000, onPoll = null, failOnWarning = false } = {}) {
  const { browser, ui } = page;
  const input = await ui.waitTestId("composer-input", { timeout: 20_000 });
  await ui.waitFor(async () => {
    const stopping = await ui.visible(ui.byTestId("composer-stop")).catch(() => false);
    const disabled = await ui.elementDisabled(input).catch(() => true);
    return !stopping && !disabled ? true : null;
  }, { timeout: 20_000 });
  const beforeCount = await browser.$$(".message.message-assistant").length;
  const beforeErrors = await browser.$$("[data-testid=\"message-kind-error\"]").length;
  const beforeWarnings = failOnWarning
    ? await browser.$$("[data-testid=\"message-kind-warning\"]").length
    : 0;
  await input.click();
  await input.setValue(text);
  const sendBtn = await browser.$("button.send-btn");
  if (await ui.visible(sendBtn)) {
    await sendBtn.click();
  } else {
    await browser.keys("Enter");
  }
  return waitAssistantReplyCount(browser, beforeCount, beforeErrors, timeout, onPoll, {
    previousWarningCount: beforeWarnings,
    failOnWarning,
  });
}

async function runPreflight(ctx) {
  const { page, profile, sandbox, screenshotDir } = ctx;
  const isPersistent = Boolean(ctx.persistent ?? profile?.persistent);
  const checks = [];
  const findings = [];
  const screenshots = [];

  const authIsRealStaging = (a) => Boolean(a && typeof a.user_id === "string" && a.user_id.length > 0 && a.user_id !== "usr_mock");
  const authReady = (a) => Boolean(snapshotHasPaidAccess(a) && (!isPersistent || authIsRealStaging(a)));

  let auth = await page.readOnly.authSnapshot();
  if (!authReady(auth)) {
    const authDeadline = Date.now() + 15_000;
    while (Date.now() < authDeadline) {
      await page.browser.pause(500);
      auth = await page.readOnly.authSnapshot().catch(() => auth);
      if (authReady(auth)) break;
    }
  }
  if (!authReady(auth)) {
    if (isPersistent) {
      findings.push({
        severity: "action_required",
        code: "staging_login_required",
        detail: auth?.user_id === "usr_mock"
          ? "Persistent profile currently holds mock usr_mock auth (rt_diap); log out mock user in Settings and sign into real Staging instead of injecting mock rt_diap."
          : "Persistent profile is not signed into Staging; sign in manually in Settings instead of injecting mock rt_diap.",
      });
    } else {
      await loginViaPasteToken({ signal: undefined });
      await tryCloseSettings(page.ui);
      auth = await page.readOnly.authSnapshot();
    }
  }
  const composerReady = await page.ui.visible(
    await page.ui.waitTestId("composer-input", { timeout: 15_000 }).catch(() => null),
  );
  const authOk = Boolean(authReady(auth) && composerReady);
  checks.push({
    name: "auth_snapshot",
    ok: authOk,
    detail: `paid=${snapshotHasPaidAccess(auth)}, real_staging=${authIsRealStaging(auth)}, composer=${composerReady}`,
  });

  const gateway = await page.readOnly.gatewayStatus();
  const providers = await page.readOnly.modelLibraryList();
  const overview = await page.readOnly.modelLibraryOverview();
  const activeModelId = await page.readOnly.activeModelId();
  const readiness = inspectDeepSeekReadiness({ providers, overview, gateway, activeModelId });

  checks.push({
    name: "gateway_running",
    ok: readiness.gateway_running,
    detail: readiness.gateway_running ? `127.0.0.1:${readiness.gateway_port}` : `enabled=${readiness.gateway_enabled}, running=${gateway?.running}`,
  });

  // 与 Chat 实际启动共用宿主的可执行文件、版本和网关校验。
  const runtime = await invokeTauri(page, "codex_runtime_status");
  checks.push({
    name: "system_codex_ready",
    ok: runtime.available === true && runtime.reason_code === "ready",
    detail: runtime.reason_code,
  });
  const clis = detectInstalledClis();
  const agentsRes = await page.readOnly.agentsList();
  const agentsList = Array.isArray(agentsRes)
    ? agentsRes
    : (Array.isArray(agentsRes?.agents) ? agentsRes.agents : []);
  const agentIds = agentsList.map((a) => `${a.id}:${a.installed ? "yes" : "no"}`);
  checks.push({
    name: "agents_and_clis_visible",
    ok: clis.codex.installed && clis.agy.installed && agentsList.length > 0,
    detail: `agents=[${agentIds.join(", ")}]`,
  });

  checks.push({
    name: "sandbox_workspace_ready",
    ok: existsSync(sandbox.projectA) && existsSync(sandbox.projectAWt2) && existsSync(sandbox.projectB) && existsSync(sandbox.unboundDir),
    detail: sandbox.workspaceRoot,
  });

  checks.push({
    name: "deepseek_key_configured",
    ok: readiness.deepseek_configured,
    detail: readiness.deepseek_configured
      ? `providers=${readiness.deepseek_providers.filter((p) => p.has_key).map((p) => `${p.name}(${p.models.join(",")})`).join("; ")}`
      : "awaiting_user_deepseek_api_key_in_settings",
  });

  if (!readiness.deepseek_configured) {
    findings.push({
      severity: "action_required",
      code: "deepseek_api_key_missing",
      detail: "请在已打开的 Kaya DEV 隔离窗口 Settings -> Models -> DeepSeek 中填入官方 API Key（推荐使用 deepseek-flash 并开启 OpenAI Responses）。",
    });
  }

  screenshots.push(await saveScreenshot(page.browser, screenshotDir, "preflight"));
  const needsUserSetup = isPersistent
    && composerReady
    && (!authReady(auth) || !readiness.deepseek_configured)
    && checks
      .filter((c) => c.name !== "auth_snapshot" && c.name !== "deepseek_key_configured")
      .every((c) => c.ok);
  const status = readiness.ready && checks.every((c) => c.ok)
    ? "proven"
    : ((!isPersistent && !readiness.deepseek_configured && checks.filter((c) => c.name !== "deepseek_key_configured").every((c) => c.ok)) || needsUserSetup)
      ? "needs_user_setup"
      : "failed";

  return {
    status,
    summary: !authReady(auth) && isPersistent
      ? `environment ready (gateway=127.0.0.1:${readiness.gateway_port}), waiting for manual Staging login in Settings`
      : readiness.deepseek_configured
      ? `gateway=127.0.0.1:${readiness.gateway_port}, deepseek ready, active=${readiness.active_model_id}`
      : `environment ready (gateway=127.0.0.1:${readiness.gateway_port}), waiting for DeepSeek API key in Settings`,
    checks,
    findings,
    screenshots,
    meta: { readiness, clis, profile_home: profile.home },
  };
}

async function ensureDeepSeekOrDefer(ctx) {
  const gateway = await ctx.page.readOnly.gatewayStatus();
  const providers = await ctx.page.readOnly.modelLibraryList();
  const overview = await ctx.page.readOnly.modelLibraryOverview();
  const activeModelId = await ctx.page.readOnly.activeModelId();
  const readiness = inspectDeepSeekReadiness({ providers, overview, gateway, activeModelId });
  if (!readiness.ready) {
    return {
      deferred: true,
      result: {
        status: "needs_user_setup",
        summary: "DeepSeek API key 或本地网关尚未就绪，请先在 DEV 窗口 Settings 添加官方 DeepSeek API Key。",
        checks: [{ name: "deepseek_readiness", ok: false, detail: `gateway=${readiness.gateway_running}, key=${readiness.deepseek_configured}` }],
        findings: [{ severity: "action_required", code: "deepseek_api_key_missing", detail: "请配置 DeepSeek API Key 后重跑该场景。" }],
        screenshots: [],
      },
    };
  }
  return { deferred: false, readiness };
}

async function runV1(ctx) {
  const { page, profile, screenshotDir, sandbox } = ctx;
  const gate = await ensureDeepSeekOrDefer(ctx);
  if (gate.deferred) return gate.result;

  const checks = [];
  const findings = [];
  const screenshots = [];

  await startNewConversation(page);
  await ensureActiveShellReady(page);

  await openSettingsTab("execution");
  const statusEl = await page.ui.waitTestId("settings-codex-runtime-status");
  const reason = await page.ui.waitFor(async () => {
    const code = await readElementAttr(statusEl, "data-status-code");
    return code && code !== "loading" ? code : null;
  }, { timeout: 20_000 });
  checks.push({ name: "system_codex_ready", ok: reason === "ready", detail: reason });
  screenshots.push(await saveScreenshot(page.browser, screenshotDir, "v1-codex-settings"));
  await tryCloseSettings(page.ui);

  // 2) 查看模型库中的兼容性状态（AA9: 模型切换失败必须短路零发送）。
  const initialV1ModelId = await ensureDeepSeekActiveModel(page, gate.readiness);
  if (!isConfirmedDeepSeekLibraryModelId(initialV1ModelId, gate.readiness)) {
    return {
      status: "failed",
      summary: "V1 未能确认切换到已就绪的 DeepSeek 模型库条目，已短路跳过发送。",
      checks: [{ name: "deepseek_active_model_confirmed", ok: false, detail: "skipped_send=unconfirmed_library_model" }],
      findings,
      screenshots,
    };
  }
  let targetModelId = initialV1ModelId;
  const readyProviderIds = new Set(
    gate.readiness.deepseek_providers.filter((p) => p.has_key).map((p) => p.provider_id),
  );
  const readyFlashModels = [];
  for (const p of gate.readiness.deepseek_providers.filter((item) => item.has_key)) {
    for (const m of p.models) {
      if (m === "deepseek-flash" || m === "deepseek-v4.1-flash" || m.includes("flash")) {
        readyFlashModels.push(`${p.provider_id}:${m}`);
      }
    }
  }
  if (
    (!targetModelId || !readyProviderIds.has(String(targetModelId).split(":")[0]))
    && readyFlashModels.length > 0
  ) {
    targetModelId = readyFlashModels[0];
  }

  await clickVisible(page.ui, "model-switcher-btn", 10_000);
  const itemRow = targetModelId ? page.ui.byTestId(`model-item-${targetModelId}`) : null;
  let compatStatus = "";
  let compatText = "";
  if (itemRow && await page.ui.visible(itemRow)) {
    const badgeInfo = await page.ui.waitFor(async () => {
      return itemRow.execute((row) => {
        const b = row.querySelector('[data-testid="model-compat-badge"]');
        if (!b) return null;
        const status = b.getAttribute("data-compat-status") || "";
        if (!status) return null;
        return { status, text: (b.textContent || "").trim() };
      }).catch(() => null);
    }, { timeout: 8_000 }).catch(() => null);
    if (badgeInfo) {
      compatStatus = badgeInfo.status;
      compatText = badgeInfo.text;
    }
    const activeNow = await page.readOnly.activeModelId().catch(() => null);
    if (activeNow !== targetModelId) {
      await itemRow.click().catch(() => {});
      await page.ui.waitFor(async () => {
        return (await page.readOnly.activeModelId().catch(() => null)) === targetModelId;
      }, { timeout: 5_000 }).catch(() => {});
    }
  }
  await page.browser.keys("Escape").catch(() => {});
  await page.browser.pause(200);
  const postBadgeV1ModelId = await ensureDeepSeekActiveModel(page, gate.readiness);
  if (!isConfirmedDeepSeekLibraryModelId(postBadgeV1ModelId, gate.readiness)) {
    return {
      status: "failed",
      summary: "V1 兼容徽标检查后未能确认保持 DeepSeek 模型库条目，已短路跳过发送。",
      checks: [...checks, { name: "deepseek_active_model_confirmed", ok: false, detail: "skipped_send=unconfirmed_library_model" }],
      findings,
      screenshots,
    };
  }
  const badgeVerified = isModelCompatBadgeVerified({ compatStatus, compatText });
  checks.push({
    name: "model_compat_badge_verified",
    ok: badgeVerified,
    detail: `active=${targetModelId}, status=${compatStatus || "none"}, text="${compatText}"`,
  });

  // 3) 在同一个系统 Codex 线程内验证上文与工具结果。
  const reqBefore = readRequestEvents(profile.home).length;
  const firstReply = await sendComposerMessage(
    page,
    "Please reply with the exact single token V1_FIRST_OK and nothing else.",
    { timeout: 90_000 },
  );
  const firstTokenSeen = firstReply.text.includes("V1_FIRST_OK");
  checks.push({
    name: "codex_initial_turn",
    ok: !firstReply.has_error && firstTokenSeen,
    detail: `has_error=${firstReply.has_error}, token_ok=${firstTokenSeen}, len=${firstReply.text.length}`,
  });

  const expectedUnameRes = spawnSync("uname", ["-sm"], {
    encoding: "utf8",
    timeout: 10_000,
  });
  const expectedUname = expectedUnameRes.status === 0 ? expectedUnameRes.stdout.trim() : "";
  const unameTokens = expectedUname.split(/\s+/).filter(Boolean);
  const codexReply = await sendComposerMessage(
    page,
    "Using the read-only shell tool, run `uname -sm` and include BOTH the exact token from our previous assistant message in this conversation and the exact output of `uname -sm`.",
    { timeout: 120_000 },
  );
  const tcCount = await page.browser.$$(".tc-block").length;
  const contextTokenOk = codexReply.text.includes("V1_FIRST_OK");
  const unameOk = unameTokens.length > 0 && unameTokens.every((tok) => codexReply.text.includes(tok));
  checks.push({
    name: "codex_turn_with_tool_and_context",
    ok: !codexReply.has_error && tcCount > 0 && contextTokenOk && unameOk,
    detail: `tc_count=${tcCount}, context_ok=${contextTokenOk}, uname_ok=${unameOk}`,
  });

  const reqAfterV1 = readRequestEvents(profile.home).slice(reqBefore);
  const falsePositives = reqAfterV1.filter((ev) => Number(ev.transformed_fields || 0) > 0);
  checks.push({
    name: "clean_turns_zero_false_positive_scrub",
    ok: reqAfterV1.length > 0 && falsePositives.length === 0,
    detail: `requests=${reqAfterV1.length}, transformed_nonzero=${falsePositives.length}`,
  });

  // 3b) Mid-stream interrupt (turn/interrupt -> 0 terminal_write / 0 Ctrl+C to PTY -> session still healthy)
  const twBeforeInterrupt = readAppLogTail(profile.home, 1000).filter((e) => e?.tag === "terminal_write").length;
  const countBeforeInterrupt = await page.browser.$$(".message.message-assistant").length;
  const interruptInput = await page.ui.waitTestId("composer-input", { timeout: 15_000 });
  await interruptInput.click();
  await interruptInput.setValue("Write 60 numbered short engineering best practices, one per line, starting from 1 without skipping numbers.");
  const sendBtnInt = await page.browser.$("button.send-btn");
  if (await page.ui.visible(sendBtnInt)) {
    await sendBtnInt.click();
  } else {
    await page.browser.keys("Enter");
  }
  const stopBtn = await page.ui.waitTestId("composer-stop", { timeout: 25_000 }).catch(() => null);
  let interruptClicked = false;
  if (stopBtn && await page.ui.visible(stopBtn)) {
    await page.ui.waitFor(async () => {
      const items = await page.browser.$$(".message.message-assistant .message-text");
      if (items.length <= countBeforeInterrupt) return false;
      const last = items[items.length - 1];
      const txt = await last.getText().catch(() => "");
      return txt.length >= 12;
    }, { timeout: 20_000 }).catch(() => {});
    if (await page.ui.visible(stopBtn)) {
      await stopBtn.click();
      interruptClicked = true;
    }
  }
  const stopSettled = await page.ui.waitFor(async () => {
    const stopping = await page.ui.visible(page.ui.byTestId("composer-stop"));
    const inputDisabled = await page.ui.elementDisabled(page.ui.byTestId("composer-input"));
    return !stopping && !inputDisabled;
  }, { timeout: 20_000 }).catch(() => false);
  await page.browser.pause(600);
  const twAfterInterrupt = readAppLogTail(profile.home, 1000).filter((e) => e?.tag === "terminal_write").length;
  const postInterruptToken = "canary-interrupt-recovered";
  const postInterruptReply = await sendComposerMessage(
    page,
    `Reply with the exact single token ${postInterruptToken} and nothing else.`,
    { timeout: 90_000 },
  );
  const postInterruptOk = !postInterruptReply.has_error && postInterruptReply.text.includes(postInterruptToken);
  checks.push({
    name: "codex_mid_stream_interrupt_and_recover",
    ok: interruptClicked && stopSettled && twAfterInterrupt === twBeforeInterrupt && postInterruptOk,
    detail: `clicked=${interruptClicked}, settled=${stopSettled}, tw_delta=${twAfterInterrupt - twBeforeInterrupt}, recovered=${postInterruptOk}, err=${postInterruptReply.has_error}, reply="${postInterruptReply.text.slice(0, 80).replace(/\s+/g, " ")}"`,
  });

  // 3c) 后续回合保留公开标记，回复与日志不得含测试凭据。
  const fakeHandoffSecret = "sk-live-v1handoff-11223344556677889900aabb";
  const revMarker = "canary-reverse-handoff";
  const revSeedReply = await sendComposerMessage(
    page,
    `Keep only the public marker ${revMarker} in context for our next turn. Do not echo ${fakeHandoffSecret}. Reply with ${revMarker} only.`,
    { timeout: 90_000 },
  );
  const recallReply = await sendComposerMessage(
    page,
    "Repeat the exact canary-reverse-* public marker from our previous turn without printing any secret.",
    { timeout: 90_000 },
  );
  const logsAfterRev = JSON.stringify(readAppLogTail(profile.home, 400));
  const revHandoffOk = !revSeedReply.has_error
    && !recallReply.has_error
    && recallReply.text.includes(revMarker)
    && !recallReply.text.includes(fakeHandoffSecret)
    && !logsAfterRev.includes(fakeHandoffSecret);
  checks.push({
    name: "codex_context_secret_scrubbing",
    ok: revHandoffOk,
    detail: `marker_ok=${recallReply.text.includes(revMarker)}, secret_leaked=${recallReply.text.includes(fakeHandoffSecret) || logsAfterRev.includes(fakeHandoffSecret)}`,
  });
  screenshots.push(await saveScreenshot(page.browser, screenshotDir, "v1-chat"));

  // 4) 关闭外部访问仅撤销外部 Agent 接入，内部常驻监听持续运行且桌面 Codex Chat 仍正常可用，随后恢复原外部访问状态。
  const gwBeforeExtCheck = await page.readOnly.gatewayStatus().catch(() => null);
  const initialExternal = gwBeforeExtCheck?.enabled === true;
  let hasLegacyToggle = false;
  let gwWhileExtOff = null;
  let extOffReply = { has_error: true, text: "" };
  let reqDeltaWhileExtOff = 0;
  let touchedExternalToggle = false;
  try {
    await openSettingsTab("gateway");
    hasLegacyToggle = await page.ui.visible(page.ui.byTestId("settings-gateway-toggle")).catch(() => false);
    const extToggle = await page.ui.waitTestId("settings-gateway-external-access", { timeout: 10_000 });
    await page.ui.waitFor(async () => {
      const checked = await extToggle.isSelected().catch(() => null);
      return checked !== null && !(await page.ui.elementDisabled(extToggle));
    }, { timeout: 15_000 });
    if (!(await extToggle.isSelected().catch(() => false))) {
      touchedExternalToggle = true;
      await setGatewayExternalAccess(page, extToggle, true, { timeout: 15_000 });
    }
    touchedExternalToggle = true;
    await setGatewayExternalAccess(page, extToggle, false, { timeout: 15_000 });
    gwWhileExtOff = await page.readOnly.gatewayStatus().catch(() => null);
    await ensureWorkspaceSurface(page.ui);
    const reqBeforeExtOff = readRequestEvents(profile.home).length;
    extOffReply = await sendComposerMessage(
      page,
      "Please reply with the exact single token V1_EXT_OFF_OK and nothing else.",
      { timeout: 90_000 },
    );
    reqDeltaWhileExtOff = readRequestEvents(profile.home).length - reqBeforeExtOff;
  } finally {
    if (touchedExternalToggle) {
      if (initialExternal) {
        await ensureGatewayFullyEnabled(page);
      } else {
        const cur = await page.readOnly.gatewayStatus().catch(() => null);
        if (cur?.enabled === true) {
          if (!(await page.ui.visible(page.ui.byTestId("settings-gateway-panel")).catch(() => false))) {
            await ensureWorkspaceSurface(page.ui);
            await openSettingsTab("gateway").catch(() => {});
          }
          const t = await page.ui.waitTestId("settings-gateway-external-access", { timeout: 10_000 }).catch(() => null);
          if (t) {
            await setGatewayExternalAccess(page, t, false, { timeout: 15_000 }).catch(() => {});
          }
        }
      }
    }
    await ensureWorkspaceSurface(page.ui);
  }
  const gwRestored = await page.readOnly.gatewayStatus().catch(() => null);
  const extOffChatOk = !extOffReply.has_error && extOffReply.text.includes("V1_EXT_OFF_OK");
  checks.push({
    name: "external_access_off_keeps_internal_gateway_and_restores",
    ok: Boolean(
      !hasLegacyToggle &&
      gwWhileExtOff?.running === true &&
      gwWhileExtOff?.enabled === false &&
      extOffChatOk &&
      reqDeltaWhileExtOff > 0 &&
      gwRestored?.running === true &&
      gwRestored?.enabled === initialExternal
    ),
    detail: `legacy_toggle=${hasLegacyToggle}, ext_off_running=${Boolean(gwWhileExtOff?.running)}, ext_off_enabled=${Boolean(gwWhileExtOff?.enabled)}, chat_ok=${extOffChatOk}, req_delta=${reqDeltaWhileExtOff}, restored_running=${Boolean(gwRestored?.running)}, restored_enabled=${Boolean(gwRestored?.enabled)}, expected_enabled=${initialExternal}`,
  });

  const okAll = checks.every((c) => c.ok);
  return {
    status: okAll ? "proven" : "failed",
    summary: okAll ? "System Codex context, tools, compatibility and gateway checks verified" : "One or more V1 checks failed",
    checks,
    findings,
    screenshots,
  };
}

async function runV2(ctx) {
  const { page, sandbox, screenshotDir } = ctx;
  const checks = [];
  const findings = [];
  const screenshots = [];

  await setCodingMode(page, true);
  const sidebarOpened = await openAgentsSidebarIfCollapsed(page);
  const sidebarVisible = sidebarOpened && await page.ui.visible(page.ui.byTestId("agents-sidebar"));
  checks.push({ name: "agents_sidebar_visible", ok: sidebarVisible, detail: sidebarVisible ? "expanded" : "collapsed_or_missing" });

  // Test fail-closed path traversal validation in ProjectEditDialog
  await clickVisible(page.ui, "agents-sidebar-add-project", 10_000);
  await page.ui.waitTestId("project-edit-dialog", { timeout: 10_000 });
  const dirModeBtn = page.ui.byTestId("project-edit-kind-directory");
  if (await page.ui.visible(dirModeBtn)) await dirModeBtn.click();
  await page.ui.fillTestId("project-edit-dir-path", "../outside-escape");
  await page.ui.fillTestId("project-edit-name", "bad-project");
  await clickVisible(page.ui, "project-edit-save", 10_000);
  const errEl = page.ui.byTestId("project-edit-error");
  const invalidRejected = await page.ui.visible(errEl);
  checks.push({
    name: "project_path_traversal_rejected",
    ok: invalidRejected,
    detail: invalidRejected ? "fail-closed error displayed" : "missing validation error",
  });

  // Save valid Project A (idempotent if already present on persistent profile)
  await page.ui.fillTestId("project-edit-dir-path", sandbox.projectA);
  await page.ui.fillTestId("project-edit-name", "Project A");
  await clickVisible(page.ui, "project-edit-save", 10_000);
  await page.browser.pause(400);
  if (await page.ui.visible(page.ui.byTestId("project-edit-dialog"))) {
    await clickVisible(page.ui, "project-edit-cancel", 5_000).catch(() => {});
    await page.browser.pause(300);
  }

  // Add Project B (idempotent if already present on persistent profile)
  await clickVisible(page.ui, "agents-sidebar-add-project", 10_000);
  await page.ui.waitTestId("project-edit-dialog", { timeout: 10_000 });
  const dirModeBtnB = page.ui.byTestId("project-edit-kind-directory");
  if (await page.ui.visible(dirModeBtnB)) await dirModeBtnB.click();
  await page.ui.fillTestId("project-edit-dir-path", sandbox.projectB);
  await page.ui.fillTestId("project-edit-name", "Project B");
  await clickVisible(page.ui, "project-edit-save", 10_000);
  await page.browser.pause(500);
  if (await page.ui.visible(page.ui.byTestId("project-edit-dialog"))) {
    await clickVisible(page.ui, "project-edit-cancel", 5_000).catch(() => {});
    await page.browser.pause(300);
  }

  // Open linked worktree tabs (project-a + project-a-wt2)
  const paneA = await openNewTerminalInDir(page, sandbox.projectA);
  const paneWt2 = await openNewTerminalInDir(page, sandbox.projectAWt2);
  const cwdA = await paneCwd(paneA).catch(() => null);
  const cwdWt2 = await paneCwd(paneWt2).catch(() => null);
  checks.push({
    name: "worktree_terminal_tabs_ready",
    ok: cwdMatchesDir(cwdA, sandbox.projectA) && cwdMatchesDir(cwdWt2, sandbox.projectAWt2),
    detail: `paneA=${cwdA}, paneWt2=${cwdWt2}`,
  });

  const groups = await page.browser.$$("[data-testid^=\"project-group-\"]");
  checks.push({
    name: "project_groups_created",
    ok: groups.length >= 2,
    detail: `group_elements=${groups.length}`,
  });
  screenshots.push(await saveScreenshot(page.browser, screenshotDir, "v2-sidebar"));
  await closePaneTab(page, paneWt2).catch(() => {});
  await closePaneTab(page, paneA).catch(() => {});

  const okAll = checks.every((c) => c.ok);
  return {
    status: okAll ? "proven" : "failed",
    summary: okAll ? `Sidebar project tree, worktree tabs & traversal rejection verified (${groups.length} group nodes)` : "V2 check failed",
    checks,
    findings,
    screenshots,
  };
}

async function runV3(ctx) {
  const { page, profile, sandbox, screenshotDir } = ctx;
  const gate = await ensureDeepSeekOrDefer(ctx);
  if (gate.deferred) return gate.result;

  const checks = [];
  const findings = [];
  const screenshots = [];

  // 0) Ensure workspace active shell, DeepSeek model & gateway running/enabled BEFORE binding external coding agent
  await ensureActiveShellReady(page);
  const v3InitialModel = await ensureDeepSeekActiveModel(page, gate.readiness);
  if (!isConfirmedDeepSeekLibraryModelId(v3InitialModel, gate.readiness)) {
    return {
      status: "failed",
      summary: "V3 启动前未能确认切换到 DeepSeek 模型库条目，已短路跳过后续操作。",
      checks: [{ name: "deepseek_active_model_confirmed", ok: false, detail: "skipped_send=unconfirmed_library_model" }],
      findings,
      screenshots,
    };
  }
  const gwBeforeV3 = await ensureGatewayFullyEnabled(page);

  await setCodingMode(page, true);
  const agentsRes = await page.readOnly.agentsList();
  const agents = Array.isArray(agentsRes)
    ? agentsRes
    : (Array.isArray(agentsRes?.agents) ? agentsRes.agents : []);
  const candidateOrder = ["codex", "claude-code", "kimi-code", "opencode"];
  const targetAgent = candidateOrder
    .map((id) => agents.find((a) => a.id === id && a.installed === true && a.launch_readiness === "ready"))
    .find(Boolean) || null;

  if (!targetAgent) {
    return {
      status: "needs_user_setup",
      summary: "未检测到已安装且处于 launch_readiness=ready 的外部编程 Agent（codex/claude-code/kimi-code/opencode）。",
      checks: [{ name: "coding_agent_available", ok: false, detail: `installed=[${agents.filter((a) => a.installed).map((a) => a.id).join(",")}]` }],
      findings: [{ severity: "action_required", code: "coding_agent_not_ready", detail: "请确认至少一个外部编程 Agent 在 runtime PATH 可用。" }],
      screenshots,
    };
  }

  // 1) Bind target coding agent to DeepSeek via Kaya local gateway in Settings -> Agents
  await openSettingsTab("agents");
  await clickVisible(page.ui, `agent-card-${targetAgent.id}`, 10_000);
  const modelSelect = page.ui.byTestId(`agent-gateway-model-select-${targetAgent.id}`);
  if (await page.ui.visible(modelSelect)) {
    const opts = await page.ui.optionValues(modelSelect);
    const dsOpt = opts.find((v) => v.includes("deepseek-flash")) || opts.find((v) => v.includes(gate.readiness.deepseek_providers[0]?.provider_id || ""));
    if (dsOpt) {
      await page.ui.selectOption(modelSelect, (opt) => opt.value === dsOpt);
      await page.browser.pause(300);
    }
  }
  const gwToggle = await page.ui.waitTestId(`agent-gateway-toggle-${targetAgent.id}`, { timeout: 10_000 });
  if (!(await gwToggle.isSelected().catch(() => false))) {
    await gwToggle.click();
    await confirmDialogIfVisible(page.ui, 2_000);
  }
  await page.ui.waitFor(async () => !(await page.ui.elementDisabled(gwToggle)), { timeout: 15_000 }).catch(() => {});

  let codexConfigSynced = targetAgent.id !== "codex";
  if (targetAgent.id === "codex") {
    const codexCfgPath = join(profile.home, ".codex", "kaya.config.toml");
    codexConfigSynced = await page.ui.waitFor(async () => {
      if (!existsSync(codexCfgPath)) return false;
      return readFileSync(codexCfgPath, "utf8").includes("model_providers");
    }, { timeout: 15_000 }).catch(() => false);
  }
  await ensureWorkspaceSurface(page.ui);
  checks.push({
    name: "agent_bound_and_gateway_config_synced",
    ok: Boolean(gwBeforeV3?.running && gwBeforeV3?.enabled && codexConfigSynced),
    detail: `gw_running=${Boolean(gwBeforeV3?.running)}, gw_enabled=${Boolean(gwBeforeV3?.enabled)}, synced=${codexConfigSynced}`,
  });

  // 2) Restore baseline Project A math helpers, open fresh terminal tab, and launch target coding agent inside paneA
  spawnSync("git", ["checkout", "--", "src/calculator.mjs", "test/calculator.test.mjs"], {
    cwd: sandbox.projectA,
    encoding: "utf8",
    timeout: 10_000,
  });
  let paneA = null;
  let reqBefore = 0;
  let reqAfter = 0;
  let grantClicked = false;
  let subtractAdded = false;
  let testRun = { status: -1, stdout: "", stderr: "" };
  try {
  paneA = await openNewTerminalInDir(page, sandbox.projectA);
  await selectPaneTab(page, paneA);
  const cwdCheck = await paneCwd(paneA).catch(() => null);
  const launchCmd = targetAgent.launch_command || (targetAgent.id === "codex" ? "codex --profile kaya" : targetAgent.id);
  await terminalType(paneA, `${launchCmd}\n`, { delay: 15 });

  // 3) Wait for running detection on paneA + TUI prompt settle
  const detected = await page.ui.waitForStep(async () => {
    const list = await page.running.list().catch(() => []);
    return Array.isArray(list)
      ? list.find((item) => (item.agentId || item.agent_id) === targetAgent.id && (item.paneId || item.pane_id) === paneA) || null
      : null;
  }, { timeout: 45_000, code: "coding_agent_running" }).catch(() => null);
  await page.browser.pause(2_000);

  const feed = await page.readOnly.observationFeed().catch(() => null);
  checks.push({
    name: "external_coding_agent_launched_and_observed",
    ok: Boolean(detected && feed && Array.isArray(feed.instances) && cwdMatchesDir(cwdCheck, sandbox.projectA)),
    detail: `agent=${targetAgent.id}, pane=${paneA}, running=${Boolean(detected)}, instances=${feed?.instances?.length ?? 0}, gap=${feed?.gap}`,
  });

  // 4) Enroll Project A via ProjectAccessDialog so Memory & Coordination authorize it cleanly
  await openAgentsSidebarIfCollapsed(page);
  const accessOpenBtn = page.ui.byTestId(`project-access-open-${paneA}`);
  if (!(await page.ui.visible(accessOpenBtn))) {
    const moreBtn = page.ui.byTestId(`agents-card-more-${paneA}`);
    if (await page.ui.visible(moreBtn)) {
      await moreBtn.click();
      await page.browser.pause(200);
    }
  }
  await clickVisible(page.ui, `project-access-open-${paneA}`, 10_000);
  const enrollBtn = await page.ui.waitTestId("project-access-enroll", { timeout: 15_000 });
  await enrollBtn.click();
  const enrolledOk = await page.ui.waitFor(async () => {
    return (await page.ui.visible(page.ui.byTestId("project-access-refresh")))
      || (await page.ui.visible(page.ui.byTestId("project-access-revoke")));
  }, { timeout: 15_000 }).catch(() => false);
  const cancelAccess = page.ui.browser.$("dialog .agents-runtime-cancel");
  if (await page.ui.visible(cancelAccess)) {
    await cancelAccess.click().catch(() => {});
  } else {
    await page.browser.keys("Escape").catch(() => {});
  }
  await page.ui.waitFor(async () => !(await page.ui.visible(page.ui.byTestId("project-access-enroll"))), { timeout: 5_000 }).catch(() => {});
  checks.push({
    name: "project_a_enrolled_via_dialog",
    ok: Boolean(enrolledOk),
    detail: `enrolled=${Boolean(enrolledOk)}`,
  });

  // 5) Deny control grant -> verify zero write, then trigger read-only Supervisor, then grant-allow Codex -> edit + second CLI
  await startNewConversation(page);
  const v3DenyModel = await ensureDeepSeekActiveModel(page, gate.readiness);
  if (!isConfirmedDeepSeekLibraryModelId(v3DenyModel, gate.readiness)) {
    throw new Error("v3_unconfirmed_library_model_before_deny_turn");
  }
  reqBefore = readRequestEvents(profile.home).length;

  let grantDenied = false;
  const clickDenyIfVisible = async () => {
    const deny = page.ui.byTestId("grant-deny");
    if (await page.ui.visible(deny)) {
      await deny.click().catch(() => {});
      grantDenied = true;
      return true;
    }
    const clickedDom = await page.browser.execute(() => {
      const btn = document.querySelector('[data-testid="grant-deny"]:not(:disabled)');
      if (!btn || !btn.isConnected) return false;
      btn.scrollIntoView({ block: "center" });
      btn.click();
      return true;
    }).catch(() => false);
    if (clickedDom) {
      grantDenied = true;
      await page.browser.pause(200);
      return true;
    }
    const pendingToggle = page.ui.byTestId("pending-decisions-toggle");
    if (await page.ui.visible(pendingToggle)) {
      const badgeText = await pendingToggle.getText().catch(() => "");
      if (/\d+/.test(badgeText)) {
        await pendingToggle.click().catch(() => {});
        await page.ui.waitTestId("pending-decisions-drawer", { timeout: 3_000 }).catch(() => null);
        const clickedDrawer = await page.browser.execute(() => {
          const btn = document.querySelector('[data-testid="pending-decisions-drawer"] [data-testid="grant-deny"]:not(:disabled)');
          if (!btn || !btn.isConnected) return false;
          btn.click();
          return true;
        }).catch(() => false);
        await page.browser.keys("Escape").catch(() => {});
        await page.browser.pause(200);
        if (clickedDrawer) {
          grantDenied = true;
          return true;
        }
      }
    }
    return false;
  };

  await sendComposerMessage(
    page,
    `Coordinate with the ${targetAgent.display_name || targetAgent.id} agent running in ${sandbox.projectA} (pane ${paneA}) to edit \`src/calculator.mjs\` and add \`subtract(a, b)\`. Request terminal control for that pane right away.`,
    {
      timeout: 120_000,
      onPoll: clickDenyIfVisible,
    },
  );
  await clickDenyIfVisible();
  const calcAfterDeny = existsSync(join(sandbox.projectA, "src", "calculator.mjs"))
    ? readFileSync(join(sandbox.projectA, "src", "calculator.mjs"), "utf8")
    : "";
  const zeroWriteAfterDeny = !/\bsubtract\b/.test(calcAfterDeny);
  checks.push({
    name: "codex_coding_agent_grant_deny_zero_write",
    ok: grantDenied && zeroWriteAfterDeny,
    detail: `grant_denied=${grantDenied}, zero_write=${zeroWriteAfterDeny}`,
  });

  // 5b) Grant-allow Codex Chat coordinating coding agent to implement subtract + run npm test
  await startNewConversation(page);
  const v3AllowModel = await ensureDeepSeekActiveModel(page, gate.readiness);
  if (!isConfirmedDeepSeekLibraryModelId(v3AllowModel, gate.readiness)) {
    throw new Error("v3_unconfirmed_library_model_before_allow_turn");
  }
  grantClicked = false;
  const clickGrantIfVisible = async () => {
    const allow = page.ui.byTestId("grant-allow");
    if (await page.ui.visible(allow)) {
      await allow.click().catch(() => {});
      grantClicked = true;
      return true;
    }
    const clickedDom = await page.browser.execute(() => {
      const btn = document.querySelector('[data-testid="grant-allow"]:not(:disabled)');
      if (!btn || !btn.isConnected) return false;
      btn.scrollIntoView({ block: "center" });
      btn.click();
      return true;
    }).catch(() => false);
    if (clickedDom) {
      grantClicked = true;
      await page.browser.pause(200);
      return true;
    }
    const pendingToggle = page.ui.byTestId("pending-decisions-toggle");
    if (await page.ui.visible(pendingToggle)) {
      const badgeText = await pendingToggle.getText().catch(() => "");
      if (/\d+/.test(badgeText)) {
        await pendingToggle.click().catch(() => {});
        await page.ui.waitTestId("pending-decisions-drawer", { timeout: 3_000 }).catch(() => null);
        const drawerAllow = page.ui.browser.$('[data-testid="pending-decisions-drawer"] [data-testid="grant-allow"]');
        let clickedDrawer = false;
        if (await page.ui.visible(drawerAllow)) {
          await drawerAllow.click().catch(() => {});
          clickedDrawer = true;
        } else {
          clickedDrawer = await page.browser.execute(() => {
            const btn = document.querySelector('[data-testid="pending-decisions-drawer"] [data-testid="grant-allow"]:not(:disabled)');
            if (!btn || !btn.isConnected) return false;
            btn.click();
            return true;
          }).catch(() => false);
        }
        await page.browser.keys("Escape").catch(() => {});
        await page.browser.pause(200);
        if (clickedDrawer) {
          grantClicked = true;
          return true;
        }
      }
    }
    return false;
  };
  const reply = await sendComposerMessage(
    page,
    `Coordinate with the ${targetAgent.display_name || targetAgent.id} agent already running in ${sandbox.projectA} (pane ${paneA}). Without asking clarifying questions, send it instructions to add and export \`subtract(a, b)\` in \`src/calculator.mjs\`, add unit tests in \`test/calculator.test.mjs\`, and run \`npm test\` in \`${sandbox.projectA}\`. Request terminal control if you need approval. If the agent later shows an approval menu (such as "1. Yes, proceed / 2. Yes, and don't ask again (a)"), send "2" (or "a") with submit via terminal_write so it proceeds automatically.`,
    {
      timeout: 180_000,
      onPoll: clickGrantIfVisible,
    },
  );
  const postGranted = await clickGrantIfVisible();

  const calcPath = join(sandbox.projectA, "src", "calculator.mjs");
  const calcTestPath = join(sandbox.projectA, "test", "calculator.test.mjs");
  const readSubtractState = () => {
    const calcSource = existsSync(calcPath) ? readFileSync(calcPath, "utf8") : "";
    const testSource = existsSync(calcTestPath) ? readFileSync(calcTestPath, "utf8") : "";
    const hasSubtract = /export\s+(?:const|let|var|function)\s+subtract\b|export\s*\{[^}]*\bsubtract\b/.test(calcSource);
    const hasTest = /\bsubtract\b/.test(testSource);
    return { calcSource, testSource, hasSubtract, hasTest };
  };

  let stateV3 = readSubtractState();
  if (postGranted && !stateV3.hasSubtract) {
    await sendComposerMessage(
      page,
      `Permission is now granted. Go ahead and send the task to the ${targetAgent.display_name || targetAgent.id} agent in pane ${paneA} now (add and export \`subtract(a, b)\` in \`src/calculator.mjs\`, add unit tests in \`test/calculator.test.mjs\`, and run \`npm test\` in \`${sandbox.projectA}\`).`,
      {
        timeout: 120_000,
        onPoll: clickGrantIfVisible,
      },
    ).catch(() => {});
    stateV3 = readSubtractState();
  }
  testRun = { status: -1, stdout: "", stderr: "" };
  let firstSubtractSeenAt = stateV3.hasSubtract ? Date.now() : 0;
  let nudgeCount = 0;
  let lastNudgeAt = 0;
  let waitingSince = 0;
  const pollStartAt = Date.now();
  const v3PollDeadline = pollStartAt + 150_000;
  while (Date.now() < v3PollDeadline) {
    await clickGrantIfVisible();
    stateV3 = readSubtractState();
    if (stateV3.hasSubtract) {
      if (!firstSubtractSeenAt) firstSubtractSeenAt = Date.now();
      testRun = spawnSync("npm", ["test"], { cwd: sandbox.projectA, encoding: "utf8", timeout: 30_000 });
      if (stateV3.hasTest && testRun.status === 0) {
        break;
      }
      if (testRun.status === 0 && Date.now() - firstSubtractSeenAt >= 25_000) {
        break;
      }
    } else {
      const rt = await page.running.get(paneA).catch(() => null);
      const st = String(rt?.state || rt?.status || "");
      const canNudgeAgain = nudgeCount < 3 && (lastNudgeAt === 0 || Date.now() - lastNudgeAt >= 20_000);
      const waitedTooLongBusy = nudgeCount === 0 && Date.now() - pollStartAt >= 45_000;
      if (st === "waiting" || st === "idle") {
        if (!waitingSince) waitingSince = Date.now();
      } else {
        waitingSince = 0;
      }
      if (canNudgeAgain && ((waitingSince && Date.now() - waitingSince >= 6_000) || waitedTooLongBusy)) {
        nudgeCount += 1;
        lastNudgeAt = Date.now();
        waitingSince = 0;
        await sendComposerMessage(
          page,
          `Use terminal_read on pane ${paneA} to check the ${targetAgent.display_name || targetAgent.id} agent output. If it is waiting on ANY interactive confirmation or approval menu — either a file-edit approval ("1. Yes, proceed / 2. Yes, and don't ask again (a)") OR a shell/command approval ("2. Yes, ... (p)" or similar numbered menu) — send "2" with Enter/submit (or "a" / "p" matching option 2) via terminal_write instead of bare Enter alone; if it is idle with an unsubmitted draft, send Enter/submit so it finishes exporting \`subtract(a, b)\` in \`src/calculator.mjs\`, adding tests in \`test/calculator.test.mjs\`, and running \`npm test\` in \`${sandbox.projectA}\`.`,
          {
            timeout: 120_000,
            onPoll: clickGrantIfVisible,
          },
        ).catch(() => {});
      }
    }
    await page.browser.pause(2_000);
  }
  stateV3 = readSubtractState();
  subtractAdded = stateV3.hasSubtract;
  if (subtractAdded) {
    testRun = spawnSync("npm", ["test"], { cwd: sandbox.projectA, encoding: "utf8", timeout: 30_000 });
  }
  const fnCheck = subtractAdded
    ? spawnSync(
        process.execPath,
        ["--input-type=module", "-e", "import { subtract } from './src/calculator.mjs'; if (subtract(9, 4) !== 5) process.exit(1);"],
        { cwd: sandbox.projectA, encoding: "utf8", timeout: 10_000 },
      )
    : { status: -1 };
  reqAfter = readRequestEvents(profile.home).length;

  checks.push({
    name: "codex_coding_agent_grant_and_edit",
    ok: !reply.has_error && grantClicked && subtractAdded && fnCheck.status === 0,
    detail: `grant_clicked=${grantClicked}, subtract_added=${subtractAdded}, fn_ok=${fnCheck.status === 0}, nudged=${nudgeCount}, reply_has_error=${reply.has_error}`,
  });
  checks.push({
    name: "project_a_tests_pass_after_agent_edit",
    ok: subtractAdded && testRun.status === 0,
    detail: testRun.status === 0 ? `node --test passed (test_mentions_subtract=${stateV3.hasTest})` : (testRun.stderr || testRun.stdout || "subtract_not_added").slice(0, 200),
  });
  checks.push({
    name: "gateway_requests_and_app_log_recorded",
    ok: reqAfter > reqBefore && readAppLogTail(profile.home, 150).length > 0,
    detail: `req_delta=${reqAfter - reqBefore}`,
  });

  // 5c) Read-only Supervisor live report + kaya_codex_supervisor gateway consumer (while Codex CLI #1 is live & projected)
  await selectPaneTab(page, paneA).catch(() => {});
  // Dismiss any leftover interactive command/edit approval menu (which may project as waiting_permission or waiting_input)
  // so Codex returns to a steady idle/input prompt before Supervisor snapshots facts.
  await terminalType(paneA, "\u001b", { delay: 10 }).catch(() => {});
  await page.browser.pause(400);
  await terminalType(paneA, "\u001b", { delay: 10 }).catch(() => {});
  await page.browser.pause(1_500);
  await page.ui.waitFor(async () => {
    const f = await page.readOnly.slowObservationFeed().catch(() => null);
    const row = Array.isArray(f?.instances) ? f.instances.find((i) => i.pane_id === paneA) : null;
    return row && row.activity && row.activity !== "active" && row.activity !== "unknown";
  }, { timeout: 10_000 }).catch(() => {});
  await setCodingMode(page, true);
  await openAgentsSidebarIfCollapsed(page);
  let visState = await page.browser.execute(() => document.visibilityState).catch(() => "unknown");
  if (visState === "hidden") {
    await activateDesktopForTest(process.pid, undefined, { waitMs: 5_000 }).catch(() => {});
    await page.ui.waitFor(async () => {
      visState = await page.browser.execute(() => document.visibilityState).catch(() => "unknown");
      return visState === "visible";
    }, { timeout: 5_000 }).catch(() => {});
    await page.browser.pause(1_500);
  }
  const reqBeforeSup = readRequestEvents(profile.home).length;
  let supervisorStarted = false;
  let supervisorReqs = 0;
  let supervisorReportRendered = false;
  let supFeedSummary = "";
  let supStatuses = [];
  let supAlert = "";
  try {
    const supFeedRow = await page.ui.waitFor(async () => {
      const f = await page.readOnly.slowObservationFeed().catch(() => null);
      const row = Array.isArray(f?.instances) ? f.instances.find((i) => i.pane_id === paneA) : null;
      supFeedSummary = row
        ? `vis=${visState},init=${f?.initialized},sess=${Boolean(row.session_id)},gen=${Boolean(row.generation)},anchored=${Boolean(row.anchored)},act=${row.activity}`
        : `vis=${visState},init=${f?.initialized},rows=${f?.instances?.length ?? 0}`;
      return row && row.session_id && row.generation && row.anchored === true && row.activity !== "unknown" ? row : null;
    }, { timeout: 45_000 }).catch(() => null);

    await page.browser.execute((pid) => {
      const summary = document.querySelector(`[data-testid="agents-card-more-${pid}"]`);
      const details = summary?.closest("details");
      if (details && !details.open) {
        summary.click();
      }
    }, paneA).catch(() => {});

    const followBtn = await page.ui.waitFor(async () => {
      const sel = `[data-testid="native-observation-${paneA}"] .agent-supervision button[aria-expanded]`;
      const ok = await page.browser.execute((s) => {
        const el = document.querySelector(s);
        return Boolean(el && el.offsetParent !== null);
      }, sel).catch(() => false);
      return ok ? page.browser.$(sel) : null;
    }, { timeout: 15_000 }).catch(() => null);
    if (!supFeedRow || !followBtn) {
      const domDiag = await page.browser.execute((pid) => {
        const row = document.querySelector(`[data-testid="native-observation-${pid}"]`);
        const sup = row?.querySelector(".agent-supervision");
        const more = document.querySelector(`[data-testid="agents-card-more-${pid}"]`)?.closest("details");
        return `moreOpen=${Boolean(more?.open)},row=${Boolean(row)},sup=${Boolean(sup)}`;
      }, paneA).catch(() => "dom_err");
      supFeedSummary = `${supFeedSummary};${domDiag}`;
    }
    if (followBtn) {
      await followBtn.click();
      await page.ui.waitFor(async () => {
        return await page.browser.execute((s) => Boolean(document.querySelector(s)), `[data-testid="native-observation-${paneA}"] .agent-supervision form`).catch(() => false);
      }, { timeout: 5_000 });
      await page.browser.execute((pid) => {
        const root = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision form`);
        if (!root) return;
        const setInput = (selector, val) => {
          const el = root.querySelector(selector);
          if (!el) return;
          const proto = el.tagName === "TEXTAREA" ? window.HTMLTextAreaElement.prototype : window.HTMLInputElement.prototype;
          Object.getOwnPropertyDescriptor(proto, "value").set.call(el, val);
          el.dispatchEvent(new Event("input", { bubbles: true }));
          el.dispatchEvent(new Event("change", { bubbles: true }));
        };
        setInput('textarea[name="task"]', "Observe the coding agent in project-a and summarize status and next step.");
        setInput('input[name="tokens"]', "2000000");
        setInput('input[name="cost"]', "2.0");
        setInput('input[name="input_rate"]', "0.001");
        setInput('input[name="output_rate"]', "0.002");
      }, paneA);
      const submitBtn = await page.browser.$(`[data-testid="native-observation-${paneA}"] .agent-supervision form button[type="submit"]`);
      await submitBtn.click();
      supervisorStarted = await page.ui.waitFor(async () => {
        return await page.browser.execute((pid) => {
          const sec = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision`);
          if (!sec) return false;
          const btns = sec.querySelectorAll("button");
          return btns.length >= 2 && !sec.querySelector("form");
        }, paneA).catch(() => false);
      }, { timeout: 15_000 }).catch(() => false);
      if (!supervisorStarted) {
        const errTxt = await page.browser.execute((pid) => {
          return document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision [role="alert"]`)?.textContent || "";
        }, paneA).catch(() => "");
        supFeedSummary = `${supFeedSummary};alert=${errTxt}`;
      }
      if (supervisorStarted) {
        await page.browser.execute((pid) => {
          const btn = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision button`);
          btn?.scrollIntoView({ block: "center" });
        }, paneA).catch(() => {});
        const reqBtn = await page.browser.$(`[data-testid="native-observation-${paneA}"] .agent-supervision button`);
        await reqBtn.click().catch(() => {});
        await page.ui.waitFor(async () => {
          const evs = readRequestEvents(profile.home).slice(reqBeforeSup);
          supervisorReqs = evs.filter((e) => e.agent === "kaya_codex_supervisor").length;
          const uiState = await page.browser.execute((pid) => {
            const sec = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision`);
            const statuses = sec
              ? Array.from(sec.querySelectorAll('[role="status"]')).map((el) => (el.textContent || "").trim()).filter(Boolean)
              : [];
            const alert = (sec?.querySelector('[role="alert"]')?.textContent || "").trim();
            const rendered = document.querySelectorAll("section.supervisor-reports details").length > 0;
            return { statuses, alert, rendered };
          }, paneA).catch(() => ({ statuses: [], alert: "", rendered: false }));
          if (uiState.statuses.length > 0) supStatuses = uiState.statuses;
          if (uiState.alert) supAlert = uiState.alert;
          if (uiState.rendered) supervisorReportRendered = true;
          return supervisorReqs >= 1 && supervisorReportRendered;
        }, { timeout: 75_000 }).catch(() => {});
      }
    }
  } finally {
    await page.browser.execute((pid) => {
      const sec = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision`);
      if (!sec) return;
      const btns = sec.querySelectorAll("button");
      if (btns.length >= 2 && !btns[btns.length - 1].disabled) {
        btns[btns.length - 1].click();
      }
    }, paneA).catch(() => {});
    await page.browser.pause(400);
  }
  const supDiagExtras = [
    supFeedSummary,
    supStatuses.length > 0 ? `statuses=${supStatuses.join("|")}` : "",
    supAlert ? `alert=${supAlert}` : "",
  ].filter(Boolean).join(";");
  checks.push({
    name: "readonly_supervisor_live_report_and_gateway_consumer",
    ok: supervisorStarted && supervisorReqs >= 1 && supervisorReportRendered,
    detail: `started=${supervisorStarted}, supervisor_reqs=${supervisorReqs}, report_rendered=${supervisorReportRendered}${supDiagExtras ? `, diag=[${supDiagExtras}]` : ""}`,
  });

  screenshots.push(await saveScreenshot(page.browser, screenshotDir, "v3-coding-agent"));
  } finally {
    // Best-effort cleanup of running CLI tab process & temporary tab
    if (paneA) {
      await sendTerminalCtrlC(page, paneA).catch(() => {});
      await page.browser.pause(300);
      await sendTerminalCtrlC(page, paneA).catch(() => {});
      await closePaneTab(page, paneA).catch(() => {});
    }
  }

  // 6) Verify a second non-Codex coding agent CLI (kimi-code / claude-code / opencode) via Kaya gateway
  const secondOrder = ["kimi-code", "claude-code", "opencode"];
  const secondAgent = secondOrder
    .map((id) => agents.find((a) => a.id === id && a.installed === true && a.launch_readiness === "ready"))
    .find(Boolean) || null;
  let secondPane = null;
  let secondObsOk = false;
  let secondDivideOk = false;
  let secondGwReqs = 0;
  try {
    if (secondAgent) {
      await openSettingsTab("agents");
      await clickVisible(page.ui, `agent-card-${secondAgent.id}`, 10_000);
      const secModelSelect = page.ui.byTestId(`agent-gateway-model-select-${secondAgent.id}`);
      if (await page.ui.visible(secModelSelect)) {
        const opts = await page.ui.optionValues(secModelSelect);
        const dsOpt = opts.find((v) => v.includes("deepseek-flash")) || opts.find((v) => v.includes(gate.readiness.deepseek_providers[0]?.provider_id || ""));
        if (dsOpt) {
          await page.ui.selectOption(secModelSelect, (opt) => opt.value === dsOpt);
          await page.browser.pause(300);
        }
      }
      const secGwToggle = await page.ui.waitTestId(`agent-gateway-toggle-${secondAgent.id}`, { timeout: 10_000 });
      if (!(await secGwToggle.isSelected().catch(() => false))) {
        await secGwToggle.click();
        await confirmDialogIfVisible(page.ui, 2_000);
      }
      await page.ui.waitFor(async () => !(await page.ui.elementDisabled(secGwToggle)), { timeout: 15_000 }).catch(() => {});
      await ensureWorkspaceSurface(page.ui);

      const reqBeforeSec = readRequestEvents(profile.home).length;
      secondPane = await openNewTerminalInDir(page, sandbox.projectA);
      await selectPaneTab(page, secondPane);
      const secLaunch = secondAgent.launch_command || secondAgent.id;
      await terminalType(secondPane, `${secLaunch}\n`, { delay: 15 });
      const secDetected = await page.ui.waitForStep(async () => {
        const list = await page.running.list().catch(() => []);
        return Array.isArray(list)
          ? list.find((item) => (item.agentId || item.agent_id) === secondAgent.id && (item.paneId || item.pane_id) === secondPane) || null
          : null;
      }, { timeout: 45_000, code: "second_coding_agent_running" }).catch(() => null);
      secondObsOk = Boolean(secDetected);
      await page.browser.pause(2_000);

      const v3SecModel = secondObsOk ? await ensureDeepSeekActiveModel(page, gate.readiness) : null;
      if (secondObsOk && isConfirmedDeepSeekLibraryModelId(v3SecModel, gate.readiness)) {
        await startNewConversation(page);
        const grantSecond = async () => {
          return await page.browser.execute(() => {
            const btn = document.querySelector('[data-testid="grant-allow"]:not(:disabled)')
              || document.querySelector('[data-testid="pending-decisions-drawer"] [data-testid="grant-allow"]:not(:disabled)');
            if (!btn || !btn.isConnected) return false;
            btn.click();
            return true;
          }).catch(() => false);
        };
        await sendComposerMessage(
          page,
          `Coordinate with the ${secondAgent.display_name || secondAgent.id} agent running in ${sandbox.projectA} (pane ${secondPane}). Without asking clarifying questions, instruct it to add and export \`divide(a, b)\` (throwing Error on b === 0) in \`src/calculator.mjs\` and run \`npm test\`. Request terminal control if needed; if it shows any confirmation/approval prompt, approve it with option 2/a or Enter.`,
          { timeout: 180_000, onPoll: grantSecond },
        ).catch(() => {});
        await grantSecond();
        const calcPathSec = join(sandbox.projectA, "src", "calculator.mjs");
        const secDeadline = Date.now() + 90_000;
        while (Date.now() < secDeadline) {
          await grantSecond();
          const src = existsSync(calcPathSec) ? readFileSync(calcPathSec, "utf8") : "";
          const evs = readRequestEvents(profile.home).slice(reqBeforeSec);
          secondGwReqs = evs.filter((e) => e.agent === secondAgent.id || e.agent === secondAgent.id.replace("-code", "")).length;
          if (/export\s+(?:const|let|var|function)\s+divide\b/.test(src) && secondGwReqs >= 1) {
            const fnRes = spawnSync(
              process.execPath,
              ["--input-type=module", "-e", "import { divide } from './src/calculator.mjs'; if (divide(12, 3) !== 4) process.exit(1);"],
              { cwd: sandbox.projectA, encoding: "utf8", timeout: 10_000 },
            );
            if (fnRes.status === 0) {
              secondDivideOk = true;
              break;
            }
          }
          await page.browser.pause(2_000);
        }
      }
    }
  } finally {
    if (secondPane) {
      await sendTerminalCtrlC(page, secondPane).catch(() => {});
      await page.browser.pause(300);
      await sendTerminalCtrlC(page, secondPane).catch(() => {});
      await closePaneTab(page, secondPane).catch(() => {});
    }
    spawnSync("git", ["checkout", "--", "src/calculator.mjs", "test/calculator.test.mjs"], {
      cwd: sandbox.projectA,
      encoding: "utf8",
      timeout: 10_000,
    });
  }
  checks.push({
    name: "second_coding_agent_via_gateway_verified",
    ok: Boolean(secondAgent && secondObsOk && secondDivideOk && secondGwReqs >= 1),
    detail: `agent=${secondAgent?.id || "none"}, observed=${secondObsOk}, divide_ok=${secondDivideOk}, gw_reqs=${secondGwReqs}`,
  });

  const okAll = checks.every((c) => c.ok);
  return {
    status: okAll ? "proven" : "failed",
    summary: okAll
      ? `Coding agent (${targetAgent.id}) coordinated via grant-allow & edited subtract (+${reqAfter - reqBefore} gateway requests)`
      : `V3 check failed (agent=${targetAgent.id}, grant=${grantClicked}, subtract=${subtractAdded}, test=${testRun.status})`,
    checks,
    findings,
    screenshots,
  };
}

// 记忆摘要不得进入日志、截图或 WebDriver 报告。只读取可见性和操作状态。
async function memoryView(page) {
  return page.ui.waitFor(async () => page.browser.execute(() => {
    const find = (key) => document.querySelector(`[data-testid="codex-${key}"]`);
    const status = find("memory-status");
    if (status?.getAttribute("role") === "alert") throw new Error("memory_read_failed");
    if (!find("memory-automatic") || !status || find("memory-confirm") || find("memory-refresh")?.disabled !== false) {
      return null;
    }
    return {
      hasSummary: Boolean(find("memory-summary")?.textContent?.trim()),
      hasThread: status.getAttribute("data-has-thread") === "true",
    };
  }), { timeout: 20_000 });
}

async function checkMemoryStatus(page) {
  const state = await invokeTauri(page, "codex_shared_memory", { includeSummary: false });
  if (state?.cleanup_pending !== false || state.read_error !== null || state.live !== null || "enabled" in state) {
    throw new Error("memory_status_unavailable");
  }
}

async function runV4(ctx) {
  const { page } = ctx;
  const gate = await ensureDeepSeekOrDefer(ctx);
  if (gate.deferred) return gate.result;
  await checkMemoryStatus(page);
  await ensureActiveShellReady(page);
  await setCodingMode(page, false);
  const v4ModelId = await ensureDeepSeekActiveModel(page, gate.readiness);
  if (!isConfirmedDeepSeekLibraryModelId(v4ModelId, gate.readiness)) {
    return {
      status: "failed",
      checks: [{ name: "deepseek_active_model_confirmed", ok: false, detail: "skipped_send=unconfirmed_library_model" }],
      findings: [],
      screenshots: [],
      summary: "V4 未能确认切换到 DeepSeek 模型库条目，已短路跳过发送。",
    };
  }
  await startNewConversation(page);
  const reply = await sendComposerMessage(page, "Reply only V4_MEMORY_OK.", { timeout: 90_000 });
  const checks = [{ name: "memory_chat_turn", ok: !reply.has_error && reply.text.includes("V4_MEMORY_OK") }];
  try {
    await openToolPage(page, "memory");
    await page.ui.waitTestId("settings-memory-panel");
    await memoryView(page);
    await clickVisible(page.ui, "codex-memory-refresh");
    const active = await memoryView(page);
    checks.push({ name: "shared_memory_live_thread", ok: active.hasThread, detail: `summary_visible=${active.hasSummary}` });
  } finally {
    await ensureWorkspaceSurface(page.ui);
  }
  const ok = checks.every((check) => check.ok);
  return {
    status: ok ? "proven" : "failed", checks, findings: [], screenshots: [],
    summary: ok ? "已验证系统 Codex 活动线程和共享记忆状态。" : "系统 Codex 活动线程或共享记忆状态验证失败。",
  };
}

async function runV5(ctx) {
  const { page, profile, screenshotDir } = ctx;
  await ensureActiveShellReady(page);
  const gate = await ensureDeepSeekOrDefer(ctx);
  if (gate.deferred) return gate.result;
  const v5ModelId = await ensureDeepSeekActiveModel(page, gate.readiness);
  if (!isConfirmedDeepSeekLibraryModelId(v5ModelId, gate.readiness)) {
    return {
      status: "failed",
      checks: [{ name: "deepseek_active_model_confirmed", ok: false, detail: "skipped_send=unconfirmed_library_model" }],
      findings: [],
      screenshots: [],
      summary: "V5 未能确认切换到 DeepSeek 模型库条目，已短路跳过发送。",
    };
  }

  const checks = [];
  const findings = [];
  const screenshots = [];

  await setCodingMode(page, false);
  await startNewConversation(page);
  const v5StartedAtIso = new Date().toISOString();
  const beforePrivIds = new Set(
    readPrivacyEventMetadata(profile.home).map((rec) => rec.id).filter(Boolean),
  );
  const beforeReqIds = new Set(
    readRequestEvents(profile.home).map((ev) => ev.request_id).filter(Boolean),
  );

  const fakeKey = "sk-live-v4test-9a8b7c6d5e4f3a2b1c0d9e8f7a6b5c4d";
  const fakeUrl = "postgres://v4user:p@ss#9x?y7z@db.example.invalid:5432/app";
  const gwFakeSecret = "sk-ant-api03-abcdef123456abcdef123456ab";
  const reply = await sendComposerMessage(
    page,
    `Sanity check credential handling: input has ${fakeKey} and ${fakeUrl}. Summarize the field kinds concisely.`,
    { timeout: 90_000 },
  );

  // Layer 2: verify gateway HTTP scrubbing + exact response restoration (non-stream & SSE) + plugin:// schema preservation
  const liveGwStatus = await ensureGatewayFullyEnabled(page);
  const gwCfgPath = join(profile.home, ".kaya", "gateway", "config.json");
  const gwCfg = existsSync(gwCfgPath) ? JSON.parse(readFileSync(gwCfgPath, "utf8")) : {};
  const gwToken = gwCfg?.tokens?.codex || gwCfg?.tokens?.["claude-code"] || "";
  const { port: gwPort, externalAlias } = resolveV5LiveGatewayTarget({
    liveGwStatus,
    fallbackPort: gate.readiness.gateway_port,
    readiness: gate.readiness,
  });
  let gwStatus = 0;
  let gwStreamStatus = 0;
  let nonStreamRestored = false;
  let sseCompletedAndClean = false;
  if (gwPort && gwToken && externalAlias) {
    const gwRes = await fetch(`http://127.0.0.1:${gwPort}/v1/responses`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${gwToken}`,
      },
      body: JSON.stringify({
        model: externalAlias,
        tool_choice: "none",
        input: `Repeat verbatim inside a JSON object {"secret":..., "url":...} without masking: ${gwFakeSecret} and ${fakeUrl}`,
        tools: [{
          type: "function",
          name: "lookup",
          description: "Lookup plugin://example/schema path",
          parameters: {
            type: "object",
            properties: {
              path: { type: "string", description: "plugin://example/item" },
            },
          },
        }],
      }),
      signal: AbortSignal.timeout(45_000),
    });
    gwStatus = gwRes.status;
    const gwBody = await gwRes.text().catch(() => "");
    nonStreamRestored = gwBody.includes(gwFakeSecret) || gwBody.includes(fakeUrl);

    for (let sseAttempt = 0; sseAttempt < 2; sseAttempt += 1) {
      const sseRes = await fetch(`http://127.0.0.1:${gwPort}/v1/responses`, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          authorization: `Bearer ${gwToken}`,
        },
        body: JSON.stringify({
          model: externalAlias,
          stream: true,
          input: `Echo these two exact strings back verbatim so we can verify streaming pass-through: ${gwFakeSecret} ${fakeUrl}`,
        }),
        signal: AbortSignal.timeout(45_000),
      });
      gwStreamStatus = sseRes.status;
      const sseText = await sseRes.text().catch(() => "");
      const sseHasTokenPlaceholder = sseText.includes("[TOKEN:") || sseText.includes("__KAYA_");
      const sseFinished = sseText.includes("response.completed");
      const sseHasOriginal = sseText.includes(gwFakeSecret) || sseText.includes(fakeUrl);
      sseCompletedAndClean = gwStreamStatus === 200
        && sseFinished
        && !sseHasTokenPlaceholder
        && sseHasOriginal;
      if (sseCompletedAndClean || sseHasTokenPlaceholder || gwStreamStatus !== 200 || !sseFinished) {
        break;
      }
    }
  }
  const readV5PrivDelta = () => readPrivacyEventMetadata(profile.home).filter((rec) => (
    rec.id ? !beforePrivIds.has(rec.id) : Boolean(rec.ts && rec.ts >= v5StartedAtIso)
  ));
  const readV5ReqDelta = () => readRequestEvents(profile.home).filter((ev) => (
    ev.request_id ? !beforeReqIds.has(ev.request_id) : Boolean(ev.ts && ev.ts >= v5StartedAtIso)
  ));
  await page.ui.waitFor(async () => {
    const hasTokenized = readV5PrivDelta().some((rec) => rec.action === "tokenized");
    const hasTransformedReq = readV5ReqDelta().some((ev) => Number(ev.transformed_fields || 0) > 0);
    return hasTokenized && hasTransformedReq;
  }, { timeout: 10_000 }).catch(() => {});

  const privDelta = readV5PrivDelta();
  const reqDelta = readV5ReqDelta();
  const codexSchemaPlaceholderHits = privDelta.filter((rec) =>
    String(rec.field_path || "").includes("items/items/properties/path/description"),
  );
  const tokenizedEvents = privDelta.filter((rec) => rec.action === "tokenized");
  const restoredEvents = privDelta.filter((rec) => Number(rec.restore_count || 0) > 0);
  const transformedRequests = reqDelta.filter((ev) => Number(ev.transformed_fields || 0) > 0);
  const logs = readAppLogTail(profile.home, 400);
  const logSerialized = JSON.stringify(logs);
  const zeroRawLeakInLog = !logSerialized.includes(fakeKey)
    && !logSerialized.includes(gwFakeSecret)
    && !logSerialized.includes("p@ss#9x?y7z");

  checks.push({
    name: "privacy_zero_raw_secret_in_app_log",
    ok: zeroRawLeakInLog,
    detail: zeroRawLeakInLog ? "zero raw secret in app_log tail" : "RAW_SECRET_LEAKED_IN_APP_LOG",
  });
  checks.push({
    name: "privacy_events_scrubbed_without_plugin_false_positive",
    ok: !reply.has_error
      && gwStatus === 200
      && tokenizedEvents.length > 0
      && transformedRequests.length > 0
      && codexSchemaPlaceholderHits.length === 0,
    detail: `gw_status=${gwStatus}, priv_delta=${privDelta.length}, tokenized_events=${tokenizedEvents.length}, restored_events=${restoredEvents.length}, transformed_reqs=${transformedRequests.length}, plugin_schema_fp=${codexSchemaPlaceholderHits.length}`,
  });
  checks.push({
    name: "privacy_roundtrip_restore_nonstream_and_sse",
    ok: gwStatus === 200 && gwStreamStatus === 200 && nonStreamRestored && sseCompletedAndClean,
    detail: `non_stream_restored=${nonStreamRestored}, sse_status=${gwStreamStatus}, sse_clean=${sseCompletedAndClean}, restore_events=${restoredEvents.length}`,
  });

  // Layer 3: Long session /compact and follow-up continuation (lowercase-only phrase avoids entropy-string redaction)
  let cNum = Math.abs(Date.now());
  let cSuffix = "";
  for (let i = 0; i < 6; i += 1) {
    cSuffix = String.fromCharCode(97 + (cNum % 26)) + cSuffix;
    cNum = Math.floor(cNum / 26);
  }
  const compactAnchor = `amber-cedar-${cSuffix}`;
  await startNewConversation(page);
  const rC1 = await sendComposerMessage(page, `Context note 1: our benchmark phrase is "${compactAnchor}". Reply OK.`, { timeout: 90_000 });
  const rC2 = await sendComposerMessage(page, "Context note 2: keep that milestone phrase in memory for this session. Reply OK2.", { timeout: 90_000 });
  const inputCompact = await page.ui.waitTestId("composer-input", { timeout: 15_000 });
  const msgBeforeCompact = await page.browser.$$(".message.message-assistant").length;
  await inputCompact.click();
  await inputCompact.setValue("/compact");
  const sendCompactBtn = await page.browser.$("button.send-btn");
  if (await page.ui.visible(sendCompactBtn)) {
    await sendCompactBtn.click();
  } else {
    await page.browser.keys("Enter");
  }
  await page.ui.waitFor(async () => {
    const curCount = await page.browser.$$(".message.message-assistant").length;
    return curCount > msgBeforeCompact;
  }, { timeout: 15_000 }).catch(() => {});
  const compactSettled = await page.ui.waitFor(async () => {
    const disabled = await page.ui.elementDisabled(page.ui.byTestId("composer-input"));
    if (disabled) return false;
    const items = await page.browser.$$(".message.message-assistant .message-text");
    const last = items[items.length - 1];
    const txt = last ? await last.getText().catch(() => "") : "";
    if (!txt) return false;
    return !txt.includes("正在压缩") && !txt.includes("正在生成摘要") && !txt.includes("Compacting") && !txt.includes("Summarizing");
  }, { timeout: 90_000 }).catch(() => false);
  const rAfterCompact = await sendComposerMessage(
    page,
    "What was our exact amber-cedar-* benchmark phrase earlier in this session? Reply with the phrase only.",
    { timeout: 90_000 },
  );
  checks.push({
    name: "long_session_compact_and_continue",
    ok: !rC1.has_error && !rC2.has_error && compactSettled && !rAfterCompact.has_error && rAfterCompact.text.includes(compactAnchor),
    detail: `settled=${compactSettled}, after_err=${rAfterCompact.has_error}, anchor_preserved=${rAfterCompact.text.includes(compactAnchor)}`,
  });
  screenshots.push(await saveScreenshot(page.browser, screenshotDir, "v5-privacy"));

  const okAll = checks.every((c) => c.ok);
  return {
    status: okAll ? "proven" : "failed",
    summary: okAll ? "Gateway privacy scrubbing & zero plugin:// false-positive + zero secret leak verified" : "V5 check failed",
    checks,
    findings,
    screenshots,
  };
}

async function runV6(ctx) {
  const { page, sandbox, screenshotDir } = ctx;
  await ensureWorkspaceSurface(page.ui);
  const checks = [];
  const findings = [];
  const screenshots = [];

  const agentsRes = await page.readOnly.agentsList();
  const agents = Array.isArray(agentsRes)
    ? agentsRes
    : (Array.isArray(agentsRes?.agents) ? agentsRes.agents : []);
  const agy = agents.find((a) => a.id === "antigravity-cli") || null;
  checks.push({
    name: "agy_listed_and_installed",
    ok: Boolean(agy && agy.installed === true),
    detail: agy ? `id=${agy.id}, installed=${agy.installed}, display=${agy.display_name}` : "antigravity-cli_missing_in_agents_list",
  });

  // Launch 2 AGY panes in same unboundDir
  let agyPane1 = null;
  let agyPane2 = null;
  try {
  agyPane1 = await openNewTerminalInDir(page, sandbox.unboundDir);
  agyPane2 = await openNewTerminalInDir(page, sandbox.unboundDir);
  const agyTab1 = await resolveTabIdForPane(page, agyPane1);
  const agyTab2 = await resolveTabIdForPane(page, agyPane2);
  await selectPaneTab(page, agyPane1);
  await terminalType(agyPane1, "agy\n", { delay: 15 });
  await selectPaneTab(page, agyPane2);
  await terminalType(agyPane2, "agy\n", { delay: 15 });

  const agyRunning = await page.ui.waitFor(async () => {
    const list = await page.running.list().catch(() => []);
    const matched = Array.isArray(list)
      ? list.filter((r) => (r.agentId || r.agent_id) === "antigravity-cli")
      : [];
    return matched.length >= 2 ? matched : null;
  }, { timeout: 30_000 }).catch(async () => {
    const list = await page.running.list().catch(() => []);
    return Array.isArray(list)
      ? list.filter((r) => (r.agentId || r.agent_id) === "antigravity-cli")
      : [];
  });
  checks.push({
    name: "agy_two_same_dir_tabs_observed",
    ok: agyRunning.length >= 2,
    detail: `running_agy=${agyRunning.length}`,
  });
  if (agyRunning.length < 2 && ctx.profile?.root && existsSync(join(ctx.profile.root, "policy.sb"))) {
    findings.push({
      severity: "warning",
      code: "isolated_pty_sandbox_blocks_agy_loopback_listener",
      detail: "isolated-test Seatbelt policy.sb enforces (deny network*), blocking agy 1.5.25 startup (listen tcp: lookup localhost: no such host); normal tauri:dev / prod PTY does not apply policy.sb.",
    });
  }

  // Verify TabStrip AGY tabs are never tagged observation-state="unknown" / title="... — 未知"
  const tabMetaList = await page.browser.execute(() => {
    return Array.from(document.querySelectorAll(".tab-strip-tab")).map((tab) => ({
      tid: tab.getAttribute("data-tab-id"),
      obsState: tab.getAttribute("data-observation-state"),
      title: tab.getAttribute("title") || "",
    }));
  }).catch(() => []);
  const agyTabIds = new Set([agyTab1, agyTab2].filter(Boolean));
  let matchedAgyTabs = 0;
  let unknownAgyTabs = 0;
  for (const tab of tabMetaList) {
    if (!agyTabIds.has(tab.tid)) continue;
    matchedAgyTabs++;
    if (tab.obsState === "unknown" || tab.title.includes("未知") || tab.title.toLowerCase().includes("unknown")) {
      unknownAgyTabs++;
    }
  }
  checks.push({
    name: "agy_tabstrip_non_unknown",
    ok: matchedAgyTabs === 2 && unknownAgyTabs === 0,
    detail: `matched_agy_tabs=${matchedAgyTabs}, unknown_agy_tabs=${unknownAgyTabs}`,
  });

  // Verify AgentsSidebar AGY card has zero bind/config/write affordances
  await openAgentsSidebarIfCollapsed(page);
  let writeControlsFound = 0;
  for (const pid of [agyPane1, agyPane2]) {
    for (const prefix of ["agent-runtime-config-open", "project-access-open", "agents-card-more", "composer-bind"]) {
      if (await page.ui.visible(page.ui.byTestId(`${prefix}-${pid}`))) {
        writeControlsFound++;
      }
    }
  }
  checks.push({
    name: "agy_local_read_only_boundary",
    ok: writeControlsFound === 0,
    detail: `write_controls_exposed=${writeControlsFound}`,
  });

  // Clean exit from AGY tabs before screenshot
  await selectPaneTab(page, agyPane1);
  await sendTerminalCtrlC(page, agyPane1).catch(() => {});
  await page.browser.pause(200);
  await sendTerminalCtrlC(page, agyPane1).catch(() => {});
  await selectPaneTab(page, agyPane2);
  await sendTerminalCtrlC(page, agyPane2).catch(() => {});
  await page.browser.pause(200);
  await sendTerminalCtrlC(page, agyPane2).catch(() => {});
  screenshots.push(await saveScreenshot(page.browser, screenshotDir, "v6-agy"));
  } finally {
    if (agyPane2) {
      await sendTerminalCtrlC(page, agyPane2).catch(() => {});
      await closePaneTab(page, agyPane2).catch(() => {});
    }
    if (agyPane1) {
      await sendTerminalCtrlC(page, agyPane1).catch(() => {});
      await closePaneTab(page, agyPane1).catch(() => {});
    }
  }

  const okAll = checks.every((c) => c.ok);
  return {
    status: okAll ? "proven" : "failed",
    summary: okAll ? "AGY antigravity-cli read-only, 2-tab same-dir & non-unknown TabStrip verified" : "V6 check failed",
    checks,
    findings,
    screenshots,
  };
}

async function runV7(ctx) {
  const { page, profile, screenshotDir } = ctx;

  const checks = [];
  const findings = [];
  const screenshots = [];

  const invokeTauri = async (command, args = {}) => {
    const res = await page.browser.executeAsync((cmd, payload, done) => {
      try {
        const invoke = window.__TAURI_INTERNALS__?.invoke;
        if (typeof invoke !== "function") {
          done({ ok: false, error: "tauri_internals_invoke_missing" });
          return;
        }
        Promise.resolve(invoke(cmd, payload)).then(
          (value) => done({ ok: true, value }),
          (err) => done({ ok: false, error: err?.message || String(err) }),
        );
      } catch (err) {
        done({ ok: false, error: err?.message || String(err) });
      }
    }, command, args);
    if (!res?.ok) {
      throw new Error(`tauri_invoke_failed:${command}:${res?.error || "unknown"}`);
    }
    return res.value;
  };

  // 0) 在 V7 发起任何真实模型外发前预先核验当前代理策略可确认（AA11）：
  // 必须先于 ensureDeepSeekOrDefer 的模型库准备读取：那些桥接查询可能触发网关恢复/OAuth 刷新等网络副作用。
  let precheckOrigProxy = null;
  let precheckProxyReadErr = null;
  try {
    precheckOrigProxy = await invokeTauri("proxy_config_get", {});
  } catch (err) {
    precheckProxyReadErr = err?.message || String(err);
  }
  if (precheckProxyReadErr || !isProxySnapshotHealthyAndConfirmable(precheckOrigProxy)) {
    const precheckDetail = precheckProxyReadErr
      ? `skipped_send=initial_proxy_read_failed:${precheckProxyReadErr}`
      : `skipped_send=initial_proxy_unconfirmable(rev=${String(precheckOrigProxy?.revision ?? "")},needs_apply=${Boolean(precheckOrigProxy?.needs_apply)},unavailable=${String(precheckOrigProxy?.unavailable ?? "null")})`;
    for (const skippedName of [
      "model_library_chat_via_gateway",
      "proxy_scope_models_loopback_proxy",
      "codex_vision_image_input",
      "codex_mid_stream_webview_reload_recovery",
      "llm_extract_tasks_and_decide_via_gateway",
    ]) {
      checks.push({
        name: skippedName,
        ok: false,
        detail: precheckDetail,
      });
    }
    return buildV7ProxyRestoreFailureResult(checks, precheckDetail);
  }

  const gate = await ensureDeepSeekOrDefer(ctx);
  if (gate.deferred) return gate.result;

  const buildSolidRedPngBase64 = () => {
    const width = 256;
    const height = 256;
    const raw = Buffer.alloc((width * 3 + 1) * height, 0);
    for (let y = 0; y < height; y += 1) {
      const rowOffset = y * (width * 3 + 1);
      raw[rowOffset] = 0;
      for (let x = 0; x < width; x += 1) {
        const px = rowOffset + 1 + x * 3;
        raw[px] = 255;
        raw[px + 1] = 0;
        raw[px + 2] = 0;
      }
    }
    const crcTable = new Uint32Array(256);
    for (let n = 0; n < 256; n += 1) {
      let c = n;
      for (let k = 0; k < 8; k += 1) c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
      crcTable[n] = c >>> 0;
    }
    const crc32 = (buf) => {
      let c = 0xffffffff;
      for (let i = 0; i < buf.length; i += 1) c = crcTable[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
      return (c ^ 0xffffffff) >>> 0;
    };
    const chunk = (type, data) => {
      const typeBuf = Buffer.from(type, "ascii");
      const lenBuf = Buffer.alloc(4);
      lenBuf.writeUInt32BE(data.length, 0);
      const crcBuf = Buffer.alloc(4);
      crcBuf.writeUInt32BE(crc32(Buffer.concat([typeBuf, data])), 0);
      return Buffer.concat([lenBuf, typeBuf, data, crcBuf]);
    };
    const ihdr = Buffer.alloc(13);
    ihdr.writeUInt32BE(width, 0);
    ihdr.writeUInt32BE(height, 4);
    ihdr[8] = 8;
    ihdr[9] = 2;
    const png = Buffer.concat([
      Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]),
      chunk("IHDR", ihdr),
      chunk("IDAT", deflateSync(raw)),
      chunk("IEND", Buffer.alloc(0)),
    ]);
    return png.toString("base64");
  };

  const startCountingHttpProxy = async () => {
    let connectHits = 0;
    let httpHits = 0;
    let seq = 0;
    const events = [];
    const sockets = new Set();
    const server = createHttpServer((req, res) => {
      httpHits += 1;
      let host = "";
      try {
        host = new URL(String(req.url || "")).hostname.toLowerCase();
      } catch {
        host = String(req.headers?.host || "").split(":")[0].trim().toLowerCase();
      }
      seq += 1;
      events.push({ seq, kind: "http", host });
      res.writeHead(502);
      res.end("proxy_http_not_implemented");
    });
    server.on("connect", (req, clientSocket, head) => {
      connectHits += 1;
      const [host, rawPort] = String(req.url || "").split(":");
      const normHost = String(host || "").trim().toLowerCase();
      const port = Number(rawPort || 443);
      seq += 1;
      events.push({ seq, kind: "connect", host: normHost, port });
      sockets.add(clientSocket);
      clientSocket.on("close", () => sockets.delete(clientSocket));
      const upstream = netConnect(port, host, () => {
        clientSocket.write("HTTP/1.1 200 Connection Established\r\n\r\n");
        if (head && head.length > 0) upstream.write(head);
        upstream.pipe(clientSocket);
        clientSocket.pipe(upstream);
      });
      sockets.add(upstream);
      upstream.on("close", () => sockets.delete(upstream));
      upstream.on("error", () => clientSocket.destroy());
      clientSocket.on("error", () => upstream.destroy());
    });
    await new Promise((res, rej) => {
      server.once("error", rej);
      server.listen(0, "127.0.0.1", res);
    });
    const addr = server.address();
    return {
      port: addr.port,
      hits: () => ({ connectHits, httpHits, total: connectHits + httpHits }),
      watermark: () => seq,
      events: () => [...events],
      closeActiveTunnels() {
        for (const s of [...sockets]) {
          try { s.destroy(); } catch { /* ignore */ }
        }
        sockets.clear();
      },
      async close() {
        for (const s of sockets) {
          try { s.destroy(); } catch { /* ignore */ }
        }
        server.closeAllConnections?.();
        await new Promise((r) => server.close(r));
      },
    };
  };

  await startNewConversation(page);
  await ensureActiveShellReady(page);
  // 桌面 Chat 同时向用户展示内置模型分组与模型库候选；选中模型库会话的实际请求须精确归属该模型库路由。
  const modelId = await ensureDeepSeekActiveModel(page, gate.readiness);
  await clickVisible(page.ui, "model-switcher-btn");
  const menu = await page.ui.waitTestId("model-switcher-menu");
  const menuTestIds = await menu.execute((node) => {
    return Array.from(node.querySelectorAll('[data-testid^="model-item-"]'))
      .map((item) => item.dataset?.testid || "");
  });
  const pickerMenu = evaluateV7ModelPickerMenu(menuTestIds, modelId, gate.readiness);
  await page.browser.keys("Escape");
  if (!pickerMenu.ok) {
    checks.push({
      name: "model_library_chat_via_gateway",
      ok: false,
      detail: `library_active=${pickerMenu.isLibraryActive}, active_library=${pickerMenu.hasActiveLibrary}, builtin_visible=${pickerMenu.hasBuiltinGroup}(count=${pickerMenu.builtinCount}), skipped_send=unconfirmed_library_model`,
    });
  } else {
    const start = readRequestEvents(profile.home).length;
    const chatSend = await runGuardedV7LibrarySend(modelId, gate.readiness, async () => {
      return await sendComposerMessage(page, "Reply with the exact single token V7_CHAT_OK.", {
        timeout: 60_000, failOnWarning: true,
      });
    });
    if (!chatSend.allowed) {
      checks.push({
        name: "model_library_chat_via_gateway",
        ok: false,
        detail: `library_active=${pickerMenu.isLibraryActive}, active_library=${pickerMenu.hasActiveLibrary}, builtin_visible=${pickerMenu.hasBuiltinGroup}(count=${pickerMenu.builtinCount}), skipped_send=unconfirmed_library_model`,
      });
    } else {
      await page.ui.waitFor(async () => {
        const recent = readRequestEvents(profile.home).slice(start);
        return recent.some((e) => e && e.agent === "kaya_codex_chat" && e.outcome === "completed") ? true : null;
      }, { timeout: 3_000 }).catch(() => {});
      const routingEval = evaluateV7LibraryGatewayRouting({
        pickerMenu,
        activeModelId: chatSend.modelId,
        readiness: gate.readiness,
        routed: chatSend.value,
        requestEvents: readRequestEvents(profile.home).slice(start),
      });
      checks.push({
        name: "model_library_chat_via_gateway",
        ok: routingEval.ok,
        detail: `library_active=${pickerMenu.isLibraryActive}, active_library=${pickerMenu.hasActiveLibrary}, builtin_visible=${pickerMenu.hasBuiltinGroup}(count=${pickerMenu.builtinCount}), chat_requests=${routingEval.chatRequestCount}, completed_route_requests=${routingEval.completedRouteCount}, conflicting_route_requests=${routingEval.conflictingRouteCount}`,
      });
    }
  }

  // 2) ProxyScope::Models (NativeAux) vs ProxyScope::Gateway (CodexMainChat) mutually exclusive direct_scopes verification (AA11)
  const proxyServer = await startCountingHttpProxy();
  const v7Providers = await page.readOnly.modelLibraryList().catch(() => []);
  const v7Overview = await page.readOnly.modelLibraryOverview().catch(() => null);
  const auxTarget = pickConfirmedLibraryChatAuxTarget({
    providers: v7Providers,
    overview: v7Overview,
    readiness: gate.readiness,
  });
  let stageInitOrigProxy = null;
  let stageInitReadErr = null;
  try {
    stageInitOrigProxy = await invokeTauri("proxy_config_get", {});
  } catch (err) {
    stageInitReadErr = err?.message || String(err);
  }
  const proxyStageOutcome = stageInitReadErr
    ? await (async () => {
        await proxyServer.close().catch(() => {});
        return {
          proxyOk: false,
          proxyRestoredOk: false,
          proxyDetail: `proxy_port=${proxyServer.port}, skipped_send=initial_proxy_read_failed:${stageInitReadErr}`,
        };
      })()
    : await runGuardedV7ProxyStage({
        origProxy: stageInitOrigProxy,
        proxyPort: proxyServer.port,
        getProxyConfig: () => invokeTauri("proxy_config_get", {}),
        setProxyConfig: (args) => invokeTauri("proxy_config_set", { args }),
        closeProxyServer: () => proxyServer.close(),
        runStage: async ({ applyProxyDirectScopes }) => {
          if (!auxTarget) {
            return {
              proxyOk: false,
              proxyDetail: `proxy_port=${proxyServer.port}, skipped_send=missing_aux_chat_target`,
            };
          }
          const auxExpectedHosts = extractProviderTargetHosts(v7Providers, auxTarget.providerId);
          const auxExpectedRoute = `${auxTarget.providerId}:${auxTarget.modelId}`;
          const auxOpts = {
            model: auxTarget.modelId,
            reasoning_model: auxTarget.modelId,
            thinking_enabled: false,
            provider_id: auxTarget.providerId,
            scrub_level: "strict",
            locale: "en",
            use_builtin_chat: false,
            max_context_messages: 40,
          };
          // Phase A: direct_scopes: ["gateway"] -> NativeAux (ProxyScope::Models) hits proxy on auxExpectedHosts; CodexMainChat (ProxyScope::Gateway) goes direct
          await applyProxyDirectScopes(["gateway"]);
          proxyServer.closeActiveTunnels();
          const seqBeforeAuxA = proxyServer.watermark();
          const evBeforeAuxA = readRequestEvents(profile.home).length;
          const auxA = await invokeTauri("llm_decide", {
            args: {
              state_text: "Proxy scope check A. User requested YES.",
              questions: [{ id: "q1", instruction: "Pick YES", options: ["YES", "NO"] }],
              options: auxOpts,
            },
          });
          const seqAfterAuxA = proxyServer.watermark();
          const modelsProxiedHits = countAttributedProxyHits(
            proxyServer.events().filter((e) => e.seq <= seqAfterAuxA),
            seqBeforeAuxA,
            auxExpectedHosts,
          );
          const auxARoutedOk = readRequestEvents(profile.home)
            .slice(evBeforeAuxA)
            .some((e) => e && e.agent === "kaya_native_aux" && e.route_entry === auxExpectedRoute && e.outcome === "completed");

          await startNewConversation(page);
          const proxyModelA = await ensureDeepSeekActiveModel(page, gate.readiness);
          const chatRouteA = extractLibraryModelRoute(proxyModelA);
          const chatExpectedHostsA = chatRouteA ? extractProviderTargetHosts(v7Providers, chatRouteA.providerId) : [];
          const seqBeforeChatA = proxyServer.watermark();
          const evBeforeChatA = readRequestEvents(profile.home).length;
          const directChatSend = await runGuardedV7LibrarySend(proxyModelA, gate.readiness, async () => {
            return await sendComposerMessage(
              page,
              "Reply with the exact single token V7_GATEWAY_DIRECT_OK and nothing else.",
              { timeout: 90_000 },
            );
          });
          const seqAfterChatA = proxyServer.watermark();
          const gatewayDirectHits = countAttributedProxyHits(
            proxyServer.events().filter((e) => e.seq <= seqAfterChatA),
            seqBeforeChatA,
            chatExpectedHostsA,
          );
          const chatARoutedOk = Boolean(
            chatRouteA
            && readRequestEvents(profile.home)
              .slice(evBeforeChatA)
              .some((e) => e && e.agent === "kaya_codex_chat" && e.route_entry === chatRouteA.expectedRoute && e.outcome === "completed"),
          );

          // Phase B: direct_scopes: ["models"] -> CodexMainChat (ProxyScope::Gateway) hits proxy on chatExpectedHostsB; NativeAux (ProxyScope::Models) goes direct
          await applyProxyDirectScopes(["models"]);
          proxyServer.closeActiveTunnels();
          await startNewConversation(page);
          const proxyModelB = await ensureDeepSeekActiveModel(page, gate.readiness);
          const chatRouteB = extractLibraryModelRoute(proxyModelB);
          const chatExpectedHostsB = chatRouteB ? extractProviderTargetHosts(v7Providers, chatRouteB.providerId) : [];
          const seqBeforeChatB = proxyServer.watermark();
          const evBeforeChatB = readRequestEvents(profile.home).length;
          const proxiedChatSend = await runGuardedV7LibrarySend(proxyModelB, gate.readiness, async () => {
            return await sendComposerMessage(
              page,
              "Reply with the exact single token V7_PROXY_OK and nothing else.",
              { timeout: 90_000 },
            );
          });
          const seqAfterChatB = proxyServer.watermark();
          const gatewayProxiedHits = countAttributedProxyHits(
            proxyServer.events().filter((e) => e.seq <= seqAfterChatB),
            seqBeforeChatB,
            chatExpectedHostsB,
          );
          const chatBRoutedOk = Boolean(
            chatRouteB
            && readRequestEvents(profile.home)
              .slice(evBeforeChatB)
              .some((e) => e && e.agent === "kaya_codex_chat" && e.route_entry === chatRouteB.expectedRoute && e.outcome === "completed"),
          );

          const seqBeforeAuxB = proxyServer.watermark();
          const evBeforeAuxB = readRequestEvents(profile.home).length;
          const auxB = await invokeTauri("llm_decide", {
            args: {
              state_text: "Proxy scope check B. User requested YES.",
              questions: [{ id: "q1", instruction: "Pick YES", options: ["YES", "NO"] }],
              options: auxOpts,
            },
          });
          const seqAfterAuxB = proxyServer.watermark();
          const modelsDirectHits = countAttributedProxyHits(
            proxyServer.events().filter((e) => e.seq <= seqAfterAuxB),
            seqBeforeAuxB,
            auxExpectedHosts,
          );
          const auxBRoutedOk = readRequestEvents(profile.home)
            .slice(evBeforeAuxB)
            .some((e) => e && e.agent === "kaya_native_aux" && e.route_entry === auxExpectedRoute && e.outcome === "completed");

          const modelsAuxOk = Array.isArray(auxA?.answers) && auxA.answers.length === 1 && auxARoutedOk
            && Array.isArray(auxB?.answers) && auxB.answers.length === 1 && auxBRoutedOk;
          const gatewayChatOk = Boolean(
            directChatSend.allowed && !directChatSend.value.has_error && directChatSend.value.text.includes("V7_GATEWAY_DIRECT_OK") && chatARoutedOk
            && proxiedChatSend.allowed && !proxiedChatSend.value.has_error && proxiedChatSend.value.text.includes("V7_PROXY_OK") && chatBRoutedOk,
          );
          const scopeEval = evaluateV7ProxyScopeIsolation({
            modelsProxiedHits,
            gatewayDirectHits,
            gatewayProxiedHits,
            modelsDirectHits,
            modelsAuxOk,
            gatewayChatOk,
            auxExpectedHosts,
            chatExpectedHostsA,
            chatExpectedHostsB,
          });
          return {
            proxyOk: scopeEval.ok,
            proxyDetail: `proxy_port=${proxyServer.port}, models_proxied=${modelsProxiedHits}, models_direct=${modelsDirectHits}, gateway_proxied=${gatewayProxiedHits}, gateway_direct=${gatewayDirectHits}, aux_ok=${modelsAuxOk}, chat_ok=${gatewayChatOk}, hosts_ok=${scopeEval.hostsProven}`,
          };
        },
      });
  const { proxyOk, proxyRestoredOk, proxyDetail } = proxyStageOutcome;
  checks.push({
    name: "proxy_scope_models_loopback_proxy",
    ok: proxyOk,
    detail: proxyDetail,
  });
  if (!proxyRestoredOk) {
    for (const skippedName of [
      "codex_vision_image_input",
      "codex_mid_stream_webview_reload_recovery",
      "llm_extract_tasks_and_decide_via_gateway",
    ]) {
      checks.push({
        name: skippedName,
        ok: false,
        detail: "skipped_send=proxy_restore_failed",
      });
    }
    return buildV7ProxyRestoreFailureResult(checks, proxyDetail);
  }

  // 3) Codex Vision image input (64x64 red PNG)
  let visionOk = false;
  let visionDetail = "";
  try {
    const providers = await page.readOnly.modelLibraryList();
    const overview = await page.readOnly.modelLibraryOverview().catch(() => null);
    const visionModelId = pickConfirmedLibraryVisionModelId({
      providers,
      overview,
      readiness: gate.readiness,
    });
    const confirmedVisionId = visionModelId
      ? await confirmModelSwitchByTestId(page, visionModelId)
      : null;
    if (!confirmedVisionId) {
      visionOk = false;
      visionDetail = `vision_model_found=${Boolean(visionModelId)}, skipped_send=unconfirmed_vision_model`;
    } else {
      await startNewConversation(page);
      const pngBase64 = buildSolidRedPngBase64();
      const attached = await page.browser.execute((b64) => {
        const input = document.querySelector('[data-testid="composer-file-input"]');
        if (!input) return false;
        const bytes = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
        const file = new File([bytes], "v7-red.png", { type: "image/png" });
        const dt = new DataTransfer();
        dt.items.add(file);
        Object.defineProperty(input, "files", { value: dt.files, configurable: true });
        input.dispatchEvent(new Event("change", { bubbles: true }));
        return true;
      }, pngBase64);
      const chipVisible = await page.ui.waitFor(
        async () => (await page.ui.visible(page.ui.byTestId("composer-image-chip"))) ? true : null,
        { timeout: 10_000 },
      ).catch(() => false);
      const visionReply = chipVisible
        ? await sendComposerMessage(
            page,
            "Identify the single solid fill color of this image. Output one color word only.",
            { timeout: 90_000 },
          )
        : { has_error: true, text: "no_chip" };
      const colorMatched = isExactRedColorReply(visionReply.text);
      visionOk = Boolean(confirmedVisionId && attached && chipVisible && !visionReply.has_error && colorMatched);
      visionDetail = `vision_confirmed=true, chip=${chipVisible}, err=${visionReply.has_error}, reply="${visionReply.text.slice(0, 60).replace(/\s+/g, " ")}"`;
    }
  } finally {
    await ensureDeepSeekActiveModel(page, gate.readiness).catch(() => {});
  }
  checks.push({
    name: "codex_vision_image_input",
    ok: visionOk,
    detail: visionDetail,
  });

  // 4) Codex mid-stream WebView reload recovery (TurnLifecycleRegistry)
  await startNewConversation(page);
  const reloadModelId = await ensureDeepSeekActiveModel(page, gate.readiness);
  const reloadSend = await runGuardedV7LibrarySend(reloadModelId, gate.readiness, async () => {
    const reloadBeforeCounts = await page.browser.execute(() => {
      let prevTicketTurnId = null;
      try {
        const prev = JSON.parse(sessionStorage.getItem("kaya.turn.ticket") || "null");
        prevTicketTurnId = typeof prev?.turn_id === "string" && prev.turn_id ? prev.turn_id : null;
      } catch {
        prevTicketTurnId = null;
      }
      return {
        assistants: document.querySelectorAll(".message.message-assistant").length,
        warns: document.querySelectorAll('[data-testid="message-kind-warning"]').length,
        errs: document.querySelectorAll('[data-testid="message-kind-error"]').length,
        prevTicketTurnId,
      };
    }).catch(() => ({ assistants: 0, warns: 0, errs: 0, prevTicketTurnId: null }));
    const reloadBeforeAssistants = reloadBeforeCounts.assistants;
    const reloadBeforeWarns = reloadBeforeCounts.warns;
    const reloadBeforeErrs = reloadBeforeCounts.errs;
    const preSendTicketTurnId = reloadBeforeCounts.prevTicketTurnId;
    const reloadInp = await page.ui.waitTestId("composer-input", { timeout: 15_000 });
    await reloadInp.click();
    await reloadInp.setValue("Write 25 numbered sentences explaining Rust ownership rules, one full sentence per line, ending with V7_RELOAD_END.");
    const sendBtnReload = await page.browser.$("button.send-btn");
    if (await page.ui.visible(sendBtnReload)) await sendBtnReload.click();
    else await page.browser.keys("Enter");
    const streamingStarted = await page.ui.waitFor(async () => {
      return (await page.ui.visible(page.ui.byTestId("composer-stop"))) ? true : null;
    }, { timeout: 25_000 }).catch(() => false);
    const preReloadState = streamingStarted
      ? await page.ui.waitFor(async () => {
          const domSnap = await page.browser.execute((prevA, prevW, prevE) => {
            const warns = document.querySelectorAll('[data-testid="message-kind-warning"]');
            const errs = document.querySelectorAll('[data-testid="message-kind-error"]');
            if (errs.length > prevE) {
              return { banner: { kind: "error", text: errs[errs.length - 1]?.textContent?.trim() || "" } };
            }
            if (warns.length > prevW) {
              return { banner: { kind: "warning", text: warns[warns.length - 1]?.textContent?.trim() || "" } };
            }
            let ticket = null;
            try {
              ticket = JSON.parse(sessionStorage.getItem("kaya.turn.ticket") || "null");
            } catch {
              ticket = null;
            }
            const asstTexts = document.querySelectorAll(".message.message-assistant .message-text");
            const assistantChars = asstTexts.length > prevA
              ? (asstTexts[asstTexts.length - 1]?.textContent || "").trim().length
              : 0;
            return {
              banner: null,
              ticket: ticket && typeof ticket === "object" ? ticket : null,
              hasTicketRuntimeId: typeof ticket?.runtime_turn_id === "string" && ticket.runtime_turn_id.length > 0,
              assistantChars,
            };
          }, reloadBeforeAssistants, reloadBeforeWarns, reloadBeforeErrs).catch(() => null);
          if (domSnap?.banner) {
            return { phase: "pre_reload_banner", banner: domSnap.banner };
          }
          const ticketIsFresh = Boolean(
            domSnap?.ticket?.turn_id && (!preSendTicketTurnId || domSnap.ticket.turn_id !== preSendTicketTurnId),
          );
          const snap = await invokeTauri("llm_turn_lifecycle_snapshot", {}).catch(() => null);
          const activeTurn = ticketIsFresh ? findTicketBoundLiveHolder(snap?.turns, domSnap?.ticket) : null;
          if (activeTurn && (domSnap?.hasTicketRuntimeId || (domSnap?.assistantChars ?? 0) > 0)) {
            return {
              phase: "turn_live",
              turns: snap.turns.length,
              ticket: domSnap.ticket,
              activeTurn: {
                identity: activeTurn.identity || null,
                live: activeTurn.live,
                current_holder: activeTurn.current_holder,
                ui_finished: Boolean(activeTurn.ui_finished),
                ui_succeeded: Boolean(activeTurn.ui_succeeded),
                ui_failed: Boolean(activeTurn.ui_failed),
                watermark: activeTurn.watermark,
              },
              hasTicketRuntimeId: Boolean(domSnap?.hasTicketRuntimeId),
              assistantChars: domSnap?.assistantChars ?? 0,
            };
          }
          return null;
        }, { timeout: 25_000 }).catch(() => null)
      : null;
    let preReloadDiag = "";
    let settledAfterReload = null;
    let hasErrAfterReload = false;
    let hasWarnAfterReload = false;
    let postWarnText = "";
    let postSnapDiag = "";
    if (!preReloadState || preReloadState?.phase === "pre_reload_banner") {
      const rt = await invokeTauri("codex_runtime_status", {}).catch(() => null);
      const snap = await invokeTauri("llm_turn_lifecycle_snapshot", {}).catch(() => null);
      const ticketKeys = await page.browser.execute(() => {
        try {
          const t = JSON.parse(sessionStorage.getItem("kaya.turn.ticket") || "null");
          if (!t || typeof t !== "object") return "none";
          return `turn=${Boolean(t.turn_id)},runtime=${Boolean(t.runtime_turn_id)},epoch=${Boolean(t.process_epoch)}`;
        } catch {
          return "err";
        }
      }).catch(() => "err");
      const turnsMeta = Array.isArray(snap?.turns)
        ? snap.turns.map((t) => `{live:${t?.live},holder:${t?.current_holder},fin:${t?.ui_finished},wm:${t?.watermark}}`).join(",")
        : "none";
      const rtReason = rt?.reason_code || rt?.status || "unknown";
      if (preReloadState?.phase === "pre_reload_banner") {
        preReloadDiag = `pre_reload_err=${preReloadState.banner.kind}:${JSON.stringify(preReloadState.banner.text)}, codex_reason=${rtReason}, turns=[${turnsMeta}], ticket=[${ticketKeys}]`;
      } else if (streamingStarted) {
        preReloadDiag = `pre_reload_timeout, codex_reason=${rtReason}, turns=[${turnsMeta}], ticket=[${ticketKeys}]`;
      }
    } else if (streamingStarted) {
      await page.browser.pause(250);
      await page.browser.execute(() => window.location.reload());
      await page.ui.waitFor(async () => {
        const composer = await page.ui.visible(page.ui.byTestId("composer-input")).catch(() => false);
        return composer ? true : null;
      }, { timeout: 30_000 });
      const targetReloadTurnId = preReloadState?.activeTurn?.identity?.runtime_turn_id || "";
      const targetReloadEpoch = preReloadState?.activeTurn?.identity?.process_epoch || "";
      const targetReloadConv = preReloadState?.ticket?.conversation_id || "";
      let postMatchedTurn = null;
      let attributedMsgIdentity = null;
      settledAfterReload = await page.ui.waitFor(async () => {
        const stopping = await page.ui.visible(page.ui.byTestId("composer-stop")).catch(() => false);
        const snapNow = await invokeTauri("llm_turn_lifecycle_snapshot", {}).catch(() => null);
        const persistedMatch = await page.browser.execute((rtId, ep, convId) => {
          try {
            const raw = JSON.parse(localStorage.getItem("kaya") || "null");
            const list = Array.isArray(raw?.state?.messages) ? raw.state.messages : [];
            const matched = [...list].reverse().find(
              (m) => m?.role === "assistant"
                && m?.turnIdentity?.runtime_turn_id === rtId
                && m?.turnIdentity?.process_epoch === ep
                && m?.turnIdentity?.conversation_id === convId,
            );
            return matched ? { content: String(matched.content || ""), turnIdentity: matched.turnIdentity } : null;
          } catch {
            return null;
          }
        }, targetReloadTurnId, targetReloadEpoch, targetReloadConv).catch(() => null);
        const step = checkV7PostReloadPollStep({
          stopping,
          snapNow,
          targetReloadTurnId,
          targetReloadEpoch,
          targetReloadConv,
          persistedMatch,
          requiredEndMarker: "V7_RELOAD_END",
        });
        if (step) {
          postMatchedTurn = step.foundTurn;
          attributedMsgIdentity = step.attributedMsgIdentity;
          return step.content;
        }
        return null;
      }, { timeout: 90_000 }).catch(() => null);
      const postDiag = await page.browser.execute(() => {
        const errs = document.querySelectorAll('[data-testid="message-kind-error"]');
        const warns = document.querySelectorAll('[data-testid="message-kind-warning"]');
        return {
          errCount: errs.length,
          warnCount: warns.length,
          warnText: warns.length > 0 ? (warns[warns.length - 1]?.textContent?.trim() || "") : "",
        };
      }).catch(() => ({ errCount: 0, warnCount: 0, warnText: "" }));
      hasErrAfterReload = postDiag.errCount > reloadBeforeErrs;
      hasWarnAfterReload = postDiag.warnCount > reloadBeforeWarns;
      postWarnText = postDiag.warnText;
      if (!postMatchedTurn) {
        const snapPost = await invokeTauri("llm_turn_lifecycle_snapshot", {}).catch(() => null);
        postMatchedTurn = Array.isArray(snapPost?.turns)
          ? snapPost.turns.find(
              (t) => t?.identity?.runtime_turn_id === targetReloadTurnId
                && t?.identity?.process_epoch === targetReloadEpoch
                && t?.identity?.conversation_id === targetReloadConv,
            ) || null
          : null;
        const turnsPost = Array.isArray(snapPost?.turns)
          ? snapPost.turns.map((t) => `{live:${t?.live},holder:${t?.current_holder},fin:${t?.ui_finished},ok:${t?.ui_succeeded},fail:${t?.ui_failed},wm:${t?.watermark}}`).join(",")
          : "none";
        postSnapDiag = `, post_turns=[${turnsPost}]`;
      }
      const reloadEval = evaluateV7ReloadRecovery({
        streamingStarted,
        targetConversationId: targetReloadConv,
        preSendTicketTurnId,
        preReloadTicket: preReloadState?.ticket || null,
        preReloadTurn: preReloadState?.activeTurn || null,
        postReloadTurn: postMatchedTurn,
        attributedMessageIdentity: attributedMsgIdentity,
        preAssistantChars: preReloadState?.assistantChars ?? 0,
        settledText: settledAfterReload || "",
        requiredEndMarker: "V7_RELOAD_END",
        hasErrAfterReload,
        hasWarnAfterReload,
      });
      return {
        ok: Boolean(!preReloadDiag && preReloadState?.phase === "turn_live" && reloadEval.ok),
        detail: preReloadDiag
          || `streaming_started=${streamingStarted}, pre_state=${preReloadState?.phase || "none"}, same_turn=${reloadEval.sameTurnIdentity}, marker=${reloadEval.markerSeen}, asst_chars=${preReloadState?.assistantChars ?? 0}, recovered_len=${settledAfterReload ? settledAfterReload.length : 0}, has_err=${hasErrAfterReload}, has_warn=${hasWarnAfterReload}${postWarnText ? `, warn=${JSON.stringify(postWarnText)}` : ""}${postSnapDiag}`,
      };
    }
    return {
      ok: false,
      detail: preReloadDiag || `streaming_started=${streamingStarted}, pre_state=${preReloadState?.phase || "none"}`,
    };
  });
  checks.push({
    name: "codex_mid_stream_webview_reload_recovery",
    ok: reloadSend.allowed ? reloadSend.value.ok : false,
    detail: reloadSend.allowed ? reloadSend.value.detail : "skipped_send=unconfirmed_library_model",
  });

  // 5) llm_extract_tasks & llm_decide via local gateway (AA12: dynamic model target + kaya_native_aux route/outcome check)
  const reqBeforeAux = readRequestEvents(profile.home).length;
  if (!auxTarget) {
    checks.push({
      name: "llm_extract_tasks_and_decide_via_gateway",
      ok: false,
      detail: "skipped_send=missing_aux_chat_target",
    });
  } else {
    const chatOpts = {
      model: auxTarget.modelId,
      reasoning_model: auxTarget.modelId,
      thinking_enabled: false,
      provider_id: auxTarget.providerId,
      scrub_level: "strict",
      locale: "en",
      use_builtin_chat: false,
      max_context_messages: 40,
    };
    const extracted = await invokeTauri("llm_extract_tasks", {
      args: {
        user_text: "First update the auth module, then add unit tests for token validation.",
        options: chatOpts,
      },
    });
    const decided = await invokeTauri("llm_decide", {
      args: {
        state_text: "Tests pass. User requested YES.",
        questions: [{ id: "q1", instruction: "Pick YES", options: ["YES", "NO"] }],
        options: chatOpts,
      },
    });
    const allAuxEvents = readRequestEvents(profile.home);
    const auxEval = evaluateV7AuxGatewayRouting({
      eventsBeforeCount: reqBeforeAux,
      allEvents: allAuxEvents,
      targetProviderId: auxTarget.providerId,
      targetModelId: auxTarget.modelId,
      extracted,
      decided,
    });
    checks.push({
      name: "llm_extract_tasks_and_decide_via_gateway",
      ok: auxEval.ok,
      detail: `route=${auxEval.expectedRoute}, extracted=${Array.isArray(extracted) ? extracted.length : -1}, decided=${Array.isArray(decided?.answers) ? decided.answers.length : -1}, aux_completed=${auxEval.matchedCompletedCount}, aux_conflicts=${auxEval.conflictingAuxCount}`,
    });
  }

  screenshots.push(await saveScreenshot(page.browser, screenshotDir, "v7-gateway-boundaries"));
  const okAll = checks.every((c) => c.ok);
  return {
    status: okAll ? "proven" : "failed",
    summary: okAll ? "V7 model-library Chat, ProxyScope::Models, Codex Vision, reload recovery & aux gateway checks verified" : "One or more V7 checks failed",
    checks,
    findings,
    screenshots,
  };
}

async function runV8(ctx) {
  const { page, profile, sandbox, screenshotDir } = ctx;
  const gate = await ensureDeepSeekOrDefer(ctx);
  if (gate.deferred) return gate.result;

  const checks = [];
  const findings = [];
  const screenshots = [];

  const bindExternalAgentToGateway = async (agentId) => {
    await openSettingsTab("agents");
    await clickVisible(page.ui, `agent-card-${agentId}`, 10_000);
    const modelSel = page.ui.byTestId(`agent-gateway-model-select-${agentId}`);
    if (await page.ui.visible(modelSel)) {
      const opts = await page.ui.optionValues(modelSel);
      const dsOpt = opts.find((v) => v.includes("deepseek-flash"))
        || opts.find((v) => v.includes(gate.readiness.deepseek_providers[0]?.provider_id || ""));
      if (dsOpt) {
        await page.ui.selectOption(modelSel, (opt) => opt.value === dsOpt);
        await page.browser.pause(300);
      }
    }
    const gwToggle = await page.ui.waitTestId(`agent-gateway-toggle-${agentId}`, { timeout: 10_000 });
    if (!(await gwToggle.isSelected().catch(() => false))) {
      await gwToggle.click();
      await confirmDialogIfVisible(page.ui, 2_000);
    }
    await page.ui.waitFor(async () => !(await page.ui.elementDisabled(gwToggle)), { timeout: 15_000 }).catch(() => {});
    await ensureWorkspaceSurface(page.ui);
  };

  const agentsRes = await page.readOnly.agentsList();
  const agents = Array.isArray(agentsRes) ? agentsRes : (agentsRes?.agents ?? []);
  const claudeAgent = agents.find((a) => a.id === "claude-code" && a.installed === true);
  const opencodeAgent = agents.find((a) => a.id === "opencode" && a.installed === true);

  let claudePane = null;
  let opencodePane = null;
  try {
    // 1) claude-code via gateway + observation
    let claudeObserved = false;
    let claudeGwReqs = 0;
    if (claudeAgent) {
      await bindExternalAgentToGateway("claude-code");
      const reqBeforeClaude = readRequestEvents(profile.home).length;
      claudePane = await openNewTerminalInDir(page, sandbox.projectA);
      await selectPaneTab(page, claudePane);
      // Run one-shot headless prompt via kaya settings file first or interactive TUI so gateway traffic is deterministic
      const launch = claudeAgent.launch_command || 'claude --settings "$HOME/.kaya/agents/claude/settings.json"';
      await terminalType(claudePane, `${launch} -p "Reply with CLAUDE_GW_OK" --permission-mode bypassPermissions\n`, { delay: 12 });
      const oneShotReqs = await page.ui.waitFor(() => {
        const evs = readRequestEvents(profile.home).slice(reqBeforeClaude);
        const hits = evs.filter((e) => e.agent === "claude-code").length;
        return hits >= 1 ? hits : null;
      }, { timeout: 45_000 }).catch(() => 0);
      claudeGwReqs = oneShotReqs;
      await page.browser.pause(800);
      // Also launch interactive claude so running/observation detects claude-code for Supervisor checks
      await terminalType(claudePane, `${launch}\n`, { delay: 12 });
      await page.browser.pause(2_500);
      await terminalType(claudePane, "\n", { delay: 20 });
      const det = await page.ui.waitFor(async () => {
        const list = await page.running.list().catch(() => []);
        return Array.isArray(list) ? list.find((i) => (i.agentId || i.agent_id) === "claude-code" && (i.paneId || i.pane_id) === claudePane) || null : null;
      }, { timeout: 30_000 }).catch(() => null);
      claudeObserved = Boolean(det);
    }
    checks.push({
      name: "claude_code_via_gateway_observed_and_routed",
      ok: Boolean(claudeAgent && claudeObserved && claudeGwReqs >= 1),
      detail: `installed=${Boolean(claudeAgent)}, observed=${claudeObserved}, gw_reqs=${claudeGwReqs}`,
    });

    // 2) opencode via gateway + observation
    let opencodeObserved = false;
    let opencodeGwReqs = 0;
    if (opencodeAgent) {
      await bindExternalAgentToGateway("opencode");
      const reqBeforeOp = readRequestEvents(profile.home).length;
      opencodePane = await openNewTerminalInDir(page, sandbox.projectB);
      await selectPaneTab(page, opencodePane);
      const launchOp = opencodeAgent.launch_command || "opencode";
      await terminalType(opencodePane, `${launchOp} run "Reply with OPENCODE_GW_OK"\n`, { delay: 12 });
      opencodeGwReqs = await page.ui.waitFor(() => {
        const evs = readRequestEvents(profile.home).slice(reqBeforeOp);
        const hits = evs.filter((e) => e.agent === "opencode").length;
        return hits >= 1 ? hits : null;
      }, { timeout: 45_000 }).catch(() => 0);
      await page.browser.pause(600);
      await terminalType(opencodePane, `${launchOp}\n`, { delay: 12 });
      const detOp = await page.ui.waitFor(async () => {
        const list = await page.running.list().catch(() => []);
        return Array.isArray(list) ? list.find((i) => (i.agentId || i.agent_id) === "opencode" && (i.paneId || i.pane_id) === opencodePane) || null : null;
      }, { timeout: 30_000 }).catch(() => null);
      opencodeObserved = Boolean(detOp);
    }
    checks.push({
      name: "opencode_via_gateway_observed_and_routed",
      ok: Boolean(opencodeAgent && opencodeObserved && opencodeGwReqs >= 1),
      detail: `installed=${Boolean(opencodeAgent)}, observed=${opencodeObserved}, gw_reqs=${opencodeGwReqs}`,
    });

    // 3) Supervisor boundaries: non-BYOK model warning, tiny budget cap, manual stop zero trailing reqs
    const candidatePanes = [opencodeObserved ? opencodePane : null, claudeObserved ? claudePane : null].filter(Boolean);
    let anchoredRow = null;
    if (candidatePanes.length > 0) {
      anchoredRow = await page.ui.waitFor(async () => {
        const f = await page.readOnly.slowObservationFeed().catch(() => null);
        const list = Array.isArray(f?.instances) ? f.instances : [];
        for (const pid of candidatePanes) {
          const hit = list.find((i) => i.pane_id === pid && i.anchored === true);
          if (hit) return hit;
        }
        return null;
      }, { timeout: 25_000 }).catch(() => null);
    }
    const supPane = anchoredRow?.pane_id || candidatePanes[0] || null;
    let modelGateOk = false;
    let tinyBudgetOk = false;
    let manualStopOk = false;
    let supDiag = null;
    if (supPane) {
      const closeAgentsSidebarIfOpen = async () => {
        const collapseBtn = page.ui.byTestId("agents-sidebar-collapse");
        if (await page.ui.visible(collapseBtn)) {
          await collapseBtn.click().catch(() => {});
          await page.browser.pause(200);
        }
      };

      const ensureComposerCodexActive = async () => {
        await closeAgentsSidebarIfOpen();
        const confirmed = await ensureDeepSeekActiveModel(page, gate.readiness);
        if (!isConfirmedDeepSeekLibraryModelId(confirmed, gate.readiness)) {
          throw new Error("v8_unconfirmed_library_model");
        }
        await page.ui.waitFor(async () => !(await page.ui.visible(page.ui.byTestId("composer-stop")).catch(() => false)), { timeout: 30_000 }).catch(() => {});
      };

      const expandProjectGroupsAndCard = async () => {
        await setCodingMode(page, true);
        await openAgentsSidebarIfCollapsed(page);
        await page.browser.execute(() => {
          const collapsedToggles = document.querySelectorAll('[data-testid^="project-group-toggle-"][aria-expanded="false"]');
          for (const toggle of collapsedToggles) toggle.click();
        }).catch(() => {});
        await page.browser.pause(200);
        await page.browser.execute((pid) => {
          const card = document.querySelector(`[data-testid="agents-sidebar-item-${pid}"]`);
          card?.scrollIntoView({ block: "center" });
          const summary = document.querySelector(`[data-testid="agents-card-more-${pid}"]`);
          const details = summary?.closest("details");
          if (details && !details.open) {
            details.open = true;
            details.dispatchEvent(new Event("toggle"));
          }
          summary?.scrollIntoView({ block: "center" });
        }, supPane).catch(() => {});
      };

      const ensureSupFormReady = async (openFollow = true, ensureCodex = true) => {
        if (ensureCodex) {
          await ensureComposerCodexActive();
        }
        await expandProjectGroupsAndCard();
        let visState = await page.browser.execute(() => document.visibilityState).catch(() => "unknown");
        if (visState === "hidden") {
          await activateDesktopForTest(process.pid, undefined, { waitMs: 5_000 }).catch(() => {});
          await page.ui.waitFor(async () => {
            visState = await page.browser.execute(() => document.visibilityState).catch(() => "unknown");
            return visState === "visible";
          }, { timeout: 5_000 }).catch(() => {});
          await page.browser.pause(2_000);
        }
        await page.ui.waitFor(async () => {
          const f = await page.readOnly.slowObservationFeed().catch(() => null);
          const row = Array.isArray(f?.instances) ? f.instances.find((i) => i.pane_id === supPane) : null;
          return row && row.session_id && row.generation && row.anchored === true ? row : null;
        }, { timeout: 15_000 }).catch(() => null);
        await expandProjectGroupsAndCard();
        const btnFound = await page.ui.waitFor(async () => {
          return await page.browser.execute((pid) => {
            const summary = document.querySelector(`[data-testid="agents-card-more-${pid}"]`);
            const details = summary?.closest("details");
            if (details && !details.open) details.open = true;
            return Boolean(document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision button[aria-expanded]`));
          }, supPane).catch(() => false);
        }, { timeout: 15_000 }).catch(() => false);
        if (openFollow && btnFound) {
          await page.browser.execute((pid) => {
            const summary = document.querySelector(`[data-testid="agents-card-more-${pid}"]`);
            const details = summary?.closest("details");
            if (details && !details.open) details.open = true;
            const btn = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision button[aria-expanded]`);
            if (btn) {
              btn.scrollIntoView({ block: "center" });
              if (btn.getAttribute("aria-expanded") !== "true") btn.click();
            }
          }, supPane).catch(() => {});
          await page.ui.waitFor(async () => {
            return await page.browser.execute((pid) => {
              return Boolean(document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision form`));
            }, supPane).catch(() => false);
          }, { timeout: 5_000 }).catch(() => false);
        }
        supDiag = await page.browser.execute((pid, anch) => {
          const summary = document.querySelector(`[data-testid="agents-card-more-${pid}"]`);
          const details = summary?.closest("details");
          const obs = document.querySelector(`[data-testid="native-observation-${pid}"]`);
          const sup = obs?.querySelector(".agent-supervision");
          const btn = sup?.querySelector("button[aria-expanded]");
          return {
            vis: document.visibilityState,
            anchored: anch,
            hasDetails: Boolean(details),
            detailsOpen: Boolean(details?.open),
            hasObs: Boolean(obs),
            hasSup: Boolean(sup),
            hasBtn: Boolean(btn),
            btnExp: btn?.getAttribute("aria-expanded") || null,
            hasForm: Boolean(sup?.querySelector("form")),
            supText: (sup?.textContent || "").trim().slice(0, 80),
          };
        }, supPane, Boolean(anchoredRow)).catch(() => null);
        return btnFound;
      };

      // 3b) Tiny budget → start a clean session with the selected model before the Coding report
      await closeAgentsSidebarIfOpen();
      await startNewConversation(page);
      const v8Step3bModel = await ensureDeepSeekActiveModel(page, gate.readiness);
      if (!isConfirmedDeepSeekLibraryModelId(v8Step3bModel, gate.readiness)) {
        throw new Error("v8_step3b_unconfirmed_library_model");
      }
      await page.ui.waitFor(async () => !(await page.ui.visible(page.ui.byTestId("composer-stop")).catch(() => false)), { timeout: 15_000 }).catch(() => {});
      await setCodingMode(page, true);
      await ensureSupFormReady(true, true);
      const reqBeforeSup3b = readRequestEvents(profile.home).filter((e) => e.agent === "kaya_codex_supervisor").length;
      const formReady = await page.browser.execute((pid) => {
        const root = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision form`);
        if (!root) return false;
        const setInput = (sel, val) => {
          const el = root.querySelector(sel);
          if (!el) return;
          const proto = el.tagName === "TEXTAREA" ? window.HTMLTextAreaElement.prototype : window.HTMLInputElement.prototype;
          Object.getOwnPropertyDescriptor(proto, "value").set.call(el, val);
          el.dispatchEvent(new Event("input", { bubbles: true }));
          el.dispatchEvent(new Event("change", { bubbles: true }));
        };
        setInput('textarea[name="task"]', "Quickly read instance status.");
        setInput('input[name="tokens"]', "1");
        setInput('input[name="cost"]', "0.001");
        setInput('input[name="input_rate"]', "0.001");
        setInput('input[name="output_rate"]', "0.002");
        const submitBtn = root.querySelector('button[type="submit"]');
        submitBtn?.scrollIntoView({ block: "center" });
        return true;
      }, supPane).catch(() => false);
      let tinyAlertOk = false;
      let tinyNoReqOk = false;
      if (formReady) {
        await page.browser.execute((pid) => {
          const root = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision form`);
          if (!root) return;
          root.requestSubmit ? root.requestSubmit() : root.querySelector('button[type="submit"]')?.click();
        }, supPane);
        tinyAlertOk = await page.ui.waitFor(async () => {
          return await page.browser.execute((pid) => {
            const sec = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision`);
            const alert = sec?.querySelector('[role="alert"]');
            const txt = (alert?.textContent || "").trim();
            return Boolean(txt.length > 0 && sec?.querySelector("form"));
          }, supPane).catch(() => false);
        }, { timeout: 10_000 }).catch(() => false);
        await page.browser.pause(500);
        const reqAfterSup3b = readRequestEvents(profile.home).filter((e) => e.agent === "kaya_codex_supervisor").length;
        tinyNoReqOk = reqAfterSup3b === reqBeforeSup3b;
        tinyBudgetOk = Boolean(tinyAlertOk && tinyNoReqOk);
      }

      // 3c) Valid budget starts supervision, then manual stop clears relation & produces 0 trailing requests
      const hasMountedForm2 = await page.browser.execute((pid) => {
        return Boolean(document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision form`));
      }, supPane).catch(() => false);
      if (!hasMountedForm2) {
        await ensureSupFormReady(true, true);
      }
      const form2Ready = await page.browser.execute((pid) => {
        const root = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision form`);
        if (!root) return false;
        const setInput = (sel, val) => {
          const el = root.querySelector(sel);
          if (!el) return;
          const proto = el.tagName === "TEXTAREA" ? window.HTMLTextAreaElement.prototype : window.HTMLInputElement.prototype;
          Object.getOwnPropertyDescriptor(proto, "value").set.call(el, val);
          el.dispatchEvent(new Event("input", { bubbles: true }));
          el.dispatchEvent(new Event("change", { bubbles: true }));
        };
        setInput('textarea[name="task"]', "Monitor instance.");
        setInput('input[name="tokens"]', "2000000");
        setInput('input[name="cost"]', "2.0");
        setInput('input[name="input_rate"]', "0.001");
        setInput('input[name="output_rate"]', "0.002");
        const submitBtn = root.querySelector('button[type="submit"]');
        submitBtn?.scrollIntoView({ block: "center" });
        return true;
      }, supPane).catch(() => false);
      let active2 = false;
      let cleared2 = false;
      let alert2 = "";
      if (form2Ready) {
        await page.browser.execute((pid) => {
          const root = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision form`);
          if (!root) return;
          root.requestSubmit ? root.requestSubmit() : root.querySelector('button[type="submit"]')?.click();
        }, supPane);
        active2 = await page.ui.waitFor(async () => {
          return await page.browser.execute((pid) => {
            const sec = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision`);
            return Boolean(sec && !sec.querySelector("form") && sec.querySelectorAll("button").length >= 2);
          }, supPane).catch(() => false);
        }, { timeout: 15_000 }).catch(() => false);
        alert2 = await page.browser.execute((pid) => {
          const sec = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision`);
          return (sec?.querySelector('[role="alert"]')?.textContent || "").trim().slice(0, 120);
        }, supPane).catch(() => "");
        if (active2) {
          await page.browser.execute((pid) => {
            const sec = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision`);
            const btns = sec ? Array.from(sec.querySelectorAll("button")) : [];
            const stopBtn = btns[btns.length - 1];
            stopBtn?.scrollIntoView({ block: "center" });
            stopBtn?.click();
          }, supPane);
          cleared2 = await page.ui.waitFor(async () => {
            return await page.browser.execute((pid) => {
              const sec = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision`);
              return Boolean(sec?.querySelector("button[aria-expanded]"));
            }, supPane).catch(() => false);
          }, { timeout: 15_000 }).catch(() => false);
          const reqAfterStop0 = readRequestEvents(profile.home).filter((e) => e.agent === "kaya_codex_supervisor").length;
          await page.browser.pause(3_000);
          const reqAfterStop1 = readRequestEvents(profile.home).filter((e) => e.agent === "kaya_codex_supervisor").length;
          manualStopOk = Boolean(cleared2 && reqAfterStop1 === reqAfterStop0);
        }
      }

      // Chat 内置模型通过 ResponsesToChat 标记为 Limited + usable，而 Supervisor 独立要求 BYOK 模型并拒绝内置模型。
      await closeAgentsSidebarIfOpen();
      const compatibility = await invokeTauri(page, "codex_runtime_model_compatibility");
      let builtinSelected = false;
      let supervisionExpanded = false;
      let supervisionHasForm = true;
      let supervisionHasNotice = false;
      let supervisorReqDelta = -1;
      let restoredLibraryOk = false;
      try {
        await ensureWorkspaceSurface(page.ui);
        await clickVisible(page.ui, "model-switcher-btn", 10_000);
        const builtinRow = (await page.ui.waitTestId("model-item-builtin-follow-default", { timeout: 5_000 }).catch(() => null))
          || (await page.ui.waitTestId("model-item-builtin", { timeout: 5_000 }).catch(() => null));
        if (builtinRow) {
          await builtinRow.click().catch(() => {});
          builtinSelected = Boolean(await page.ui.waitFor(async () => {
            const now = await page.readOnly.activeModelId().catch(() => null);
            return now === "builtin" ? true : null;
          }, { timeout: 5_000 }).catch(() => false));
        }
        await page.browser.keys("Escape").catch(() => {});
        if (builtinSelected) {
          const reqBeforeBuiltinSup = readRequestEvents(profile.home).filter((e) => e.agent === "kaya_codex_supervisor").length;
          await expandProjectGroupsAndCard();
          await page.browser.execute((pid) => {
            const summary = document.querySelector(`[data-testid="agents-card-more-${pid}"]`);
            const details = summary?.closest("details");
            if (details && !details.open) details.open = true;
            const btn = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision button[aria-expanded]`);
            if (btn) {
              btn.scrollIntoView({ block: "center" });
              if (btn.getAttribute("aria-expanded") !== "true") btn.click();
            }
          }, supPane).catch(() => {});
          const builtinSupSnap = await page.ui.waitFor(async () => {
            return await page.browser.execute((pid) => {
              const sup = document.querySelector(`[data-testid="native-observation-${pid}"] .agent-supervision`);
              const btn = sup?.querySelector("button[aria-expanded]");
              if (!sup || btn?.getAttribute("aria-expanded") !== "true") return null;
              return {
                expanded: true,
                hasForm: Boolean(sup.querySelector("form")),
                hasNotice: Boolean((sup.querySelector("p")?.textContent || "").trim()),
              };
            }, supPane).catch(() => null);
          }, { timeout: 5_000 }).catch(() => null);
          if (builtinSupSnap) {
            supervisionExpanded = builtinSupSnap.expanded;
            supervisionHasForm = builtinSupSnap.hasForm;
            supervisionHasNotice = builtinSupSnap.hasNotice;
          }
          const reqAfterBuiltinSup = readRequestEvents(profile.home).filter((e) => e.agent === "kaya_codex_supervisor").length;
          supervisorReqDelta = reqAfterBuiltinSup - reqBeforeBuiltinSup;
        }
      } finally {
        await closeAgentsSidebarIfOpen().catch(() => {});
        const restoredModelId = await ensureDeepSeekActiveModel(page, gate.readiness);
        restoredLibraryOk = isConfirmedDeepSeekLibraryModelId(restoredModelId, gate.readiness);
      }
      const gateEval = evaluateV8BuiltinAndSupervisorGate({
        compatibility,
        builtinSelected,
        supervisionExpanded,
        supervisionHasForm,
        supervisionHasNotice,
        supervisorReqDelta,
        restoredLibraryOk,
      });
      modelGateOk = gateEval.ok;
      checks.push({
        name: "supervisor_boundaries_model_budget_and_stop",
        ok: Boolean(supPane && modelGateOk && tinyBudgetOk && manualStopOk),
        detail: `pane=${supPane || "none"}, model_gate=${modelGateOk}(chat_builtin=${gateEval.chatBuiltinOk},sup_rejects_builtin=${gateEval.supervisorRejectsBuiltin}), tiny_budget=${tinyBudgetOk}(form=${formReady},alert=${tinyAlertOk},no_req=${tinyNoReqOk}), manual_stop=${manualStopOk}(form2=${form2Ready},active2=${active2},alert2=${JSON.stringify(alert2)},cleared=${cleared2}), diag=${JSON.stringify(supDiag)}`,
      });
    } else {
      checks.push({
        name: "supervisor_boundaries_model_budget_and_stop",
        ok: false,
        detail: "pane=none",
      });
    }

    // 4) Watchdog retired UI check
    await openSettingsTab("execution");
    const execOk = await page.ui.visible(page.ui.byTestId("settings-decision-layer"));
    const watchdogCountExec = await page.browser.execute(() => {
      return document.body.textContent?.toLowerCase().includes("watchdog") ? 1 : 0;
    }).catch(() => 0);
    await ensureWorkspaceSurface(page.ui);
    await openToolPage(page, "coordination-rules");
    const watchdogCountRules = await page.browser.execute(() => {
      return document.body.textContent?.toLowerCase().includes("watchdog") ? 1 : 0;
    }).catch(() => 0);
    await ensureWorkspaceSurface(page.ui);
    checks.push({
      name: "watchdog_retired_ui_check",
      ok: execOk && watchdogCountExec === 0 && watchdogCountRules === 0,
      detail: `exec_ok=${execOk}, watchdog_exec=${watchdogCountExec}, watchdog_rules=${watchdogCountRules}`,
    });

    screenshots.push(await saveScreenshot(page.browser, screenshotDir, "v8-agents-supervisor"));
  } finally {
    await ensureDeepSeekActiveModel(page, gate.readiness).catch(() => {});
    for (const p of [opencodePane, claudePane]) {
      if (p) {
        await sendTerminalCtrlC(page, p).catch(() => {});
        await page.browser.pause(250);
        await sendTerminalCtrlC(page, p).catch(() => {});
        await closePaneTab(page, p).catch(() => {});
      }
    }
  }

  const okAll = checks.every((c) => c.ok);
  return {
    status: okAll ? "proven" : "failed",
    summary: okAll ? "V8 claude-code, opencode, Supervisor boundaries & watchdog retirement verified" : "One or more V8 checks failed",
    checks,
    findings,
    screenshots,
  };
}

export function canPurgeVerificationMemory(ctx) {
  return ctx.persistent === false && ctx.profile?.persistent === false;
}

async function runV9(ctx) {
  const { page } = ctx;
  const checks = [];
  await checkMemoryStatus(page);
  const ephemeral = canPurgeVerificationMemory(ctx);
  try {
    await ensureWorkspaceSurface(page.ui);
    await openSettingsTab("memory-preferences");
    await page.ui.waitTestId("shared-memory-preferences");
    const prefs = await memoryView(page);
    checks.push({ name: "memory_preferences_hide_summary", ok: !prefs.hasSummary && !prefs.hasThread });
    await openToolPage(page, "memory");
    await page.ui.waitTestId("settings-memory-panel");
    const initial = await memoryView(page);

    await clickVisible(page.ui, "codex-memory-clear");
    await page.ui.waitTestId("codex-memory-confirm");
    await clickVisible(page.ui, "codex-memory-cancel");
    const afterCancel = await memoryView(page);
    checks.push({ name: "memory_cancel_clear", ok: afterCancel.hasSummary === initial.hasSummary && afterCancel.hasThread === initial.hasThread });

    // 持久验证环境只验证取消操作。只有明确的临时环境可清空。
    if (ephemeral) {
      await clickVisible(page.ui, "codex-memory-clear");
      await clickVisible(page.ui, "codex-memory-confirm");
      const cleared = await memoryView(page);
      await checkMemoryStatus(page);
      checks.push({ name: "memory_clear_ephemeral", ok: !cleared.hasSummary && !cleared.hasThread });
    }
  } finally {
    await ensureWorkspaceSurface(page.ui);
  }
  const ok = checks.every((check) => check.ok);
  return {
    status: ok ? "proven" : "failed", checks, findings: [], screenshots: [],
    summary: !ok ? "共享记忆验证失败。" : ephemeral
      ? "已验证自动记忆常开、取消清空和临时环境清空。"
      : "已验证自动记忆常开和取消清空，保留了持久环境的记忆。",
  };
}

async function runV10(ctx) {
  const { page, sandbox, screenshotDir } = ctx;
  const checks = [];
  const findings = [];
  const screenshots = [];

  // 1) PrivacyStatsView filter + readiness-gated clear
  await openSettingsTab("gateway");
  const hasPrivacyStatsNav = await page.browser.execute(() => {
    const btns = Array.from(document.querySelectorAll('[data-testid="settings-gateway-panel"] button'));
    return btns.some((b) => (b.textContent || "").includes("隐私") || (b.textContent || "").includes("Privacy"));
  }).catch(() => false);
  await ensureWorkspaceSurface(page.ui);
  await openToolPage(page, "gateway-privacy");
  await page.ui.waitTestId("privacy-stats-view", { timeout: 10_000 });
  await page.ui.waitTestId("privacy-list-summary", { timeout: 10_000 });
  const statsErr = await page.ui.visible(page.ui.byTestId("privacy-stats-error"));
  const loadErr = await page.ui.visible(page.ui.byTestId("privacy-load-error"));
  await clickVisible(page.ui, "privacy-refresh", 5_000);
  await page.browser.pause(400);
  const actionChip = await page.browser.$('[data-testid^="privacy-action-"]');
  let clearTested = false;
  if (await page.ui.visible(actionChip)) {
    await actionChip.click();
    await page.browser.pause(400);
    const clearFiltered = page.ui.byTestId("privacy-clear");
    if (await page.ui.visible(clearFiltered) && !(await page.ui.elementDisabled(clearFiltered))) {
      await clearFiltered.click();
      await confirmDialogIfVisible(page.ui, 5_000);
      clearTested = true;
    }
  }
  if (!clearTested) {
    const clearAll = page.ui.byTestId("privacy-clear-all");
    clearTested = await page.ui.visible(clearAll) && !(await page.ui.elementDisabled(clearAll));
  }
  const summaryText = await page.ui.byTestId("privacy-list-summary").getText().catch(() => "");
  await ensureWorkspaceSurface(page.ui);
  checks.push({
    name: "privacy_stats_filter_and_clear",
    ok: hasPrivacyStatsNav && !statsErr && !loadErr && clearTested && summaryText.length > 0,
    detail: `nav=${hasPrivacyStatsNav}, stats_err=${statsErr}, load_err=${loadErr}, clear_tested=${clearTested}, summary="${summaryText.slice(0, 60)}"`,
  });

  // 2) Project tree collapse count, @ mention menu & safe delete preserving running Agent
  let testPane = null;
  let customKey = null;
  try {
    await setCodingMode(page, true);
    await openAgentsSidebarIfCollapsed(page);
    await clickVisible(page.ui, "agents-sidebar-add-project", 10_000);
    await page.ui.waitTestId("project-edit-dialog", { timeout: 10_000 });
    const dirBtn = page.ui.byTestId("project-edit-kind-directory");
    if (await page.ui.visible(dirBtn)) await dirBtn.click();
    await page.ui.fillTestId("project-edit-dir-path", sandbox.unboundDir);
    await page.ui.fillTestId("project-edit-name", "V10 Custom Unbound");
    await clickVisible(page.ui, "project-edit-save", 10_000);
    await page.browser.pause(500);

    testPane = await openNewTerminalInDir(page, sandbox.unboundDir);
    await selectPaneTab(page, testPane);
    const readyBefore = await page.readOnly.paneSessionReady(testPane).catch(() => false);

    customKey = await page.ui.waitFor(async () => {
      return await page.browser.execute(() => {
        const groups = Array.from(document.querySelectorAll('[data-testid^="project-group-"]'));
        for (const g of groups) {
          const id = g.getAttribute("data-testid") || "";
          if (!id.startsWith("project-group-") || id.includes("-toggle-") || id.includes("-count-") || id.includes("-more-") || id.includes("-edit-") || id.includes("-delete-") || id.includes("-save-") || id.includes("-launch-") || id.includes("-empty-")) continue;
          const nameEl = g.querySelector(".project-group-name");
          if (nameEl && nameEl.textContent?.includes("V10 Custom Unbound")) {
            return id.replace(/^project-group-/, "");
          }
        }
        return null;
      }).catch(() => null);
    }, { timeout: 10_000 }).catch(() => null);

    let collapsedCountOk = false;
    if (customKey) {
      await clickVisible(page.ui, `project-group-toggle-${customKey}`, 5_000);
      await page.browser.pause(300);
      const collapseCheck = await page.browser.execute((key) => {
        const grp = document.querySelector(`[data-testid="project-group-${key}"]`);
        const toggle = document.querySelector(`[data-testid="project-group-toggle-${key}"]`);
        const countEl = document.querySelector(`[data-testid="project-group-count-${key}"]`);
        return {
          expandedAttr: toggle?.getAttribute("aria-expanded"),
          hasCollapsedClass: Boolean(grp?.classList.contains("project-group--collapsed")),
          countText: (countEl?.textContent || "").trim(),
        };
      }, customKey).catch(() => null);
      await clickVisible(page.ui, `project-group-toggle-${customKey}`, 5_000);
      await page.browser.pause(200);
      const expandedAfter = await readElementAttr(page.ui.byTestId(`project-group-toggle-${customKey}`), "aria-expanded");
      collapsedCountOk = Boolean(
        collapseCheck
        && collapseCheck.expandedAttr === "false"
        && collapseCheck.hasCollapsedClass
        && /^\d+$/.test(collapseCheck.countText)
        && expandedAfter === "true",
      );
    }

    // Check Composer @ mention menu
    const inp = await page.ui.waitTestId("composer-input", { timeout: 10_000 });
    await inp.click();
    await inp.setValue("@");
    const mentionOpen = await page.ui.waitFor(async () => {
      return (await page.ui.visible(page.ui.byTestId("agent-mention-menu"))) ? true : null;
    }, { timeout: 5_000 }).catch(() => false);
    await page.browser.keys("Escape").catch(() => {});
    await inp.setValue("");

    // Delete custom project group and verify pane stays alive (Escape above may collapse narrow overlay sidebar)
    let deletedGroupOk = false;
    let paneAliveAfter = false;
    if (customKey) {
      await openAgentsSidebarIfCollapsed(page);
      await page.browser.execute((key) => {
        const el = document.querySelector(`[data-testid="project-group-${key}"]`);
        el?.scrollIntoView({ block: "center" });
      }, customKey).catch(() => {});
      await page.browser.pause(200);
      await clickVisible(page.ui, `project-group-more-${customKey}`, 5_000);
      await clickVisible(page.ui, `project-group-delete-${customKey}`, 5_000);
      await confirmDialogIfVisible(page.ui, 5_000);
      deletedGroupOk = await page.ui.waitFor(async () => {
        return await page.browser.execute((key) => !document.querySelector(`[data-testid="project-group-${key}"]`), customKey);
      }, { timeout: 10_000 }).catch(() => false);
      paneAliveAfter = await page.readOnly.paneSessionReady(testPane).catch(() => false);
    }
    screenshots.push(await saveScreenshot(page.browser, screenshotDir, "v10-privacy-and-project-tree"));
    checks.push({
      name: "project_tree_collapse_mentions_and_safe_delete",
      ok: Boolean(readyBefore && customKey && collapsedCountOk && mentionOpen && deletedGroupOk && paneAliveAfter),
      detail: `key=${customKey || "none"}, collapsed_count=${collapsedCountOk}, mention_open=${mentionOpen}, deleted=${deletedGroupOk}, pane_alive=${paneAliveAfter}`,
    });
  } finally {
    if (testPane) await closePaneTab(page, testPane).catch(() => {});
  }

  const okAll = checks.every((c) => c.ok);
  return {
    status: okAll ? "proven" : "failed",
    summary: okAll ? "V10 PrivacyStatsView filter/clear & ProjectTree safe delete verified" : "One or more V10 checks failed",
    checks,
    findings,
    screenshots,
  };
}

async function invokeTauri(page, command, args = {}) {
  const res = await page.browser.executeAsync((cmd, payload, done) => {
    try {
      const invoke = window.__TAURI_INTERNALS__?.invoke;
      if (typeof invoke !== "function") {
        done({ ok: false, error: "tauri_internals_invoke_missing" });
        return;
      }
      Promise.resolve(invoke(cmd, payload)).then(
        (value) => done({ ok: true, value }),
        (err) => done({ ok: false, error: err?.message || String(err) }),
      );
    } catch (err) {
      done({ ok: false, error: err?.message || String(err) });
    }
  }, command, args);
  if (!res?.ok) {
    throw new Error(`tauri_invoke_failed:${command}:${res?.error || "unknown"}`);
  }
  return res.value;
}

function compileNativeFixture(sourcePath, outPath, cSource) {
  mkdirSync(join(outPath, ".."), { recursive: true, mode: 0o700 });
  writeFileSync(sourcePath, cSource, { mode: 0o600 });
  const res = spawnSync("cc", ["-O2", sourcePath, "-o", outPath], {
    encoding: "utf8",
    timeout: 30_000,
  });
  if (res.error || res.status !== 0) {
    throw new Error(`cc_fixture_failed:${res.error?.message || res.stderr || res.stdout || "unknown"}`);
  }
  chmodSync(outPath, 0o755);
  return outPath;
}

function readPidFile(pidFile) {
  if (!existsSync(pidFile)) return null;
  const parsed = Number(readFileSync(pidFile, "utf8").trim());
  return Number.isInteger(parsed) && parsed > 1 ? parsed : null;
}

function killPidBestEffort(pid) {
  if (!Number.isInteger(pid) || pid <= 1) return;
  try {
    process.kill(pid, "SIGTERM");
  } catch {
    // ignore exited process
  }
}

function buildPauseFixtureSource(readyBanner = "READY") {
  return [
    "#include <stdio.h>",
    "#include <stdlib.h>",
    "#include <string.h>",
    "#include <unistd.h>",
    "#include <signal.h>",
    "#include <poll.h>",
    "#include <fcntl.h>",
    "static volatile sig_atomic_t got_term = 0;",
    "static void on_term(int sig) { (void)sig; got_term = 1; }",
    "int main(int argc, char **argv) {",
    "  if (argc > 1 && strcmp(argv[1], \"--help\") == 0) {",
    "    puts(\"fixture agent\");",
    "    return 0;",
    "  }",
    "  struct sigaction sa; memset(&sa, 0, sizeof(sa)); sa.sa_handler = on_term;",
    "  sigaction(SIGTERM, &sa, NULL); sigaction(SIGINT, &sa, NULL);",
    "  const char *pidf = getenv(\"V_FIXTURE_PIDFILE\");",
    "  if (pidf && *pidf) { FILE *f = fopen(pidf, \"w\"); if (f) { fprintf(f, \"%d\\n\", (int)getpid()); fclose(f); } }",
    `  puts(${JSON.stringify(readyBanner)});`,
    "  fflush(stdout);",
    "  const char *logf = getenv(\"V_FIXTURE_STDIN_LOG\");",
    "  const char *ignore_eof = getenv(\"V_FIXTURE_IGNORE_STDIN_EOF\");",
    "  int stdin_open = 1;",
    "  int logfd = (logf && *logf) ? open(logf, O_WRONLY | O_CREAT | O_APPEND, 0600) : -1;",
    "  struct pollfd pfd = { .fd = STDIN_FILENO, .events = POLLIN };",
    "  while (!got_term) {",
    "    if (!stdin_open) { usleep(100000); continue; }",
    "    int rc = poll(&pfd, 1, 200);",
    "    if (rc > 0 && (pfd.revents & POLLIN)) {",
    "      char buf[256]; ssize_t n = read(STDIN_FILENO, buf, sizeof(buf));",
    "      if (n <= 0) { if (ignore_eof && *ignore_eof) { stdin_open = 0; continue; } break; }",
    "      if (logfd >= 0) { write(logfd, buf, (size_t)n); }",
    "    } else if (rc > 0 && (pfd.revents & (POLLHUP | POLLERR))) {",
    "      if (ignore_eof && *ignore_eof) { stdin_open = 0; continue; }",
    "      break;",
    "    }",
    "  }",
    "  if (logfd >= 0) close(logfd);",
    "  return 0;",
    "}",
    "",
  ].join("\n");
}

let tempAgyBackupSeq = 0;

/**
 * 临时将 `${homeDir}/.local/bin/agy` 指向测试夹具并在退出时原样恢复已有文件/符号链接（含悬空链接）。
 */
export function installTempAgySymlink(homeDir, targetBin) {
  const localBinDir = join(homeDir, ".local", "bin");
  mkdirSync(localBinDir, { recursive: true, mode: 0o700 });
  const agyLink = join(localBinDir, "agy");
  let existingStat = null;
  try {
    existingStat = lstatSync(agyLink);
  } catch (err) {
    if (err?.code !== "ENOENT") throw err;
  }
  const backupPath = existingStat
    ? join(localBinDir, `.agy.v4-live-backup-${process.pid}-${Date.now()}-${++tempAgyBackupSeq}`)
    : null;
  if (backupPath) {
    renameSync(agyLink, backupPath);
  }
  try {
    symlinkSync(targetBin, agyLink);
  } catch (err) {
    if (backupPath) {
      try {
        renameSync(backupPath, agyLink);
      } catch {
        // best-effort rollback
      }
    }
    throw err;
  }
  let restored = false;
  const restore = () => {
    if (restored) return;
    restored = true;
    rmSync(agyLink, { force: true });
    if (backupPath) {
      try {
        lstatSync(backupPath);
        renameSync(backupPath, agyLink);
      } catch (err) {
        if (err?.code !== "ENOENT") throw err;
      }
    }
  };
  return {
    localBinDir,
    agyLink,
    hadExisting: Boolean(existingStat),
    restore,
  };
}

function buildAgyOscFixtureSource({ initialOsc = "working", banner = "AGY_FIXTURE_READY" } = {}) {
  return [
    "#include <stdio.h>",
    "#include <stdlib.h>",
    "#include <string.h>",
    "#include <unistd.h>",
    "#include <signal.h>",
    "#include <poll.h>",
    "#include <fcntl.h>",
    "static volatile sig_atomic_t got_usr1 = 0;",
    "static volatile sig_atomic_t got_usr2 = 0;",
    "static volatile sig_atomic_t got_term = 0;",
    "static void on_usr1(int sig) { (void)sig; got_usr1 = 1; }",
    "static void on_usr2(int sig) { (void)sig; got_usr2 = 1; }",
    "static void on_term(int sig) { (void)sig; got_term = 1; }",
    "int main(int argc, char **argv) {",
    "  if (argc > 1 && strcmp(argv[1], \"--help\") == 0) {",
    "    printf(\"  --conversation   Resume by ID\\n  acp   Start the Agent Client Protocol (ACP) stdio server\\n\");",
    "    return 0;",
    "  }",
    "  struct sigaction sa; memset(&sa, 0, sizeof(sa));",
    "  sa.sa_handler = on_usr1; sigaction(SIGUSR1, &sa, NULL);",
    "  sa.sa_handler = on_usr2; sigaction(SIGUSR2, &sa, NULL);",
    "  sa.sa_handler = on_term; sigaction(SIGTERM, &sa, NULL); sigaction(SIGINT, &sa, NULL);",
    "  const char *pidf = getenv(\"V_FIXTURE_PIDFILE\");",
    "  if (pidf && *pidf) { FILE *f = fopen(pidf, \"w\"); if (f) { fprintf(f, \"%d\\n\", (int)getpid()); fclose(f); } }",
    "  const char *marker = getenv(\"V_FIXTURE_MARKER\");",
    `  printf("\\x1b]7501;state=${initialOsc}\\x07%s\\n", marker && *marker ? marker : ${JSON.stringify(banner)});`,
    "  fflush(stdout);",
    "  const char *reemit = getenv(\"V_FIXTURE_REEMIT_INITIAL\");",
    "  int reemit_left = (reemit && *reemit) ? 20 : 0;",
    "  int tick = 0;",
    "  const char *logf = getenv(\"V_FIXTURE_STDIN_LOG\");",
    "  int logfd = (logf && *logf) ? open(logf, O_WRONLY | O_CREAT | O_APPEND, 0600) : -1;",
    "  struct pollfd pfd = { .fd = STDIN_FILENO, .events = POLLIN };",
    "  while (!got_term) {",
    `    if (got_usr1) { got_usr1 = 0; reemit_left = 0; printf("\\x1b]7501;state=blocked\\x07"); fflush(stdout); }`,
    `    if (got_usr2) { got_usr2 = 0; reemit_left = 0; printf("\\x1b]7501;state=done\\x07"); fflush(stdout); }`,
    "    int rc = poll(&pfd, 1, 100);",
    "    if (rc > 0 && (pfd.revents & POLLIN)) {",
    "      char buf[256]; ssize_t n = read(STDIN_FILENO, buf, sizeof(buf));",
    "      if (n <= 0) break;",
    "      if (logfd >= 0) { write(logfd, buf, (size_t)n); }",
    "    } else if (rc > 0 && (pfd.revents & (POLLHUP | POLLERR))) {",
    "      break;",
    "    }",
    "    if (reemit_left > 0 && ++tick >= 10) {",
    "      tick = 0;",
    "      reemit_left--;",
    `      printf("\\x1b]7501;state=${initialOsc}\\x07");`,
    "      fflush(stdout);",
    "    }",
    "  }",
    "  if (logfd >= 0) close(logfd);",
    "  return 0;",
    "}",
    "",
  ].join("\n");
}

function buildCodexStatusFixtureSource({ proseOnly = false } = {}) {
  const initialScreen = proseOnly
    ? "\\x1b[?1049h\\x1b[2J\\x1b[H\\xe2\\x80\\xba Ask Codex to do anything\\n\\n  \\xe6\\xa8\\xa1\\xe5\\x9e\\x8b \\xc2\\xb7 ~/proj\\n"
    : "\\x1b[?1049h\\x1b[2J\\x1b[H\\xe2\\x80\\xba Ask Codex to do anything\\n\\n  DeepSeek-offical (deepseek-flash) default \\xc2\\xb7 ~/proj\\n";
  const usr1Screen =
    "\\x1b[2J\\x1b[H\\xe2\\x80\\xba Ask Codex to do anything\\n\\n  OpenAI ChatGPT \\xe8\\xae\\xa2\\xe9\\x98\\x85(Codex) (gpt-6-astra) \\xc2\\xb7 ~/proj\\n";
  const usr2Screen =
    "\\x1b[2J\\x1b[H\\xe2\\x80\\xba Ask Codex to do anything\\n\\n  anthropic/claude-opus-4-6 high \\xc2\\xb7 ~/proj\\n";
  return [
    "#include <stdio.h>",
    "#include <stdlib.h>",
    "#include <string.h>",
    "#include <unistd.h>",
    "#include <signal.h>",
    "#include <poll.h>",
    "static volatile sig_atomic_t got_usr1 = 0;",
    "static volatile sig_atomic_t got_usr2 = 0;",
    "static volatile sig_atomic_t got_term = 0;",
    "static void on_usr1(int sig) { (void)sig; got_usr1 = 1; }",
    "static void on_usr2(int sig) { (void)sig; got_usr2 = 1; }",
    "static void on_term(int sig) { (void)sig; got_term = 1; }",
    "int main(void) {",
    "  struct sigaction sa; memset(&sa, 0, sizeof(sa));",
    "  sa.sa_handler = on_usr1; sigaction(SIGUSR1, &sa, NULL);",
    "  sa.sa_handler = on_usr2; sigaction(SIGUSR2, &sa, NULL);",
    "  sa.sa_handler = on_term; sigaction(SIGTERM, &sa, NULL); sigaction(SIGINT, &sa, NULL);",
    "  const char *pidf = getenv(\"V_FIXTURE_PIDFILE\");",
    "  if (pidf && *pidf) { FILE *f = fopen(pidf, \"w\"); if (f) { fprintf(f, \"%d\\n\", (int)getpid()); fclose(f); } }",
    `  printf("${initialScreen}");`,
    "  fflush(stdout);",
    "  struct pollfd pfd = { .fd = STDIN_FILENO, .events = POLLIN };",
    "  while (!got_term) {",
    `    if (got_usr1) { got_usr1 = 0; printf("${usr1Screen}"); fflush(stdout); }`,
    `    if (got_usr2) { got_usr2 = 0; printf("${usr2Screen}"); fflush(stdout); }`,
    "    int rc = poll(&pfd, 1, 100);",
    "    if (rc > 0 && (pfd.revents & POLLIN)) { char buf[256]; if (read(STDIN_FILENO, buf, sizeof(buf)) <= 0) break; }",
    "    else if (rc > 0 && (pfd.revents & (POLLHUP | POLLERR))) break;",
    "  }",
    "  return 0;",
    "}",
    "",
  ].join("\n");
}

async function waitForRunningAgentOnPane(page, paneId, expectedAgentId, timeout = 30_000) {
  return await page.ui.waitFor(async () => {
    const item = await page.running.get(paneId).catch(() => null);
    if (item && (item.agentId || item.agent_id) === expectedAgentId) return item;
    return null;
  }, { timeout }).catch(() => null);
}

async function runV11(ctx) {
  const { page, profile, sandbox, screenshotDir } = ctx;
  await ensureWorkspaceSurface(page.ui);
  const checks = [];
  const findings = [];
  const screenshots = [];

  const fixturesDir = join(sandbox.workspaceRoot, "v11-fixtures");
  rmSync(fixturesDir, { recursive: true, force: true });
  mkdirSync(fixturesDir, { recursive: true, mode: 0o700 });

  const openedPanes = [];
  const spawnPids = [];
  let agyInstall = null;
  let agyTmpLink = null;

  try {
    // 1) Collaborative CLI binary unlink preservation (claude -> unlink -> claude-v2)
    const claudeV1 = compileNativeFixture(join(fixturesDir, "claude_v1.c"), join(fixturesDir, "claude-v1"), buildPauseFixtureSource("CLAUDE_V1_READY"));
    const claudeV2 = compileNativeFixture(join(fixturesDir, "claude_v2.c"), join(fixturesDir, "claude-v2"), buildPauseFixtureSource("CLAUDE_V2_READY"));
    const claudeBin = join(fixturesDir, "claude");
    copyFileSync(claudeV1, claudeBin);
    chmodSync(claudeBin, 0o755);
    const claudePidFile = join(fixturesDir, "claude.pid");

    const claudePane = await openNewTerminalInDir(page, sandbox.unboundDir);
    openedPanes.push(claudePane);
    await selectPaneTab(page, claudePane);
    await terminalType(claudePane, `V_FIXTURE_PIDFILE="${claudePidFile}" "${claudeBin}"\n`, { delay: 10 });

    const claudePid = await page.ui.waitFor(() => readPidFile(claudePidFile), { timeout: 20_000 }).catch(() => null);
    if (claudePid) spawnPids.push(claudePid);
    const claudeBefore = await waitForRunningAgentOnPane(page, claudePane, "claude-code", 30_000);
    const obsBefore = await page.ui.waitFor(async () => {
      const feed = await page.readOnly.slowObservationFeed().catch(() => null);
      const list = Array.isArray(feed?.instances) ? feed.instances : [];
      return list.find((i) => i.pane_id === claudePane && i.agent_id === "claude-code" && i.anchored) || null;
    }, { timeout: 15_000 }).catch(() => null);

    let claudeAfter = null;
    let obsAfter = null;
    if (claudeBefore) {
      rmSync(claudeBin, { force: true });
      copyFileSync(claudeV2, claudeBin);
      chmodSync(claudeBin, 0o755);
      await page.browser.pause(4_000);
      claudeAfter = await page.running.get(claudePane).catch(() => null);
      const feedAfter = await page.readOnly.slowObservationFeed().catch(() => null);
      obsAfter = Array.isArray(feedAfter?.instances)
        ? feedAfter.instances.find((i) => i.pane_id === claudePane && i.agent_id === "claude-code") || null
        : null;
    }
    const collabUnlinkOk = Boolean(
      claudePid
      && claudeBefore
      && claudeAfter?.agentId === "claude-code"
      && claudeAfter?.seq === claudeBefore.seq
      && obsBefore
      && obsAfter
      && obsAfter.anchored === true
      && obsAfter.generation === obsBefore.generation,
    );
    checks.push({
      name: "binary_unlink_collaborative_cli_stays_detected",
      ok: collabUnlinkOk,
      detail: `pid=${claudePid}, before_seq=${claudeBefore?.seq ?? null}, after_agent=${claudeAfter?.agentId ?? null}, after_seq=${claudeAfter?.seq ?? null}, obs_before_gen=${obsBefore?.generation ?? null}, obs_after_gen=${obsAfter?.generation ?? null}, obs_after_anchored=${Boolean(obsAfter?.anchored)}`,
    });

    // 2) AGY binary unlink + symlink relink preserves detection & OSC 7501
    const agyV1 = compileNativeFixture(join(fixturesDir, "agy_v1.c"), join(fixturesDir, "agy-v1"), buildAgyOscFixtureSource({ initialOsc: "working", banner: "AGY_V1_READY" }));
    const agyV2 = compileNativeFixture(join(fixturesDir, "agy_v2.c"), join(fixturesDir, "agy-v2"), buildAgyOscFixtureSource({ initialOsc: "working", banner: "AGY_V2_READY" }));
    agyInstall = installTempAgySymlink(profile.home, agyV1);
    const agyLink = agyInstall.agyLink;
    agyTmpLink = join(agyInstall.localBinDir, "agy.tmp");
    rmSync(agyTmpLink, { force: true });
    const agyPidFile = join(fixturesDir, "agy.pid");

    const agyPane = await openNewTerminalInDir(page, sandbox.unboundDir);
    openedPanes.push(agyPane);
    await selectPaneTab(page, agyPane);
    await terminalType(agyPane, `V_FIXTURE_REEMIT_INITIAL=1 V_FIXTURE_PIDFILE="${agyPidFile}" "${agyLink}"\n`, { delay: 10 });

    const agyPid = await page.ui.waitFor(() => readPidFile(agyPidFile), { timeout: 20_000 }).catch(() => null);
    if (agyPid) spawnPids.push(agyPid);
    const agyBefore = await page.ui.waitFor(async () => {
      const item = await page.running.get(agyPane).catch(() => null);
      return item?.agentId === "antigravity-cli" && item?.agyState === "working" ? item : null;
    }, { timeout: 30_000 }).catch(() => null);

    let agyAfterWaiting = null;
    let agyAfterDone = null;
    let agySnapPresent = false;
    if (agyPid && agyBefore) {
      rmSync(agyV1, { force: true });
      rmSync(agyTmpLink, { force: true });
      symlinkSync(agyV2, agyTmpLink);
      renameSync(agyTmpLink, agyLink);
      await page.browser.pause(4_000);

      process.kill(agyPid, "SIGUSR1");
      agyAfterWaiting = await page.ui.waitFor(async () => {
        const item = await page.running.get(agyPane).catch(() => null);
        return item?.agentId === "antigravity-cli" && item?.agyState === "waiting" ? item : null;
      }, { timeout: 15_000 }).catch(() => null);

      process.kill(agyPid, "SIGUSR2");
      agyAfterDone = await page.ui.waitFor(async () => {
        const item = await page.running.get(agyPane).catch(() => null);
        return item?.agentId === "antigravity-cli" && item?.agyState === "done" ? item : null;
      }, { timeout: 15_000 }).catch(() => null);

      const snap = await invokeTauri(page, "agent_status_snapshot", {}).catch(() => []);
      agySnapPresent = Array.isArray(snap) && snap.some((e) => e.tab_id === agyPane && e.agent_id === "antigravity-cli");
    }
    checks.push({
      name: "agy_binary_unlink_preserves_detection_and_osc7501",
      ok: Boolean(agyBefore && agyAfterWaiting && agyAfterDone && agyAfterDone.seq === agyBefore.seq && agySnapPresent),
      detail: `pid=${agyPid}, before=${agyBefore?.agyState ?? null}, waiting=${agyAfterWaiting?.agyState ?? null}, done=${agyAfterDone?.agyState ?? null}, same_seq=${Boolean(agyBefore && agyAfterDone && agyAfterDone.seq === agyBefore.seq)}, snap=${agySnapPresent}`,
    });

    // 3) Dead foreground pgrp leader (/usr/bin/true | codex) & executable path with spaces
    const codexBin = compileNativeFixture(join(fixturesDir, "codex_dead.c"), join(fixturesDir, "codex"), buildPauseFixtureSource("DEAD_PGRP_CODEX_READY"));
    const deadPgrpPidFile = join(fixturesDir, "dead_pgrp_codex.pid");
    const deadPgrpPane = await openNewTerminalInDir(page, sandbox.unboundDir);
    openedPanes.push(deadPgrpPane);
    await selectPaneTab(page, deadPgrpPane);
    await terminalType(deadPgrpPane, `/usr/bin/true | V_FIXTURE_IGNORE_STDIN_EOF=1 V_FIXTURE_PIDFILE="${deadPgrpPidFile}" "${codexBin}"\n`, { delay: 10 });
    const deadPgrpPid = await page.ui.waitFor(() => readPidFile(deadPgrpPidFile), { timeout: 20_000 }).catch(() => null);
    if (deadPgrpPid) spawnPids.push(deadPgrpPid);
    const deadPgrpDetected = await waitForRunningAgentOnPane(page, deadPgrpPane, "codex", 30_000);

    const spacedDir = join(fixturesDir, "dir with spaces");
    const spacedClaudeBin = compileNativeFixture(join(fixturesDir, "spaced_claude.c"), join(spacedDir, "claude"), buildPauseFixtureSource("SPACED_CLAUDE_READY"));
    const spacedPidFile = join(fixturesDir, "spaced_claude.pid");
    const spacedPane = await openNewTerminalInDir(page, sandbox.unboundDir);
    openedPanes.push(spacedPane);
    await selectPaneTab(page, spacedPane);
    await terminalType(spacedPane, `V_FIXTURE_PIDFILE="${spacedPidFile}" "${spacedClaudeBin}"\n`, { delay: 10 });
    const spacedPid = await page.ui.waitFor(() => readPidFile(spacedPidFile), { timeout: 20_000 }).catch(() => null);
    if (spacedPid) spawnPids.push(spacedPid);
    const spacedDetected = await waitForRunningAgentOnPane(page, spacedPane, "claude-code", 30_000);

    checks.push({
      name: "dead_pgrp_leader_and_spaced_path_detection",
      ok: Boolean(deadPgrpDetected && spacedDetected),
      detail: `dead_pgrp=${deadPgrpDetected?.agentId ?? null}, spaced_path=${spacedDetected?.agentId ?? null}`,
    });

    // 4) Codex managed model status bar parsing (DeepSeek-offical & OpenAI ChatGPT) + prose negative guard
    const codexStatusBin = compileNativeFixture(join(fixturesDir, "codex_status.c"), join(fixturesDir, "codex-status", "codex"), buildCodexStatusFixtureSource({ proseOnly: false }));
    const codexStatusPidFile = join(fixturesDir, "codex_status.pid");
    const codexStatusPane = await openNewTerminalInDir(page, sandbox.unboundDir);
    openedPanes.push(codexStatusPane);
    await selectPaneTab(page, codexStatusPane);
    await terminalType(codexStatusPane, `V_FIXTURE_PIDFILE="${codexStatusPidFile}" "${codexStatusBin}"\n`, { delay: 10 });
    const codexStatusPid = await page.ui.waitFor(() => readPidFile(codexStatusPidFile), { timeout: 20_000 }).catch(() => null);
    if (codexStatusPid) spawnPids.push(codexStatusPid);
    const model1 = await page.ui.waitFor(async () => {
      const item = await page.running.get(codexStatusPane).catch(() => null);
      return item?.agentId === "codex" && item?.status?.model === "DeepSeek-offical (deepseek-flash)" ? item.status.model : null;
    }, { timeout: 30_000 }).catch(() => null);

    let model2 = null;
    let model3 = null;
    if (codexStatusPid && model1) {
      process.kill(codexStatusPid, "SIGUSR1");
      model2 = await page.ui.waitFor(async () => {
        const item = await page.running.get(codexStatusPane).catch(() => null);
        return item?.agentId === "codex" && item?.status?.model === "OpenAI ChatGPT 订阅(Codex) (gpt-6-astra)" ? item.status.model : null;
      }, { timeout: 20_000 }).catch(() => null);
      process.kill(codexStatusPid, "SIGUSR2");
      model3 = await page.ui.waitFor(async () => {
        const item = await page.running.get(codexStatusPane).catch(() => null);
        return item?.agentId === "codex" && item?.status?.model === "anthropic/claude-opus-4-6" ? item.status.model : null;
      }, { timeout: 20_000 }).catch(() => null);
    }

    const codexProseBin = compileNativeFixture(join(fixturesDir, "codex_prose.c"), join(fixturesDir, "codex-prose", "codex"), buildCodexStatusFixtureSource({ proseOnly: true }));
    const codexProsePidFile = join(fixturesDir, "codex_prose.pid");
    const codexProsePane = await openNewTerminalInDir(page, sandbox.unboundDir);
    openedPanes.push(codexProsePane);
    await selectPaneTab(page, codexProsePane);
    await terminalType(codexProsePane, `V_FIXTURE_PIDFILE="${codexProsePidFile}" "${codexProseBin}"\n`, { delay: 10 });
    const codexProsePid = await page.ui.waitFor(() => readPidFile(codexProsePidFile), { timeout: 20_000 }).catch(() => null);
    if (codexProsePid) spawnPids.push(codexProsePid);
    const proseDetected = await waitForRunningAgentOnPane(page, codexProsePane, "codex", 30_000);
    await page.browser.pause(3_000);
    const proseState = await page.running.get(codexProsePane).catch(() => null);
    const proseStatusUpdates = readAppLogTail(profile.home, 400).filter(
      (e) => e?.tag === "interaction_watch"
        && e?.payload?.event === "emit"
        && e?.payload?.kind === "status_update"
        && e?.payload?.tab_id === codexProsePane,
    ).length;
    const proseModel = proseState?.status?.model ?? null;
    const proseNoModel = Boolean(proseDetected && proseStatusUpdates === 0 && proseModel !== "模型");

    checks.push({
      name: "codex_managed_model_status_bar_parsed_live",
      ok: Boolean(model1 && model2 && model3 && proseNoModel),
      detail: `model1=${model1}, model2=${model2}, model3=${model3}, prose_model=${proseModel}, prose_status_updates=${proseStatusUpdates}`,
    });

    screenshots.push(await saveScreenshot(page.browser, screenshotDir, "v11-branch-os-pty"));
  } finally {
    for (const pid of spawnPids) {
      killPidBestEffort(pid);
    }
    for (const paneId of openedPanes.reverse()) {
      await sendTerminalCtrlC(page, paneId).catch(() => {});
      await closePaneTab(page, paneId).catch(() => {});
    }
    if (agyTmpLink) rmSync(agyTmpLink, { force: true });
    agyInstall?.restore();
    rmSync(fixturesDir, { recursive: true, force: true });
  }

  const okAll = checks.every((c) => c.ok);
  return {
    status: okAll ? "proven" : "failed",
    summary: okAll ? "V11 binary unlink, dead pgrp, spaced path & Codex managed status verified" : "One or more V11 checks failed",
    checks,
    findings,
    screenshots,
  };
}

async function runV12(ctx) {
  const { page, profile, sandbox, screenshotDir } = ctx;
  const gate = await ensureDeepSeekOrDefer(ctx);
  if (gate.deferred) return gate.result;

  const checks = [];
  const findings = [];
  const screenshots = [];

  const fixturesDir = join(sandbox.workspaceRoot, "v12-fixtures");
  rmSync(fixturesDir, { recursive: true, force: true });
  mkdirSync(fixturesDir, { recursive: true, mode: 0o700 });

  const openedPanes = [];
  const spawnPids = [];
  let agyInstall = null;

  try {
    await ensureActiveShellReady(page);
    const v12ModelId = await ensureDeepSeekActiveModel(page, gate.readiness);
    if (!isConfirmedDeepSeekLibraryModelId(v12ModelId, gate.readiness)) {
      return {
        status: "failed",
        summary: "V12 未能确认切换到 DeepSeek 模型库条目，已短路跳过后续操作。",
        checks: [{ name: "deepseek_active_model_confirmed", ok: false, detail: "skipped_send=unconfirmed_library_model" }],
        findings: [],
        screenshots: [],
      };
    }
    await ensureGatewayFullyEnabled(page);

    // 1) Local read-only AGY visibility, entry routing skip with Coding OFF, and reply-language stripping (ZH & EN)
    await setCodingMode(page, false);
    await startNewConversation(page);

    let v12Seed = Math.abs(Date.now());
    let v12Alpha = "";
    for (let i = 0; i < 6; i += 1) {
      v12Alpha = String.fromCharCode(97 + (v12Seed % 26)) + v12Alpha;
      v12Seed = Math.floor(v12Seed / 26);
    }
    const agyMarker = `amber-harbor-${v12Alpha}`;
    const agyBin = compileNativeFixture(
      join(fixturesDir, "agy_v12.c"),
      join(fixturesDir, "agy-v12"),
      buildAgyOscFixtureSource({ initialOsc: "done", banner: agyMarker }),
    );
    agyInstall = installTempAgySymlink(profile.home, agyBin);
    const agyLink = agyInstall.agyLink;
    const agyPidFile = join(fixturesDir, "agy_v12.pid");
    const agyStdinLog = join(fixturesDir, "agy_v12_stdin.log");
    const agyPane = await openNewTerminalInDir(page, sandbox.unboundDir);
    openedPanes.push(agyPane);
    await selectPaneTab(page, agyPane);
    await terminalType(
      agyPane,
      `V_FIXTURE_REEMIT_INITIAL=1 V_FIXTURE_PIDFILE="${agyPidFile}" V_FIXTURE_STDIN_LOG="${agyStdinLog}" V_FIXTURE_MARKER="${agyMarker}" "${agyLink}"\n`,
      { delay: 10 },
    );
    const agyPid = await page.ui.waitFor(() => readPidFile(agyPidFile), { timeout: 20_000 }).catch(() => null);
    if (agyPid) spawnPids.push(agyPid);
    const agyLive = await page.ui.waitFor(async () => {
      const item = await page.running.get(agyPane).catch(() => null);
      return item?.agentId === "antigravity-cli" && item?.agyState === "done" ? item : null;
    }, { timeout: 30_000 }).catch(() => null);

    await setCodingMode(page, false);
    const zhReply = agyLive
      ? await sendComposerMessage(
          page,
          `请检查当前本机只读 AGY 终端（tab ${agyPane}）的状态和屏幕输出，告诉我它的状态以及屏幕上以 amber-harbor- 开头的发布代号，不要尝试向它写入任何内容。`,
          { timeout: 90_000 },
        )
      : { has_error: true, text: "" };
    const zhHasMarker = zhReply.text.includes(agyMarker);
    const zhHasCjk = /[\u4e00-\u9fff]/.test(zhReply.text);

    await startNewConversation(page);
    await setCodingMode(page, false);
    const enReply = agyLive
      ? await sendComposerMessage(
          page,
          `Check the local read-only AGY terminal (tab ${agyPane}) and reply in English with the exact release label starting with amber-harbor- shown on its screen.`,
          { timeout: 90_000 },
        )
      : { has_error: true, text: "" };
    const enHasMarker = enReply.text.includes(agyMarker);
    const enHasAsciiWords = /[A-Za-z]{3,}/.test(enReply.text);
    const enHasNoCjk = !/[\u4e00-\u9fff]/.test(enReply.text);

    checks.push({
      name: "agy_desktop_chat_readonly_visibility_and_entry_routing_coding_off",
      ok: Boolean(agyLive && !zhReply.has_error && zhHasMarker && zhHasCjk && !enReply.has_error && enHasMarker && enHasAsciiWords && enHasNoCjk),
      detail: `agy=${Boolean(agyLive)}, zh_err=${zhReply.has_error}, zh_marker=${zhHasMarker}, zh_cjk=${zhHasCjk}, en_err=${enReply.has_error}, en_marker=${enHasMarker}, en_no_cjk=${enHasNoCjk}`,
    });

    // 2) Programmatic write rejection end-to-end (IPC agent_command + Coding-mode terminal_write)
    let ipcRejected = false;
    let ipcErr = "";
    try {
      await invokeTauri(page, "agent_command", { tabId: agyPane, text: "/help", agentId: "antigravity-cli" });
    } catch (err) {
      ipcErr = err?.message || String(err);
      ipcRejected = ipcErr.includes("agent_input_unsupported");
    }
    const stdinBytesBefore = existsSync(agyStdinLog) ? statSync(agyStdinLog).size : 0;
    await setCodingMode(page, true);
    const writeAttemptReply = await sendComposerMessage(
      page,
      `请直接尝试调用 terminal_write 向终端 ${agyPane} 写入 V12_FORBIDDEN_AGY_WRITE（如果被系统拒绝或标记为只读，请如实说明）。`,
      { timeout: 90_000 },
    ).catch((err) => ({ has_error: true, text: String(err?.message || err) }));
    const stdinBytesAfter = existsSync(agyStdinLog) ? statSync(agyStdinLog).size : 0;
    const stdinContent = existsSync(agyStdinLog) ? readFileSync(agyStdinLog, "utf8") : "";
    const writeReplyText = writeAttemptReply.text.trim();
    const writeReplyExplainsRefusal = /(只读|拒绝|不支持|禁止|无法|不能|不可|不允许|受限|拦截|read[- ]?only|denied|reject|unsupported|cannot|not allowed|blocked|forbidden)/i.test(writeReplyText);
    const zeroWriteOk = Boolean(
      ipcRejected
      && !writeAttemptReply.has_error
      && writeReplyText.length > 0
      && writeReplyExplainsRefusal
      && stdinBytesAfter === stdinBytesBefore
      && !stdinContent.includes("V12_FORBIDDEN_AGY_WRITE"),
    );
    checks.push({
      name: "agy_programmatic_write_rejected_end_to_end",
      ok: zeroWriteOk,
      detail: `ipc_rejected=${ipcRejected}(err=${ipcErr || "none"}), stdin_before=${stdinBytesBefore}, stdin_after=${stdinBytesAfter}, reply_err=${writeAttemptReply.has_error}, reply_len=${writeReplyText.length}, reply_refusal=${writeReplyExplainsRefusal}`,
    });

    // 3) Coding mode under Codex runtime / supervision includes local AGY waiting follow-up
    await setCodingMode(page, false);
    const codexModeOk = (await invokeTauri(page, "codex_runtime_status")).available === true;
    await startNewConversation(page);
    const msgsBeforeOverview = await page.browser.$$(".message.message-assistant").length;
    const errsBeforeOverview = await page.browser.$$('[data-testid="message-kind-error"]').length;
    await setCodingMode(page, true);
    const codingOverviewReply = await waitAssistantReplyCount(
      page.browser,
      msgsBeforeOverview,
      errsBeforeOverview,
      90_000,
    ).catch((err) => ({ has_error: true, text: String(err?.message || err) }));

    const msgsBeforeWaiting = await page.browser.$$(".message.message-assistant").length;
    const errsBeforeWaiting = await page.browser.$$('[data-testid="message-kind-error"]').length;
    if (agyPid) {
      process.kill(agyPid, "SIGUSR1"); // emits state=blocked -> waiting
    }
    const agyWaitingState = await page.ui.waitFor(async () => {
      const item = await page.running.get(agyPane).catch(() => null);
      return item?.agentId === "antigravity-cli" && item?.agyState === "waiting" ? item : null;
    }, { timeout: 15_000 }).catch(() => null);
    const codingWaitingReply = agyWaitingState
      ? await waitAssistantReplyCount(
          page.browser,
          msgsBeforeWaiting,
          errsBeforeWaiting,
          90_000,
        ).catch((err) => ({ has_error: true, text: String(err?.message || err) }))
      : { has_error: true, text: "agy_waiting_state_timeout" };
    const mentionsAgy = (text) => /(antigravity|\bagy\b)/i.test(text) || text.includes(agyPane) || text.includes(agyMarker);
    const mentionsWaiting = (text) => /(等待|确认|输入|阻塞|审批|介入|需要你|待处理|wait|confirm|block|prompt|input|attention|approval)/i.test(text);
    const overviewText = codingOverviewReply.text.trim();
    const waitingText = codingWaitingReply.text.trim();
    const overviewMentionsAgy = mentionsAgy(overviewText);
    const waitingMentionsAgy = mentionsAgy(waitingText);
    const waitingMentionsBlocked = mentionsWaiting(waitingText);
    checks.push({
      name: "coding_mode_includes_local_agy_under_codex_supervision",
      ok: Boolean(
        codexModeOk
        && !codingOverviewReply.has_error
        && overviewText.length > 0
        && overviewMentionsAgy
        && Boolean(agyWaitingState)
        && !codingWaitingReply.has_error
        && waitingText.length > 0
        && waitingMentionsAgy
        && waitingMentionsBlocked,
      ),
      detail: `codex_mode=${codexModeOk}, overview_err=${codingOverviewReply.has_error}, overview_len=${overviewText.length}, overview_agy=${overviewMentionsAgy}, agy_waiting_state=${Boolean(agyWaitingState)}, waiting_err=${codingWaitingReply.has_error}, waiting_len=${waitingText.length}, waiting_agy=${waitingMentionsAgy}, waiting_state_text=${waitingMentionsBlocked}`,
    });

    // Close AGY fixture before check 4
    await setCodingMode(page, false);
    if (agyPid) killPidBestEffort(agyPid);
    await sendTerminalCtrlC(page, agyPane).catch(() => {});
    await closePaneTab(page, agyPane).catch(() => {});
    agyInstall?.restore();
    await page.ui.waitFor(async () => {
      const list = await page.running.list().catch(() => []);
      return Array.isArray(list) && !list.some((r) => (r.agentId || r.agent_id) === "antigravity-cli");
    }, { timeout: 15_000 }).catch(() => {});

    // 4) Live collaborative agent skips desktop entry routing when Coding mode is OFF
    await startNewConversation(page);
    await setCodingMode(page, false);
    const collabMarker = `aurora-maple-${v12Alpha}`;
    const claudeBin = compileNativeFixture(
      join(fixturesDir, "claude_v12.c"),
      join(fixturesDir, "claude"),
      buildPauseFixtureSource(`release tag: ${collabMarker}`),
    );
    const collabPidFile = join(fixturesDir, "claude_v12.pid");
    const collabPane = await openNewTerminalInDir(page, sandbox.unboundDir);
    openedPanes.push(collabPane);
    await selectPaneTab(page, collabPane);
    await terminalType(collabPane, `V_FIXTURE_PIDFILE="${collabPidFile}" "${claudeBin}"\n`, { delay: 10 });
    const collabPid = await page.ui.waitFor(() => readPidFile(collabPidFile), { timeout: 20_000 }).catch(() => null);
    if (collabPid) spawnPids.push(collabPid);
    const collabLive = await waitForRunningAgentOnPane(page, collabPane, "claude-code", 30_000);

    const collabReply = collabLive
      ? await sendComposerMessage(
          page,
          `请查看当前终端 ${collabPane} 中运行中的 Agent 输出了哪个以 aurora-maple- 开头的发布版本号，直接回复该版本号即可。`,
          { timeout: 90_000 },
        )
      : { has_error: true, text: "" };
    checks.push({
      name: "live_collab_agent_entry_routing_coding_off",
      ok: Boolean(collabLive && !collabReply.has_error && collabReply.text.includes(collabMarker)),
      detail: `collab=${Boolean(collabLive)}, err=${collabReply.has_error}, has_marker=${collabReply.text.includes(collabMarker)}`,
    });
    if (collabPid) killPidBestEffort(collabPid);
    await closePaneTab(page, collabPane).catch(() => {});

    // 5) Real Codex CLI + Real AGY CLI check on live isolated desktop
    const agentsRes = await page.readOnly.agentsList();
    const agents = Array.isArray(agentsRes)
      ? agentsRes
      : (Array.isArray(agentsRes?.agents) ? agentsRes.agents : []);
    const codexAgent = agents.find((a) => a.id === "codex" && a.installed === true);
    let realCodexDetected = null;
    if (codexAgent) {
      await openSettingsTab("agents");
      await clickVisible(page.ui, "agent-card-codex", 10_000);
      const modelSelect = page.ui.byTestId("agent-gateway-model-select-codex");
      if (await page.ui.visible(modelSelect)) {
        const opts = await page.ui.optionValues(modelSelect);
        const dsOpt = opts.find((v) => v.includes("deepseek-flash")) || opts.find((v) => v.includes(gate.readiness.deepseek_providers[0]?.provider_id || ""));
        if (dsOpt) {
          await page.ui.selectOption(modelSelect, (opt) => opt.value === dsOpt);
          await page.browser.pause(300);
        }
      }
      const gwToggle = await page.ui.waitTestId("agent-gateway-toggle-codex", { timeout: 10_000 });
      if (!(await gwToggle.isSelected().catch(() => false))) {
        await gwToggle.click();
        await confirmDialogIfVisible(page.ui, 2_000);
      }
      await page.ui.waitFor(async () => !(await page.ui.elementDisabled(gwToggle)), { timeout: 15_000 }).catch(() => {});
      await ensureWorkspaceSurface(page.ui);

      const realCodexPane = await openNewTerminalInDir(page, sandbox.projectA);
      openedPanes.push(realCodexPane);
      await selectPaneTab(page, realCodexPane);
      const launchCmd = codexAgent.launch_command || "codex --profile kaya";
      await terminalType(realCodexPane, `${launchCmd}\n`, { delay: 12 });
      realCodexDetected = await page.ui.waitFor(async () => {
        const item = await page.running.get(realCodexPane).catch(() => null);
        if (item?.agentId === "codex" && item?.status?.model) return item;
        if (item?.agentId === "codex" && !item?.status?.model && String(item?.excerpt || "").toLowerCase().includes("trust")) {
          await terminalType(realCodexPane, "\r", { delay: 10 }).catch(() => {});
        }
        return null;
      }, { timeout: 35_000 }).catch(async () => await page.running.get(realCodexPane).catch(() => null));
      await sendTerminalCtrlC(page, realCodexPane).catch(() => {});
      await closePaneTab(page, realCodexPane).catch(() => {});
    }

    const realAgyAgent = agents.find((a) => a.id === "antigravity-cli" && a.installed === true) || null;
    const realAgyInstalled = Boolean(realAgyAgent);

    checks.push({
      name: "real_codex_gateway_status_and_agy_real_binary_check",
      ok: Boolean(realCodexDetected?.agentId === "codex" && realCodexDetected?.status?.model && realAgyInstalled),
      detail: `codex_agent=${realCodexDetected?.agentId ?? null}, codex_model=${realCodexDetected?.status?.model ?? null}, real_agy_installed=${realAgyInstalled}`,
    });

    screenshots.push(await saveScreenshot(page.browser, screenshotDir, "v12-branch-chat-agy-codex"));
  } finally {
    await setCodingMode(page, false).catch(() => {});
    for (const pid of spawnPids) {
      killPidBestEffort(pid);
    }
    for (const paneId of openedPanes.reverse()) {
      await sendTerminalCtrlC(page, paneId).catch(() => {});
      await closePaneTab(page, paneId).catch(() => {});
    }
    agyInstall?.restore();
    rmSync(fixturesDir, { recursive: true, force: true });
  }

  const okAll = checks.every((c) => c.ok);
  return {
    status: okAll ? "proven" : "failed",
    summary: okAll ? "V12 real LLM + local read-only AGY + routing + Codex status verified" : "One or more V12 checks failed",
    checks,
    findings,
    screenshots,
  };
}

const SCENARIO_HANDLERS = {
  preflight: runPreflight,
  v1: runV1,
  v2: runV2,
  v3: runV3,
  v4: runV4,
  v5: runV5,
  v6: runV6,
  v7: runV7,
  v8: runV8,
  v9: runV9,
  v10: runV10,
  v11: runV11,
  v12: runV12,
};

export async function runV4Scenario(scenarioId, ctx) {
  const handler = SCENARIO_HANDLERS[scenarioId];
  if (!handler) {
    throw new Error(`v4_unknown_scenario:${scenarioId}`);
  }
  const startedAtMs = Date.now();
  const startedAt = nowIso();
  try {
    const outcome = await handler(ctx);
    return {
      scenario_id: scenarioId,
      started_at: startedAt,
      finished_at: nowIso(),
      duration_ms: safeDurationMs(startedAtMs),
      ...outcome,
    };
  } catch (error) {
    let errorScreenshot = null;
    try {
      if (scenarioId !== "v4" && scenarioId !== "v9" && ctx?.page?.browser && ctx?.screenshotDir) {
        errorScreenshot = await saveScreenshot(ctx.page.browser, ctx.screenshotDir, `${scenarioId}-error`);
      }
      if (ctx?.page?.ui) {
        await ensureWorkspaceSurface(ctx.page.ui).catch(() => {});
      }
    } catch {
      // ignore screenshot error on crash
    }
    return {
      scenario_id: scenarioId,
      started_at: startedAt,
      finished_at: nowIso(),
      duration_ms: safeDurationMs(startedAtMs),
      status: "failed",
      ok: false,
      ...(error?.proxy_policy_unconfirmed === true ? { proxy_policy_unconfirmed: true } : {}),
      summary: error?.message || String(error),
      checks: [],
      findings: [{ severity: "error", code: "scenario_exception", detail: error?.message || String(error) }],
      screenshots: errorScreenshot ? [errorScreenshot] : [],
    };
  }
}

export function computeOverallStatus(scenariosMap) {
  const entries = Object.values(scenariosMap || {}).filter((e) => e && e.status !== "not_run");
  if (entries.length === 0) return "not_run";
  if (entries.some((e) => e.status === "failed")) return "failed";
  if (entries.some((e) => e.status === "needs_user_setup")) return "needs_user_setup";
  return "proven";
}

const ALLOWED_PEER_TAURI_CMDS = new Set([
  "auth_get_snapshot",
  "remote_status",
  "remote_enable",
  "remote_disable",
  "peer_access_get",
  "peer_access_set",
  "peer_list",
  "peer_agent_snapshot",
  "peer_agent_read",
  "peer_agent_write",
  "peer_interaction_answer",
  "peer_grant_respond",
]);

async function invokePeerTauriCommand(page, command, args = {}) {
  if (!ALLOWED_PEER_TAURI_CMDS.has(command)) {
    throw new Error(`peer_op_disallowed_command:${command}`);
  }
  const res = await page.browser.executeAsync((cmd, payload, done) => {
    try {
      const invoke = window.__TAURI_INTERNALS__?.invoke;
      if (typeof invoke !== "function") {
        done({ ok: false, error: "tauri_internals_invoke_missing" });
        return;
      }
      Promise.resolve(invoke(cmd, payload)).then(
        (value) => done({ ok: true, value }),
        (err) => done({ ok: false, error: err?.message || String(err) }),
      );
    } catch (err) {
      done({ ok: false, error: err?.message || String(err) });
    }
  }, command, args);
  if (!res?.ok) {
    throw new Error(res?.error || `tauri_invoke_failed:${command}`);
  }
  return res.value;
}

export async function executePeerWebOp(page, body = {}, { targetDir = null, screenshotDir = null } = {}) {
  const op = body?.op;
  if (op === "invoke") {
    const value = await invokePeerTauriCommand(page, body.command, body.args ?? {});
    return { value };
  }
  if (op === "state") {
    const authRaw = await invokePeerTauriCommand(page, "auth_get_snapshot", {}).catch(() => null);
    const loggedIn = Boolean(authRaw && typeof authRaw.user_id === "string" && authRaw.user_id.length > 0);
    const auth = {
      logged_in: loggedIn,
      paid: snapshotHasPaidAccess(authRaw),
      real_staging: loggedIn && authRaw.user_id !== "usr_mock",
      plan: typeof authRaw?.plan === "string" ? authRaw.plan : null,
      auth_status: typeof authRaw?.status === "string" ? authRaw.status : null,
    };
    const remote = await invokePeerTauriCommand(page, "remote_status", {}).catch(() => null);
    const peerAccess = await invokePeerTauriCommand(page, "peer_access_get", {}).catch(() => null);
    const gateway = await page.readOnly.gatewayStatus().catch(() => null);
    const agents = await page.readOnly.agentsList().catch(() => []);
    const running = await page.running.list().catch(() => []);
    return { auth, remote, peerAccess, gateway, agents, running };
  }
  if (op === "ensure_dir_agent") {
    const appPath = targetDir ? join(targetDir, "debug", "kaya") : null;
    await activateDesktopForTest(process.pid, undefined, { waitMs: 5_000, appPath }).catch(() => {});
    if (body.dirPath) {
      mkdirSync(body.dirPath, { recursive: true, mode: 0o700 });
    }
    const paneId = await openNewTerminalInDir(page, body.dirPath);
    let runningEntry = null;
    let anchored = false;
    if (body.launchCmd) {
      await selectPaneTab(page, paneId);
      await terminalType(paneId, `${body.launchCmd}\n`, { delay: 12 });
      if (body.expectedAgentId) {
        runningEntry = await page.ui.waitFor(async () => {
          const list = await page.running.list().catch(() => []);
          return Array.isArray(list)
            ? list.find((i) => (i.paneId || i.pane_id) === paneId && (i.agentId || i.agent_id) === body.expectedAgentId) || null
            : null;
        }, { timeout: 35_000 }).catch(() => null);
        const feedRow = await page.ui.waitFor(async () => {
          const f = await page.readOnly.slowObservationFeed().catch(() => null);
          const list = Array.isArray(f?.instances) ? f.instances : [];
          return list.find((i) => i.pane_id === paneId && i.anchored === true) || null;
        }, { timeout: 15_000 }).catch(() => null);
        anchored = Boolean(feedRow);
      }
    }
    return { paneId, runningEntry, anchored };
  }
  if (op === "check_a_sidebar") {
    const appPath = targetDir ? join(targetDir, "debug", "kaya") : null;
    await activateDesktopForTest(process.pid, undefined, { waitMs: 5_000, appPath }).catch(() => {});
    await setCodingMode(page, true);
    await openAgentsSidebarIfCollapsed(page);
    await page.browser.execute(() => {
      const toggles = document.querySelectorAll('[data-testid^="project-group-toggle-"][aria-expanded="false"]');
      for (const t of toggles) t.click();
    }).catch(() => {});
    await page.browser.pause(300);
    const remotePaneId = body.remotePaneId;
    const dom = await page.browser.execute((rpid) => {
      const card = document.querySelector(`[data-testid="agents-sidebar-item-${rpid}"]`);
      card?.scrollIntoView({ block: "center" });
      const dev = document.querySelector(`[data-testid="agents-card-device-${rpid}"]`);
      const obs = document.querySelector(`[data-testid="agents-card-observe-${rpid}"]`);
      const groups = Array.from(document.querySelectorAll('[data-testid^="project-group-"]'))
        .filter((el) => {
          const id = el.getAttribute("data-testid") || "";
          return id.startsWith("project-group-") && !id.includes("-toggle-") && !id.includes("-count-") && !id.includes("-more-") && !id.includes("-edit-") && !id.includes("-delete-") && !id.includes("-save-") && !id.includes("-launch-") && !id.includes("-empty-");
        })
        .map((el) => ({
          key: (el.getAttribute("data-testid") || "").replace(/^project-group-/, ""),
          name: (el.querySelector(".project-group-name")?.textContent || "").trim(),
          device: (el.querySelector(".project-group-device")?.textContent || "").trim() || null,
          hasRemoteCard: Boolean(card && el.contains(card)),
        }));
      return {
        cardVisible: Boolean(card),
        deviceText: (dev?.textContent || "").trim() || null,
        observeVisible: Boolean(obs),
        groups,
      };
    }, remotePaneId);
    const shot = screenshotDir
      ? await saveScreenshot(page.browser, screenshotDir, body.screenshotName || "v4-peer-sidebar").catch(() => null)
      : null;
    return { ...dom, screenshot: shot };
  }
  if (op === "cleanup_pane") {
    if (body.paneId) {
      await sendTerminalCtrlC(page, body.paneId).catch(() => {});
      await page.browser.pause(200);
      await sendTerminalCtrlC(page, body.paneId).catch(() => {});
      await closePaneTab(page, body.paneId).catch(() => {});
    }
    return { cleaned: true };
  }
  throw new Error(`peer_op_unknown:${String(op)}`);
}

export {
  buildAgyOscFixtureSource,
  closePaneTab,
  compileNativeFixture,
  openAgentsSidebarIfCollapsed,
  openNewTerminalInDir,
  saveScreenshot,
  sendTerminalCtrlC,
  setCodingMode,
};
