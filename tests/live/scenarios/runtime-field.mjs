// Task 6H: 运行时字段场景的**agent 无关**共用件(页面侧)。
//
// 这些 helper 原来住在 `kimi.mjs` 里(它们本来就跟具体 agent 无关):
// 登录 seam、fixture provider、workspace tab、实例配置弹窗的真实控件提交、
// 字段候选的纯函数选择。Task 6H 要加 Codex 的 model 垂直切片,再复制一份
// 会让两处实现漂移 —— 所以抽到这里,`kimi.mjs` 与 `codex.mjs` 各自 import。
//
// 页面职责红线(与 kimi.mjs 同款):
//   - 只做真实 UI setup 与真实控件提交,不做证据裁决;
//   - 不读本次运行的 HOME(那由 Node 侧 supervisor 做),不读 token;
//   - 不起子进程;不算 verdict。
import { ui, readOnly, running, snapshotHasPaidAccess, openSettingsTab, activePaneId, paneCwd, terminalType } from "../webdriver-page.mjs";
import { loginViaPasteToken } from "./boot.mjs";
import {
  TERMINAL_INPUT_REJECTED,
  TERMINAL_INPUT_UNOBSERVED,
  TERMINAL_INPUT_UNOBSERVED_THROTTLED,
  primeWriteLogCursor,
  readTerminalWriteState,
  waitTerminalWriteSettled,
} from "./terminal-write-log.mjs";
import { join } from "node:path";

export const PROVIDER_NAME = "isolated mock";
export const MODEL_DEFAULT = "live-a";
export const MODEL_TARGET = "live-b";
// 思考档位:与 Rust THINKING_EFFORT_WORDS 同序;目标集合必须同时含基线与
// 目标档(本场景 low/medium/high/xhigh,xhigh 是 kimi 2.5.0 已取证档)。
const REQUIRED_EFFORTS = ["low", "medium", "high", "xhigh"];

// —— 目标选择(纯函数;可回归)——
//
// 三条纪律(Task 6G):
//
// 1. 目标必须落在**生产弹窗给出的候选集合**里 —— 那是「数据层闭集 ∩
//    当前模型有效集合」的生产投影(thinking 还要再过当前模型的档位
//    能力)。候选集合**读不到** = **读失败**(`read_only_failed`),不是
//    「目标不在闭集」—— 读失败与闭集判定必须分开(独立审查 N1);
// 2. 目标 == 当轮真实基线 = **无变化提交**:前向场景换一个候选集合里
//    别的值(确定性、生产顺序);**返回场景不替换** —— 返回的目标就是
//    「要恢复的那个值」,替换成别的档等于没返回 → 固定码、零写入;
// 3. 请求目标不在候选集合 = **数据层明确证明目标不在闭集** →
//    `verify_target_not_in_closed_set`(unsupported 语义,零写入),
//    **不猜替换档**。
export function selectFieldTarget({ requested, baseline, options, allowSubstitute = true }) {
  const candidates = (Array.isArray(options) ? options : [])
    .filter((value) => typeof value === "string" && value.length > 0);
  if (candidates.length === 0) throw new Error("read_only_failed");
  if (!candidates.includes(requested)) throw new Error("verify_target_not_in_closed_set");
  if (requested !== baseline) return requested;
  if (!allowSubstitute) throw new Error("verify_no_change_target");
  const substitute = candidates.find((value) => value !== baseline);
  if (!substitute) throw new Error("verify_no_change_target");
  return substitute;
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// —— 新鲜原生状态读取(目标逐字匹配;null = 观测不到)——
//
// 只看**生产只读投影**给出的状态值(状态栏解析 / 已核验事实 / 绑定兜底),
// 不用命令回显、不用历史 transcript。观测到稳定值但不是目标 → false;
// 始终观测不到该段 → null(读不到 ≠ 不在闭集)。
export async function readApplied(paneId, field, matches, { signal }) {
  const start = Date.now();
  let lastValue;
  let lastChange = Date.now();
  for (;;) {
    if (signal.aborted) throw new DOMException("aborted", "AbortError");
    const status = (await running.get(paneId))?.status ?? null;
    const value = status?.[field];
    if (matches(value)) return { applied: true };
    if (value !== lastValue) { lastValue = value; lastChange = Date.now(); }
    // 变更窗口要覆盖**真实 apply 时长**:原生 apply(开 picker → 定位行 →
    // Alt+S → 重开核验)实测 ~12s,8s 的「无变化即放弃」会在 apply 还在
    // 跑的时候就把字段判成未生效。
    if (Date.now() - lastChange >= 30_000 || Date.now() - start > 90_000) {
      // 观测到稳定值但不等目标 → false;始终观测不到该段 → null。
      return { applied: typeof value === "string" ? false : null };
    }
    await sleep(300);
  }
}

// —— 1) mock 登录(idempotent:已 paid 直接过)——
export async function ensurePaidLogin(ctx) {
  const snap = await readOnly.authSnapshot().catch(() => null);
  if (snapshotHasPaidAccess(snap)) return;
  await loginViaPasteToken({ signal: ctx.signal });
}

// —— 2) fixture provider:live-a(绑定模型)+ live-b(模型字段目标),都声明
//    思考能力并带 low/medium/high/xhigh 档位 —— kimi 配置投影由此拿到
//    support_efforts,footer 才渲染 thinking 段。已满足则零 UI 操作。
function findFixtureProvider(lib) {
  return (Array.isArray(lib) ? lib : []).find(
    (p) =>
      typeof p?.chat?.base_url === "string" &&
      p.chat.base_url.includes("127.0.0.1:") &&
      (p.models ?? []).some((m) => m.id === MODEL_DEFAULT),
  );
}

function modelReady(m) {
  if (!m) return false;
  return (
    m.enabled !== false &&
    (m.thinking === true || m.effective_thinking === true) &&
    REQUIRED_EFFORTS.every((e) => (m.thinking_efforts ?? []).includes(e))
  );
}

export function fixtureModelIds(total) {
  // 显式契约:数量必须是 ≥2 的整数。旧实现 `Array.from({length: total - 2})`
  // 会把 1 / 2.5 / "20" 静默折成 2 条 —— 20 模型的验收条件被悄悄缩回 2 条
  // 却仍然「绿」。宁可显式拒绝,也不返回错误条数。
  if (!Number.isInteger(total) || total < 2) {
    throw new Error("verify_fixture_model_count_invalid");
  }
  // I-1:目录 / `/v1/models` 按 **alias 排序**,picker 与网关目录都吃这个
  // 顺序。filler 必须排在 `live-a` 与 `live-b` **之间**(`live-a-…`),否则
  // `live-b` 会是第二个、目标永远在首屏 —— 数组顺序不能代替目录证据。
  return [
    MODEL_DEFAULT,
    ...Array.from({ length: total - 2 }, (_, index) => `live-a-filler-${String(index + 1).padStart(2, "0")}`),
    MODEL_TARGET,
  ];
}

// fixture 的模型数量由 **supervisor 显式注入**(`ctx.fixtureModelCount`),
// 页面对它只做形状校验 —— 四家 Agent 共用同一条件,任何一家都不能靠自己
// 的默认值悄悄把 20 模型缩回 2 条,也不会因为「别家先建好了库」而漂移。
export function fixtureModelCount(ctx) {
  const count = ctx?.fixtureModelCount;
  if (!Number.isInteger(count) || count < 2) {
    throw new Error("verify_fixture_model_count_invalid");
  }
  return count;
}

export async function ensureFixtureProvider(ctx) {
  const { signal, fixtureOrigin, fixtureApiKey } = ctx;
  const requiredModels = fixtureModelIds(fixtureModelCount(ctx));
  // 目录顺序断言的有界等待(默认 30s;测试可注入更小的值)。
  const catalogTimeout = Number.isInteger(ctx?.fixtureCatalogTimeoutMs) && ctx.fixtureCatalogTimeoutMs > 0
    ? ctx.fixtureCatalogTimeoutMs
    : 30_000;
  const lib = await readOnly.modelLibraryList().catch(() => []);
  const existing = findFixtureProvider(lib);
  const ready = requiredModels.every((id) => modelReady(existing?.models?.find((m) => m.id === id)));
  if (existing && ready && (existing.name || "") === PROVIDER_NAME) {
    // 基线已满足(幂等,重复场景零写入)—— 但**目录顺序**仍要复核:
    // 库「20 条都 ready」不等于排序后的 picker 里目标在末尾。
    await assertFixtureCatalogOrder(ctx, existing.id, requiredModels, { timeout: catalogTimeout });
    return;
  }

  await openSettingsTab("models", { signal });
  if (existing) {
    await ui.openProviderEditor(existing.id, { signal });
  } else {
    // 新增 Custom provider(与 gateway 场景同一真实 UI 路径)。
    await ui.clickFirstVisibleTestId(["settings-profile-add", "settings-profile-add-mobile"], { signal });
    await ui.waitTestId("settings-preset-picker", { signal });
    await ui.fillTestId("settings-preset-search", "Custom", { signal });
    await ui.clickTestId("settings-preset-item-custom", { signal });
    const baseUrl = await ui.fillTestId("settings-base-url", `${fixtureOrigin}/v1`, { signal });
    if (baseUrl.value !== `${fixtureOrigin}/v1`) throw new Error("base_url_fill_mismatch");
    await ui.fillTestId("settings-api-key", fixtureApiKey, { signal });
    const anthropicToggle = await ui.waitTestId("settings-anthropic-enabled", { signal });
    if (!(await anthropicToggle.getProperty("checked"))) await anthropicToggle.click();
    await ui.fillTestId("settings-anthropic-base-url", `${fixtureOrigin}`, { signal });
    const openaiToggle = await ui.waitTestId("settings-openai-enabled", { signal });
    if (!(await openaiToggle.getProperty("checked"))) await openaiToggle.click();
    await ui.fillTestId("settings-openai-base-url", `${fixtureOrigin}/v1`, { signal });
    const wire = await ui.waitTestId("settings-openai-wire", { signal });
    await ui.selectOption(wire, (o) => o.value === "both");
  }
  // 显示名 = 状态栏完整行锚点的 provider 名,固定下来(A/B/C 同口径)。
  await ui.fillTestId("settings-profile-name", PROVIDER_NAME, { signal });
  for (const modelId of requiredModels) await ensureModelRow(ctx, modelId);
  await ui.clickTestId("settings-detail-save", { signal });
  // 保存落定:库回读必须看到两行就绪(编辑路径 activeModelId 可能不变,
  // 不能用 localStorage 锚点)。
  let providerId = null;
  await ui.waitFor(async () => {
    const lib2 = await readOnly.modelLibraryList().catch(() => null);
    const p = findFixtureProvider(lib2 ?? []);
    providerId = typeof p?.id === "string" ? p.id : null;
    return p && requiredModels.every((id) => modelReady(p.models.find((m) => m.id === id)))
      ? true : null;
  }, { signal, timeout: 30_000 });
  await assertFixtureCatalogOrder(ctx, providerId, requiredModels, { timeout: catalogTimeout });
}

// —— 目录顺序证据(I-1,2026-11-17 独立审查)——
//
// 「20 模型 / 目标在首屏外」只能由**排序后的目录投影**证明;fixture 数组
// 顺序、库文件里的 models 数组顺序都不算。`/v1/models` 与 picker 按 alias
// 排序,网关状态目录按 (provider_id, model_id) 排序 —— filler 命名
// (`live-a-filler-NN`)让两种排序一致,这里同时断言:
//   - 该 provider 的行**恰好**是期望序列(20 或 2,逐字、逐序);
//   - 按 alias 排序后的序列也一致(目标 `live-b` 在最后)。
// 读失败保持 `read_only_failed`(现场不可读 ≠ 顺序不符);顺序不成立是
// 固定的验收失败 `verify_fixture_catalog_order`,绝不假绿。
export const FIXTURE_CATALOG_ORDER_INVALID = "verify_fixture_catalog_order";

export async function assertFixtureCatalogOrder(ctx, providerId, expectedModels, { timeout = 30_000 } = {}) {
  const { signal } = ctx;
  if (typeof providerId !== "string" || providerId.length === 0) {
    throw new Error("read_only_failed");
  }
  await ui.waitFor(async () => {
    let gw;
    try {
      gw = await readOnly.gatewayStatus();
    } catch {
      throw new Error("read_only_failed");
    }
    if (!gw || !Array.isArray(gw.catalog)) throw new Error("read_only_failed");
    const rows = gw.catalog.filter((row) => row && row.provider_id === providerId);
    const byModelId = rows.map((row) => row.model_id);
    const byAlias = [...rows]
      // 与网关 `advertised_rows` 的 `sort_by(alias.cmp)` 同口径:按码点比较,
      // 不用 locale 排序(避免不同 ICU 版本给出不同顺序)。
      .sort((a, b) => (String(a.alias) < String(b.alias) ? -1 : String(a.alias) > String(b.alias) ? 1 : 0))
      .map((row) => row.model_id);
    const matches = (ids) =>
      ids.length === expectedModels.length
      && ids.every((id, index) => id === expectedModels[index]);
    return matches(byModelId) && matches(byAlias) ? true : null;
  }, { signal, timeout }).catch((error) => {
    if (error?.message === "wait_for_timeout") {
      throw new Error(FIXTURE_CATALOG_ORDER_INVALID);
    }
    throw error;
  });
}

// 在 provider 详情草稿里保证某 model 行存在且声明思考 + 档位齐全。
async function ensureModelRow(ctx, modelId) {
  const { signal } = ctx;
  await ui.waitTestId("settings-model-id-0", { signal, timeout: 15_000 }); // 详情草稿加载
  let idx = -1;
  for (let i = 0; i < 32; i++) {
    const input = ui.byTestId(`settings-model-id-${i}`);
    if (!(await ui.visible(input))) break;
    if ((await input.getValue()) === modelId) { idx = i; break; }
  }
  if (idx < 0) {
    await ui.clickTestId("settings-model-add", { signal });
    // 新行是草稿里第一个空 id 的可见行。
    for (let i = 0; i < 32; i++) {
      const input = ui.byTestId(`settings-model-id-${i}`);
      if (!(await ui.visible(input))) break;
      if ((await input.getValue()) === "") { idx = i; break; }
    }
  }
  if (idx < 0) throw new Error("wait_for_timeout:settings-model-add");
  await ui.fillTestId(`settings-model-id-${idx}`, modelId, { signal });
  const enabled = await ui.waitTestId(`settings-model-enabled-${idx}`, { signal });
  if (!(await enabled.getProperty("checked"))) await enabled.click();
  const thinking = await ui.waitTestId(`settings-model-thinking-${idx}`, { signal });
  if (!(await thinking.getProperty("checked"))) await thinking.click();
  // 档位 chips 只在思考能力勾选后渲染;逐词保证 aria-pressed。
  for (const word of REQUIRED_EFFORTS) {
    const chip = await ui.waitTestId(`settings-model-effort-${idx}-${word}`, { signal });
    if ((await chip.getAttribute("aria-pressed")) !== "true") await chip.click();
  }
}

// —— 工作目录准备:新建一个落在运行 HOME 的 shell tab ——
//
// 隔离 PTY 的 seatbelt 只读白名单含系统目录 / install_roots / 运行 HOME,
// **不含 checkout**;agent(node 启动)启动即 uv_cwd,目录不可读会静默退出
// (实测:error: failed to start shell: EPERM ... uv_cwd)。所以 agent tab
// 必须落在 $HOME(运行 HOME,沙箱可读可写)—— 真实用户路径:新建 shell tab,
// cd ~,再从 tab-strip 启动 agent(新 tab 继承活动 tab 的 cwd)。
//
// Task 6J(claude):cwd == HOME 时 claude 的信任弹窗**每次必现**(二进制
// 原文:home 目录的信任从不被记录)—— claude 的 agent tab 落在
// `ctx.workspaceCwd`(supervisor 预置的 `<runHome>/work`,信任记录按
// realpath 预置在 `.claude/.claude.json`);kimi / codex 仍走 `cd ~`。
export async function prepareWorkspaceTab(ctx) {
  const { signal } = ctx;
  const targetCwd = ctx.workspaceCwd ?? ctx.runHome;
  const readActivePane = async () => {
    try {
      return {id: await activePaneId()};
    } catch (error) {
      if (error?.message === "read_only_failed" && error.probeStage === "webdriver_return") return null;
      throw error;
    }
  };
  await ui.closeSettings();
  await ui.waitFor(async () => (await ui.browser.$$('[data-testid^="settings-tab-"]')).length === 0 ? true : null, { signal, timeout: 10_000 });
  const {id: before} = await ui.waitForStep(readActivePane, { signal, timeout: 30_000, code: "workspace-before-pane" });
  await ui.clickTestId("tab-strip-new", { signal, timeout: 30_000 });
  const paneId = await ui.waitForStep(async () => {
    const id = (await readActivePane())?.id;
    return id && id !== before ? id : null;
  }, { signal, timeout: 30_000, code: "workspace-pane" });
  await ui.waitForStep(async () => {
    const ready = await readOnly.paneSessionReady(paneId).catch(() => false);
    return ready === true ? true : null;
  }, { signal, timeout: ctx.sessionTimeoutMs ?? 30_000, code: "workspace-pane-session" });
  await ui.waitForStep(async () => {
    const overlay = ui.browser.$(`textarea.terminal-overlay[data-pane-id="${paneId}"]`);
    return await ui.visible(overlay) ? overlay : null;
  }, { signal, timeout: 30_000, code: "workspace-overlay" });
  console.log(`[dev-verify] workspace_session_ready ${paneId}`);
  if (await paneCwd(paneId) !== targetCwd) {
    await terminalType(paneId, ctx.workspaceCwd ? `cd ${targetCwd}\n` : "cd ~\n", { signal });
    await ui.waitForStep(async () =>
      (await paneCwd(paneId)) === targetCwd ? true : null,
      { signal, timeout: ctx.cwdTimeoutMs ?? 30_000, code: "workspace-cwd" },
    );
  }
  console.log(`[dev-verify] workspace_cwd ${JSON.stringify({ cwd: await paneCwd(paneId), expected: targetCwd })}`);
  return paneId;
}

// —— tab-strip「+ ▾」agent 快速启动菜单的统一入口 ——
//
// 生产菜单(TabStrip.tsx)每次**打开**都会先清空列表并置 `agentsLoading`,
// 再异步调 `agents_list`(逐 agent `--version` 探测,实测秒级);菜单**关闭**
// 时 effect cleanup 递增 probeGeneration,作废在途结果。
//
// 所以「打开 → 立刻检查 → 关闭 → sleep 重试」永远等不到探测完成:真实 run
// `61e868ec7039` 的 codex-instances 就是这样 90s 看不到启动项。正确做法是
// **只打开一次并保持**,用有界等待直到真实启动项出现(与 Kimi 已修复的
// 路径同款);Claude / OpenCode 也统一到这里,避免三家各写一份。
export async function launchAgentFromMenu(ctx, agentId) {
  const { signal } = ctx;
  // 启动前置:先读**既有只读目录**(零正文)。未安装的 agent 在菜单里照常
  // 渲染,但生产点击走「打开安装页」分支 —— 不创建 tab / pane,场景只能白等
  // 90s(真实 run d8d9ebaf9dfd:claude 未安装 → wait_for_timeout:
  // claude-agent-pane,且没有任何 agents 启动日志 / pty 行)。用固定码快速
  // 失败,把「没装」与「启动失败」分开;目录读失败保持 read_only_failed
  // (读失败 ≠ 未安装)。
  let catalog;
  try {
    catalog = await readOnly.agentsList();
  } catch {
    throw new Error("read_only_failed");
  }
  const entry = (Array.isArray(catalog?.agents) ? catalog.agents : [])
    .find((agent) => agent?.id === agentId) ?? null;
  if (!entry) throw new Error("verify_agent_not_listed");
  if (entry.installed !== true) throw new Error("verify_agent_not_installed");
  if (entry.runtime_visible === false) throw new Error("verify_agent_not_runtime_visible");
  await ui.clickTestId("tab-strip-new-menu", { signal, timeout: 30_000 });
  // 关闭菜单会作废当前探测;保持菜单打开,等真实目标项出现(有界)。
  await ui.clickTestId(`tab-strip-launch-${agentId}`, { signal, timeout: 60_000 });
}

// Run only after the bound instances have started. Each turn submits one fixed
// synthetic prompt to the selected pane and observes just the new fixture calls.
export async function verifyLaunchRequests(ctx) {
  const { signal, fixtureObservations } = ctx;
  const agents = (await readOnly.agentsList())?.agents ?? [];
  const check = async (agentId, protocol) => {
    const entry = agents.find((a) => a.id === agentId);
    const binding = (await readOnly.modelLibraryOverview())?.bindings?.[agentId];
    const library = await readOnly.modelLibraryList();
    const provider = library.find((p) => p.id === binding?.provider_id);
    if (binding?.via_gateway !== true || binding.model_id !== MODEL_DEFAULT ||
        provider?.chat?.base_url !== `${ctx.fixtureOrigin}/v1` ||
        provider?.openai?.base_url !== `${ctx.fixtureOrigin}/v1`) {
      return { error: "verify_fixture_binding_missing" };
    }
    const target = (await running.list()).find((a) => a.agentId === agentId && !a.origin);
    if (!entry?.installed || !target || target.state !== "idle") return { error: "verify_agent_instance_missing" };
    const paneId = target.paneId;
    const panel = ui.browser.$(`[data-testid="terminal-panel"]:has(textarea[data-pane-id="${paneId}"])`);
    const tabId = await panel.getAttribute("data-tab-id");
    if (typeof tabId !== "string" || !/^[a-f0-9-]{36}$/.test(tabId)) return { error: "verify_agent_pane_mismatch" };
    await ui.browser.$(`.tab-strip-tab[data-tab-id="${tabId}"]`).click();
    await ui.waitForStep(async () => (await activePaneId()) === paneId, { signal, timeout: 10_000, code: "launch-request-pane" });
    const receipt = await ui.waitForStep(async () => {
      const element = ui.browser.$('.terminal-panel:not([hidden]) [data-testid="agent-launch-phase"]');
      if (!(await ui.visible(element))) return null;
      const value = await element.getAttribute("data-phase");
      return ["observed", "exited", "unconfirmed", "not_sent"].includes(value) ? value : null;
    }, { signal, timeout: 22_000, code: "agent-launch-phase" }).catch(() => null);
    await waitIdle(paneId, { signal, requireModel: true, code: "launch-request-idle" });
    const afterSeq = fixtureObservations().at(-1)?.seq ?? 0;
    await terminalType(paneId, "Reply with a greeting.\n", { signal, delay: 50 });
    const upstream = await ui.waitForStep(() => fixtureObservations().find((o) =>
      o.seq > afterSeq && o.protocol === protocol && o.alias === MODEL_DEFAULT && o.auth_matched === true && o.outcome === "ok"
    ) ?? null, { signal, timeout: 20_000, code: "first-fixture-request" }).catch(() => null);
    const version = permittedAgentVersion(entry.version);
    return { pane_id: paneId, pty_ready: await readOnly.paneSessionReady(paneId), watcher_idle_before_prompt: target.state === "idle",
      runtime_visible: entry.runtime_visible === true, launch_readiness: entry.launch_readiness === "ready" ? "ready" : null,
      version, menu_receipt: receipt, upstream_protocol: upstream?.protocol ?? null,
      upstream_model: upstream ? MODEL_DEFAULT : null, upstream_auth_matched: upstream?.auth_matched === true };
  };
  const records = [];
  for (const [agentId, protocol] of [["codex", "responses"], ["opencode", "chat_completions"]]) {
    records.push({ agent_id: agentId, ...await check(agentId, protocol) });
  }
  const observation_checks = await verifyObservationCompatibility(ctx, agents).catch(() => []);
  return { ok: records.every((r) => r.upstream_auth_matched && r.menu_receipt === "observed" && r.pty_ready), records, observation_checks };
}

async function verifyObservationCompatibility({ signal }, agents) {
  await openSettingsTab("agents", { signal });
  const result = [];
  for (const agent_id of ["codex", "kimi-code", "opencode"]) {
    const version = permittedAgentVersion(agents.find((a) => a.id === agent_id)?.version);
    await ui.clickTestId(`agent-card-${agent_id}`, { signal });
    const block = ui.byTestId(`agent-observation-${agent_id}`);
    const checkId = `agent-observation-check-${agent_id}`;
    let compatibility = null;
    try {
      const check = await ui.waitTestId(checkId, { signal, timeout: 15_000 });
      await check.click();
      compatibility = await ui.waitForStep(async () => {
        if (!(await ui.byTestId(checkId).isEnabled())) return null;
        const state = await block.getAttribute("data-compatibility");
        return ["experimental", "version_unverified", "version_unknown", "platform_unsupported", "agent_not_detected"].includes(state) ? state : null;
      }, { signal, timeout: 15_000, code: "observation-compatibility" });
    } catch { /* The start receipt is independent of the compatibility check. */ }
    result.push({ agent_id, version, compatibility });
    await ui.clickTestId("settings-detail-back", { signal });
  }
  return result;
}

export function permittedAgentVersion(value) {
  return typeof value === "string" && /^(?:v)?\d{1,4}\.\d{1,4}\.\d{1,4}$/.test(value) ? value : null;
}

// —— 保存后输入检查:终端仍然可写 ——
//
// 用户最初的症状就是「保存后往终端敲键没有反应」。
//
// 判据 = **写结算**(review C1):`input-diag` 写在调用 `writeToShell` 之前,
// 不能当写完成证据。这里只认两类结算之后的 pane 精确诊断
// (`terminal-write-log.mjs`,零正文):
//   - 正向:`input-settled`(writeToShell promise resolve 之后,DEV-only);
//   - 负向:同一 pane 的 `pty-write-failed`。
// 读不到正向证据 → `verify_terminal_input_unobserved`(fail-closed)。
// 没有拖尾 drain、没有 toast 基线:成功只由写结算决定。
// Backspace 走同一判据:它的写失败也会被抓到,不留未经观察的脏输入。
function positiveNumber(value) {
  return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : null;
}

export async function verifyTerminalInput(ctx, paneId) {
  const { signal } = ctx;
  const logsDir = typeof ctx.logsDir === "string" && ctx.logsDir.length > 0
    ? ctx.logsDir
    : join(ctx.runHome, ".kaya", "logs");
  const timeoutMs = positiveNumber(ctx.inputObserveTimeoutMs) ?? 15_000;
  await ui.clickTestId(`agents-sidebar-item-${paneId}`, { signal, timeout: 30_000 });
  await ui.waitForStep(async () => {
    const overlay = ui.browser.$(`textarea.terminal-overlay[data-pane-id="${paneId}"]`);
    return await ui.visible(overlay) ? true : null;
  }, { signal, timeout: 15_000, code: "terminal-overlay" });
  // 游标定位到当前 EOF:只统计「从这次敲键开始」新落的结算行。
  const cursor = primeWriteLogCursor(logsDir);
  const settle = async (before, step) => {
    try {
      await waitTerminalWriteSettled({
        logsDir,
        paneId,
        before,
        signal,
        timeoutMs,
        cursor,
      });
    } catch (error) {
      // 未观察到写结算:固定码 + 卡住的步骤(闭集),不并成笼统失败。
      if (error?.message === TERMINAL_INPUT_UNOBSERVED) {
        throw new Error(`${TERMINAL_INPUT_UNOBSERVED}:${step}`);
      }
      if (error?.message === TERMINAL_INPUT_UNOBSERVED_THROTTLED) {
        throw new Error(`${TERMINAL_INPUT_UNOBSERVED_THROTTLED}:${step}`);
      }
      if (error?.message === TERMINAL_INPUT_REJECTED) throw new Error(TERMINAL_INPUT_REJECTED);
      throw error;
    }
  };
  const typed = readTerminalWriteState(logsDir, paneId, { cursor });
  await terminalType(paneId, "x", { signal });
  await settle(typed, "typed");
  const removed = readTerminalWriteState(logsDir, paneId, { cursor });
  await ui.browser.performActions([{ type: "key", id: "keyboard", actions: [
    { type: "keyDown", value: "\uE003" },
    { type: "keyUp", value: "\uE003" },
  ] }]);
  await settle(removed, "backspace");
  console.log(`[dev-verify] terminal_input_settled ${JSON.stringify({ pane: paneId, checks: 2 })}`);
  // checks = 两次写结算(输入一次 + Backspace 一次);settlement 说明正向
  // 证据来自 `input-settled`(writeToShell 结算之后),不是 send 前诊断。
  return { checks: 2, settlement: "input-settled", rejected: false };
}

/**
 * 四家字段场景的唯一保存后输入检查入口。
 *
 * 只在**本次提交已生效**(`outcome=applied`)时做:error 相位可能已隔离
 * 写域,那是提交本身的失败证据,再敲一次会把 `applyFirstError` 顶掉。
 * 统一放在这里,避免四家各自写一份门禁(R5 契约测试按表断言)。
 */
export async function postSaveInputCheck(ctx, paneId, apply) {
  if (apply?.outcome !== "applied") return { skipped: "apply_not_applied" };
  return verifyTerminalInput(ctx, paneId);
}

export async function waitIdle(paneId, { signal, requireModel = false, code = "agent-idle" }) {
  const timeout = Number(process.env.KAYA_VERIFY_NATIVE_IDLE_TIMEOUT_MS) || 120_000;
  let previous = null;
  await ui.waitForStep(async () => {
    const a = await running.get(paneId);
    const summary = JSON.stringify({ state: a?.state ?? null, status: a?.status ?? null });
    if (summary !== previous) {
      console.log(`[dev-verify] native-wait ${summary}`);
      previous = summary;
    }
    if (!a || a.state !== "idle" || !a.status) return null;
    // 起会话有一段「Preparing」:idle 时状态栏可能还没有模型段。
    // 模型字段(以及 fresh-default 的默认态比对)要比的是**模型本身** ——
    // 状态栏里读不到模型就不能比,必须继续等,不能拿一个空状态当证据。
    if (requireModel && !(typeof a.status.model === "string" && a.status.model.length > 0)) {
      return null;
    }
    return a;
  }, { signal, timeout, code });
}

// —— 字段提交:AgentRuntimeConfigDialog 真实控件 → 生产待生效队列 ——
//
// 实例配置按钮住在 Agents 侧栏里,而侧栏**只在 coding 模式**下展开
// (AgentsSidebar:expanded = codingMode && open;非 coding 恒降级成 rail),
// 收起态(窄距浮层 / 持久化偏好收起)还要先点 rail。这两步都是生产 UI
// 的真实前置,不做就根本没有那个按钮(实测 wait_for_timeout:
// agent-runtime-config-open-<pane>)。
export async function ensureCodingMode(ctx) {
  const { signal } = ctx;
  const toggle = await ui.waitTestId("coding-mode-toggle", { signal, timeout: 30_000 });
  if ((await toggle.getAttribute("aria-pressed")) !== "true") {
    await toggle.click();
    await ui.waitForStep(async () => {
      const current = ui.byTestId("coding-mode-toggle");
      return (await current.getAttribute("aria-pressed")) === "true" ? true : null;
    }, { signal, timeout: 15_000, code: "coding-mode-armed" });
  }
}

export async function openAgentConfigDialog(ctx, paneId) {
  const { signal } = ctx;
  await ensureCodingMode(ctx);
  if (!(await ui.visible(ui.byTestId("agents-sidebar")))) {
    await ui.clickTestId("agents-sidebar-rail", { signal, timeout: 30_000 });
    await ui.waitForStep(async () => (await ui.visible(ui.byTestId("agents-sidebar"))) ? true : null,
      { signal, timeout: 15_000, code: "agents-sidebar-expanded" });
  }
  if (!(await ui.visible(ui.byTestId(`agent-runtime-config-open-${paneId}`)))) {
    await ui.clickTestId(`agents-card-more-${paneId}`, { signal, timeout: 30_000 });
  }
  try {
    await ui.clickTestId(`agent-runtime-config-open-${paneId}`, { signal, timeout: 30_000 });
  } catch (error) {
    const coding = await ui.byTestId("coding-mode-toggle").getAttribute("aria-pressed").catch(() => null);
    const sidebar = await ui.visible(ui.byTestId("agents-sidebar"));
    const target = await ui.visible(ui.byTestId(`agent-runtime-config-open-${paneId}`));
    console.log(`[dev-verify] config_entry_failure ${JSON.stringify({ coding, sidebar, target })}`);
    throw error;
  }
}

// 保存按钮为何不可用:弹窗自己的固定 testid 说清了(实例失效 / 陈旧 /
// 其它)。
//
// **陈旧原因**只把界面文案带回给 supervisor(页面不读文件、不做分类):supervisor
// 按 locale 文案映射成固定码,文案本身不进报告。
async function configSaveBlockReason(paneId) {
  if (await ui.visible(ui.byTestId(`agent-runtime-config-invalid-${paneId}`))) return "config-instance-invalid";
  const stale = ui.byTestId(`agent-runtime-config-stale-${paneId}`);
  if (await ui.visible(stale)) {
    let text = "";
    try { text = String(await stale.execute((node) => node.textContent ?? "") ?? "").trim(); } catch { text = ""; }
    return text ? `verify_stale_reason:${text}` : "config-stale";
  }
  return "config-save-disabled";
}

// 队列结算:生产队列记录删除 = 全部字段生效;error 相位 = 可见失败。
async function waitQueueSettled(paneId, { signal, timeout = 240_000 }) {
  return ui.waitForStep(async () => {
    const state = await running.configState(paneId);
    if (!state) return "applied";
    if (state.phase === "error") return "error";
    return null;
  }, { signal, timeout, interval: 500, code: "config-queue-settled" });
}

// 抛错路径也要带上**提交信息**(尝试次数 / 队列的固定错误码)——
// supervisor 侧的失败证据不能把它们丢成 null(独立审查 I1)。
async function attachApplyInfo(error, paneId, attempts) {
  let firstError = null;
  try {
    const state = await running.configState(paneId);
    if (state?.phase === "error" && typeof state.error === "string") firstError = state.error;
  } catch {
    // 队列读不到 → 不臆造错误码(缺省即缺省)。
  }
  if (error && typeof error === "object") {
    error.applyAttempts = attempts;
    error.applyFirstError = firstError;
  }
  return error;
}

/**
 * 字段提交(生产弹窗的真实控件 → 生产待生效队列)。
 *
 * **只提交一次,不重试**(独立审查 I1 / controller 裁决):场景能看到的
 * 失败码 `agent_runtime_verify_failed` 同时覆盖「写闸**零字节**拒写」与
 * 「**已写**但核验失败」—— 在没有零写入证据闸的前提下,再点一次生产的
 * 重试入口可能把一次**部分写入**拼成成功。所以 error 相位**直接返回真实
 * 失败证据**(结局 / 尝试次数 / 第一次的固定错误码),由人判断要不要重试。
 */
export async function applyField(ctx, paneId, field, choose) {
  const { signal } = ctx;
  const attempts = 1;
  try {
    await openAgentConfigDialog(ctx, paneId);
    const select = await ui.waitTestId(`agent-runtime-config-${field}-${paneId}`, { signal, timeout: 30_000 });
    // 生产弹窗在目录快照加载完成前渲染**空候选回退**(model select 还是
    // loading 禁用态;thinking/permission 不禁用,但只有 keepCurrent 一项)。
    // 先等候选真正就绪再读,否则会把 loading 读成「无候选 / 目标不在闭集」
    // (真实 run 87d344afc694:失败的 option 读取只有 keepCurrent 一项)。
    // 超时按原路径继续 —— 真正的空闭集仍由场景给出既定固定码,不在这里改判。
    try {
      await ui.waitForStep(
        async () => ((await ui.optionValues(select)).length > 0 ? true : null),
        { signal, timeout: 15_000, code: "config-options-ready" },
      );
    } catch (error) {
      if (error?.message !== "wait_for_timeout:config-options-ready") throw error;
    }
    await choose(select);
    const save = await ui.waitTestId(`agent-runtime-config-save-${paneId}`, { signal, timeout: 30_000 });
    await ui.waitForStep(async () => ((await ui.elementDisabled(save)) ? null : true),
      { signal, timeout: 30_000, code: "config-save-enabled" })
      .catch(async (error) => {
        if (error?.message !== "wait_for_timeout:config-save-enabled") throw error;
        throw new Error(await configSaveBlockReason(paneId));
      });
    await save.click();
    // 队列必须**先出现**再结算:「还没登记」不能当成「已生效」—— 真实
    // apply 要十几秒,过早判成 applied 会让场景在 apply 还在跑时就去读
    // 状态栏,读到的当然是旧值(实测:往返场景因此提前结束,把还在跑的
    // apply 留在半路)。
    const appeared = await ui.waitForStep(async () => {
      const state = await running.configState(paneId);
      return state ? true : null;
    }, { signal, timeout: 15_000, interval: 200, code: "config-queue-appeared" })
      .then(() => true)
      .catch(() => false);
    if (!appeared) throw new Error("verify_config_not_applied");
  } catch (error) {
    throw await attachApplyInfo(error, paneId, attempts);
  }
  const outcome = await waitQueueSettled(paneId, { signal });
  const state = outcome === "applied" ? null : await running.configState(paneId);
  const firstError = typeof state?.error === "string" ? state.error : null;
  return { outcome, attempts, firstError };
}

// —— credential-ready 目录(网关只读快照)——
//
// **读失败 ≠ 目标不在闭集**:网关目录读不出来是**现场不可读**(瞬时),
// 不能并成「没有这个目标」—— 那会让 supervisor 把一次读失败报成
// unsupported(独立审查 N1)。读失败保持 read_only_failed(→ not_proven);
// 只有**读成功**且目录里确实没有 credential-ready 的目标行,才允许
// unsupported。
export async function credentialReadyRows(ctx) {
  let gw;
  try {
    gw = await readOnly.gatewayStatus();
  } catch {
    throw new Error("read_only_failed");
  }
  if (!gw || !Array.isArray(gw.catalog)) throw new Error("read_only_failed");
  return gw.catalog.filter((r) => r && r.credential_ready === true);
}

// 目标别名(数据层结论):`kaya/<slug>` 来自 credential-ready 目录。
export async function aliasForModel(ctx, modelId) {
  const rows = await credentialReadyRows(ctx);
  const row = rows.find((r) => r.model_id === modelId);
  return typeof row?.alias === "string" && row.alias.length > 0 ? row.alias : null;
}
