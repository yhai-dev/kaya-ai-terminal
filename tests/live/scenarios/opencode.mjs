// Task 6L: opencode model 字段场景(页面) —— 真实模型库 → 网关绑定 → 两个真实
// opencode PTY → AgentRuntimeConfigDialog 真实控件提交 model 字段(生产待生效
// 队列)。页面职责红线(与 kimi.mjs / codex.mjs / claude.mjs 同款):
//   - 只做真实 UI setup(登录 seam / 模型库编辑 / 网关绑定 / 启动 agent)
//     与生产只读投影读取;
//   - A 上经**生产弹窗的真实控件**提交字段(不自由 invoke、不手改配置);
//   - 返回非敏感原始证据 { applied, secondInstanceBefore,
//     secondInstanceAfter, nativeEvidenceTypes, version };
//   - 不算 verdict、不碰配置、不读 token、不启动 C —— 那些全是 Node 侧。
//
// Task 6M:追加 thinking / Permission 两个字段(前向 + 返回):
//   - thinking 走生产 `Ctrl+T` variant 循环(提交与核验都在 Rust 生产适配器
//     `agent_runtime/opencode.rs`);当前 variant 由新鲜状态栏读取,没有已选
//     variant 时基线 = 「当前模型完整行锚点 + 绑定身份 + 有效集合」均可核验
//     时的生产默认首项(同一 trim/lowercase、OpenCode 闭集过滤、去重、
//     字典序规则),绝不按共享词表猜;
//   - Permission 走生产 Tab/Shift+Tab 在 build/plan 间有界切换,当前模式
//     未知不盲按。
//   - 与 model 同款:本页只经生产弹窗真实控件提交字段并读生产投影;「是否
//     真的生效」由生产侧写出的 `runtime_apply_field result=applied` 裁决。
//
// **基线口径(与 claude 的关键差异)**:OpenCode 状态栏**有**模型段,且是
// **完整行锚点形态**(`provider 名 (模型 id)` 后跟 provider 名,生产上
// 模型显示名就是目录里的完整行锚点,见 `agent_config::opencode_apply` 写
// 入的 `models[].name`)—— brief:基线优先新鲜状态栏完整行锚点。状态栏
// 读不到(窄终端紧凑布局 / 首页视图状态行不在尾部窗口,catalog
// status_patterns 已登记的缺口)时回落当轮只读原生探测(重开 `/models`
// 读「当前模型」行的 `●`,反查目录行得别名)。绑定兜底(裸模型 id)**不是**
// 当轮真实证据 —— 锚点形态映射(`display_name` 前缀)天然拒收裸 id。
import { ui, readOnly, running, statusSummary } from "../webdriver-page.mjs";
import {
  applyField,
  credentialReadyRows,
  ensurePaidLogin,
  launchAgentFromMenu,
  ensureFixtureProvider,
  prepareWorkspaceTab,
  readApplied,
  selectFieldTarget,
  postSaveInputCheck,
  waitIdle,
} from "./runtime-field.mjs";
import { bindAgent } from "./gateway.mjs";
import {
  corroboratingProbeError,
  probeErrorCode,
  wrapProbeFailure,
} from "./codex.mjs";
import { probeStageOf } from "./probe-stages.mjs";

export const AGENT_ID = "opencode";

/** 本场景覆盖的原生字段(与生产 `RuntimeConfigField` 同名)。 */
export const OPENCODE_FIELDS = ["model", "thinking", "permission"];

/**
 * OpenCode 数据层闭集(唯一来源 `runtime_field_options.json` 的同一词表;
 * 场景不扩展、不猜测)。thinking 的可达档位还要与当前模型的有效集合求交
 * (生产弹窗候选 = 这个交集的生产投影);Permission 闭集 = {build, plan}。
 */
export const OPENCODE_THINKING_LEVELS = Object.freeze(["minimal", "low", "medium", "high", "xhigh", "max"]);
export const OPENCODE_PERMISSION_LEVELS = Object.freeze(["build", "plan"]);

/**
 * 当前模型的**有效集合**计算(纯函数;可回归)—— 与生产
 * `resolve_runtime_thinking_efforts` + `apply_thinking` 同一规则:
 * trim/lowercase → OpenCode 闭集过滤 → 去重 → 字典序。生产在写入与
 * 读取两侧都按这个集合预判未选 variant 的首项(serde_json 对象键序),
 * **绝不按共享词表猜**。
 */
export function opencodeEffectiveThinkingSet(efforts) {
  const closed = new Set(OPENCODE_THINKING_LEVELS);
  const set = new Set(
    (Array.isArray(efforts) ? efforts : [])
      .filter((effort) => typeof effort === "string")
      .map((effort) => effort.trim().toLowerCase())
      .filter((effort) => effort.length > 0 && closed.has(effort)),
  );
  return [...set].sort();
}

/**
 * OpenCode thinking 的**基线**解析(纯函数;可回归)。
 *
 * brief:当前 variant 由新鲜状态栏读取;没有已选 variant 时,**只有**
 * 「当前模型完整行锚点 + 绑定身份 + 有效集合」均可核验,才允许用生产默认
 * 首项作为基线(来源 `default_first`);缺一不可 → 基线不可知(不猜,
 * 零提交)。有效集合按生产同一规则计算,首项不得按共享词表猜。
 */
export function resolveOpencodeThinkingBaseline({ observed = null, efforts = null, bindingReady = false } = {}) {
  if (typeof observed === "string" && observed.length > 0) {
    return { baseline: observed, baselineSource: "status_bar" };
  }
  if (bindingReady !== true) {
    throw new Error("verify_baseline_unknown");
  }
  const set = opencodeEffectiveThinkingSet(efforts);
  if (set.length === 0) {
    throw new Error("verify_baseline_unknown");
  }
  return { baseline: set[0], baselineSource: "default_first" };
}

/**
 * OpenCode Permission 的**基线**解析(纯函数;可回归)。
 *
 * brief:当前模式未知不盲按 —— 状态栏 permission 段(build/plan)是
 * catalog status_patterns 的真实屏幕解析,读不到就是没有当轮证据:
 * 基线不可知(不猜、零提交)。
 */
export function resolveOpencodePermissionBaseline({ observed = null } = {}) {
  if (typeof observed === "string" && observed.length > 0) {
    return { baseline: observed, baselineSource: "status_bar" };
  }
  throw new Error("verify_baseline_unknown");
}

/**
 * OpenCode thinking / Permission 的**字段目标**解析(纯函数;可回归)。
 *
 * 候选集合 = 生产弹窗的下拉候选(数据层闭集 ∩ 当前模型有效集合的生产
 * 投影)。纪律与 claude 的 `resolveClaudeFieldTarget` 同款:
 *
 * - 基线必须在候选集合里 —— 基线是「要恢复成什么」的锚点;它不在生产
 *   投影给出的闭集里 = 读到但不可作为返回目标 → 不猜
 *   (`verify_baseline_not_returnable`,零提交);
 * - 目标不在候选集合里 = 数据层明确证明不在闭集 →
 *   `verify_target_not_in_closed_set`(unsupported 语义,零写入);
 * - **返回场景不替换目标**(替换等于没返回);前向场景允许「目标 ==
 *   基线」时换一个候选集合里的别的值(避免无变化提交)。
 */
export function resolveOpencodeFieldTarget({ requested, baseline, options, allowSubstitute = true }) {
  const candidates = (Array.isArray(options) ? options : []).filter(
    (value) => typeof value === "string" && value.length > 0,
  );
  if (candidates.length === 0) throw new Error("read_only_failed");
  if (typeof baseline !== "string" || !candidates.includes(baseline)) {
    throw new Error("verify_baseline_not_returnable");
  }
  return selectFieldTarget({ requested, baseline, options: candidates, allowSubstitute });
}

/**
 * 模型行的有效思考集合取值(纯函数;可回归;Task 6M fix round 1)。
 *
 * 优先取 wire 上的 `effective_thinking_efforts` —— 那是 Rust 读路径
 * `fill_effective_thinking` 填好的**生产同值**(`supports_thinking` 门控 →
 * 显式非空优先,否则目录蒸馏,与生产
 * `resolve_runtime_thinking_efforts` 用的
 * `effective_thinking_efforts_with_catalog` 同一个函数)。只看裸
 * `thinking_efforts` 会把目录蒸馏行(裸字段为空、effective 带蒸馏值)
 * 误报成「集合不可核验」。裸字段仅当 wire 未带 effective 字段时回退;
 * effective 为空数组是门控的合法结果,原样使用、不被裸字段掩盖。
 */
export function opencodeEffortsOfModel(model) {
  if (Array.isArray(model?.effective_thinking_efforts)) {
    return model.effective_thinking_efforts;
  }
  if (Array.isArray(model?.thinking_efforts)) {
    return model.thinking_efforts;
  }
  return null;
}

/**
 * 队列残留判定(纯函数;可回归;Task 6M fix round 2)。
 *
 * 根因(controller run 9f14505e7887):字段执行失败后,失败的待生效
 * 意图**保留**在 per-pane 队列里(error 相位 = 生产给用户「重试」的
 * 落点,`agentRuntimeConfig.test.ts` 根因钉:下一次保存经 mergeChanges
 * 把残留 intent 带进新 dispatch —— 实测 permission 场景发出了
 * {thinking, permission},permission 没有独立执行,open_sequence=0)。
 * 场景纪律:每个字段场景只携带本场景字段 —— 只要队列还有 outstanding
 * (任何相位),提交前必须先经生产弹窗的「取消待生效」按钮清掉。
 */
export function opencodePendingIsolationNeeded(configState) {
  if (!configState || typeof configState !== "object" || Array.isArray(configState)) {
    return false;
  }
  const changes = configState.changes;
  return Boolean(
    changes &&
      typeof changes === "object" &&
      !Array.isArray(changes) &&
      Object.keys(changes).length > 0,
  );
}

/**
 * 经生产弹窗的「取消待生效」按钮清掉队列残留(fix round 2 字段隔离)。
 *
 * 只走生产 UI(`agent-runtime-config-cancel-pending-<pane>`,
 * AgentRuntimeConfigDialog 的 cancelPending 按钮 →
 * `cancelAgentRuntimeConfig`),**不自由 invoke**;调用点必须在弹窗打开
 * 之后(按钮在弹层里)。队列已空(成功路径 / 首个场景)→ 零 UI 操作。
 * 清理后队列记录必须消失(非在途 cancel 的生产语义 = records.delete)。
 */
async function discardLeftoverPending(ctx, paneId) {
  const { signal } = ctx;
  const state = await running.configState(paneId).catch(() => null);
  if (!opencodePendingIsolationNeeded(state)) return false;
  const cancel = ui.byTestId(`agent-runtime-config-cancel-pending-${paneId}`);
  if (!(await ui.visible(cancel))) return false;
  await cancel.click();
  await ui.waitForStep(async () => {
    const after = await running.configState(paneId).catch(() => null);
    return after ? null : true;
  }, { signal, timeout: 15_000, code: "opencode-pending-discarded" });
  return true;
}

/**
 * opencode 字段提交统一入口:生产弹窗真实控件 + 字段隔离(fix round 2)。
 *
 * 选择字段之前清上一失败字段的残留 pending,使**本次提交只含本场景
 * 字段**(上一失败字段的 intent 不得经 mergeChanges 泄漏进来);失败
 * 收尾(error 相位返回 / 抛出)同样清,防止泄漏给后续独立字段。真实
 * 错误证据(outcome / attempts / firstError)在清理**之前**已采集并如实
 * 上报 —— 清理不改写任何 verdict,只保证跨场景隔离。清理失败不顶掉
 * 真实错误(清理路径自身带 catch,零正文)。
 */
async function applyOpencodeField(ctx, paneId, field, choose) {
  let result;
  try {
    result = await applyField(ctx, paneId, field, async (select) => {
      await discardLeftoverPending(ctx, paneId);
      await choose(select);
    });
  } catch (error) {
    await discardLeftoverPending(ctx, paneId).catch(() => false);
    throw error;
  }
  if (result.outcome !== "applied") {
    // error 相位:队列保留失败 intent(重试落点)。场景收尾必须经生产
    // 「取消待生效」清掉,后续独立字段才不会带上旧 pending。
    await discardLeftoverPending(ctx, paneId).catch(() => false);
  }
  return result;
}

/**
 * 当前模型(状态栏完整行锚点形态)在模型库里的有效思考集合。
 *
 * 结构化默认证据的一环:当前模型身份必须可由**状态栏锚点段**唯一映射到
 * credential-ready 目录行(绑定兜底裸 id 拒收),再经 (provider_id,
 * model_id) 反查模型库行。取值走生产同值
 * [`opencodeEffortsOfModel`](fix round 1:目录蒸馏行必须可用)。任一环节
 * 不可核验 → null(基线不可知,不猜)。
 */
export async function opencodeCurrentModelEfforts(observedModel, rows) {
  const alias = opencodeAliasForSegment(observedModel, rows);
  if (alias === null) return null;
  const catalogRow = (Array.isArray(rows) ? rows : []).find((r) => r?.alias === alias) ?? null;
  if (!catalogRow) return null;
  const lib = await readOnly.modelLibraryList().catch(() => null);
  const provider = (Array.isArray(lib) ? lib : []).find((p) => p?.id === catalogRow.provider_id);
  const model = (provider?.models ?? []).find((m) => m?.id === catalogRow.model_id);
  return opencodeEffortsOfModel(model);
}

/**
 * 状态栏模型段 → 目录行别名的**锚点形态**映射(纯函数;可回归)。
 *
 * 生产 watcher 的 model 段是 `<完整行锚点> <provider 名>`(两个无分隔
 * 文本节点,纯文本还原后整段取用)—— 即 `display_name` 本体或
 * `display_name + " "` 前缀。**恰好一行**命中才认;零行(绑定兜底的裸
 * 模型 id / 其它文本)与多行(锚点互为前缀的歧义)一律 null —— 绑定兜底
 * 不是当轮真实证据,绝不反查裸 model_id 冒充。
 */
export function opencodeAliasForSegment(segment, rows) {
  if (typeof segment !== "string" || segment.length === 0) return null;
  const hits = (Array.isArray(rows) ? rows : []).filter(
    (row) =>
      typeof row?.display_name === "string" &&
      row.display_name.length > 0 &&
      (segment === row.display_name || segment.startsWith(`${row.display_name} `)),
  );
  return hits.length === 1 && typeof hits[0].alias === "string" && hits[0].alias.length > 0
    ? hits[0].alias
    : null;
}

/**
 * OpenCode model 的**基线**解析(纯函数;可回归)。
 *
 * brief 口径:基线优先新鲜状态栏完整行锚点(映射成功 → 别名,来源
 * `status_bar`);状态栏段不是锚点形态(绑定兜底)或读不到 → 回落当轮
 * 只读原生探测(来源 `native_probe`);探测 `"unknown"` → 读到真实值但
 * 不可作为往返锚点;两侧都缺 → 基线不可知。没有第三档 —— 历史默认不是
 * 当轮证据。
 */
export function resolveOpencodeBaseline({ observed = null, probed = null, rows = [] } = {}) {
  if (typeof observed === "string" && observed.length > 0) {
    const alias = opencodeAliasForSegment(observed, rows);
    if (alias !== null) return { baseline: alias, baselineSource: "status_bar" };
  }
  if (typeof probed === "string" && probed.length > 0) {
    if (probed === "unknown") throw new Error("verify_baseline_not_returnable");
    return { baseline: probed, baselineSource: "native_probe" };
  }
  throw new Error("verify_baseline_unknown");
}

/**
 * OpenCode model 的**目标**解析(纯函数;可回归)。
 *
 * 复用共享的候选选择口径(数据层闭集 = credential-ready 目录行别名)。
 * 基线缺失 = 基线不可知(不猜);目标不在候选集合 = 数据层明确证明
 * 不在闭集(unsupported 语义,零写入)。
 */
export function opencodeModelGoal({ requested, baseline, options, allowSubstitute = true }) {
  if (typeof baseline !== "string" || baseline.length === 0) {
    throw new Error("verify_baseline_unknown");
  }
  return selectFieldTarget({ requested, baseline, options, allowSubstitute });
}

/**
 * OpenCode **返回场景**的目标闸(纯函数;可回归)。
 *
 * brief:返回目标必须来自**当轮前向**的真实 baseline(supervisor 把前向
 * 的当轮基线别名传进来);本轮没有前向 → not_proven。standalone
 * return(supervisor 依赖闸对「本轮没跑前向」放行)不得回退到场景声明
 * 目标自证 proven —— 缺 `returnTarget` 一律零提交
 * `verify_baseline_unknown`(not_proven 语义,不是 unsupported);
 * returnTarget 不在生产候选集合里 = 数据层明确证明不可选
 * (`verify_target_not_in_closed_set`,unsupported 语义,零写入);
 * 有 baseline 且仍在候选集合里才允许,原样返回(**不替换** —— 替换
 * 等于没返回)。
 */
export function opencodeReturnGoal({ returnTarget, candidates }) {
  if (typeof returnTarget !== "string" || returnTarget.length === 0) {
    throw new Error("verify_baseline_unknown");
  }
  const pool = Array.isArray(candidates) ? candidates : [];
  if (!pool.includes(returnTarget)) {
    throw new Error("verify_target_not_in_closed_set");
  }
  return returnTarget;
}

/**
 * 当轮真实基线(异步):状态栏优先,`/models` 的 `●` 只读探测兜底。
 *
 * - 状态栏 model 段映射成功(完整行锚点形态)→ `status_bar`;
 * - 段缺失 / 绑定兜底形态(裸 id)→ 回落只读原生探测(重开 `/models`
 *   读 `●` 行反查目录别名);探测失败(固定错误码)→
 *   `verify_baseline_unknown`(not_proven),固定码经 `probeError` 带出;
 * - 探测 `"unknown"` → 基线不可作为往返锚点
 *   (`verify_baseline_not_returnable`,not_proven)。
 */
export async function probeOpencodeBaseline(ctx, paneId, rows) {
  const observed = (await running.get(paneId))?.status?.model;
  if (typeof observed === "string" && observed.length > 0) {
    const alias = opencodeAliasForSegment(observed, rows);
    if (alias !== null) return { baseline: alias, baselineSource: "status_bar" };
  }
  let probed = null;
  try {
    probed = await readOnly.nativeFieldProbe(paneId, "model");
  } catch (error) {
    throw wrapProbeFailure(error);
  }
  return resolveOpencodeBaseline({ probed });
}

/**
 * fresh C 的当轮证据收集(与 claude 的逐字段收集同款纪律):状态栏
 * 锚点段优先(**不触发原生 probe**,与 A 的基线同来源同口径);段缺失 /
 * 绑定兜底形态 → 回落原生 probe,不伪填。逐字段记**实际值**(目录别名 /
 * 闭集 token / 生产默认首项)、**固定错误码**(过闭集,自由文本一律归
 * `read_only_failed`,绝不外泄)、**固定阶段码**与**来源**
 * (`status_bar` / `native_probe` / `default_first` —— 未选 variant 的
 * 结构化默认证据,来源必须可区分)。缺值 / unknown / 不一致仍由 supervisor
 * 判不 proven。
 *
 * Task 6M:thinking / Permission 逐字段加入:
 * - thinking:有已选 variant → 状态栏读数;没有 → 「当前模型身份 + 绑定 +
 *   有效集合」均可核验时的生产默认首项(`effortsFor` / `bindingReady`
 *   注入,与 A 的前向基线同一采集口径);不可核验 → 缺值不伪填;
 * - Permission:只认状态栏读数(build/plan 是真实屏幕解析);读不到不盲按
 *   也不伪填(opencode 的原生探测闭集只有 model,没有可回落的探测)。
 *
 * `probe(field)` 注入以便契约测试;`settle` 注入相邻探测之间的等待
 * (原生 probe 之间必须等 pane 回 idle;纯状态栏读数不消耗探测)。
 */
export async function probeOpencodeNativeFields(
  probe,
  { settle = null, observed = {}, rows = [], effortsFor = null, bindingReady = false } = {},
) {
  const values = { model: null, thinking: null, permission: null };
  const errors = { model: null, thinking: null, permission: null };
  const stages = { model: null, thinking: null, permission: null };
  const sources = { model: null, thinking: null, permission: null };
  const fields = ["model", "thinking", "permission"];
  for (const [index, field] of fields.entries()) {
    const observedValue = observed?.[field];
    if (field === "thinking") {
      // 已选 variant → 状态栏;未选 → 同一生产默认证据;不可核验 → 缺值。
      try {
        const plan = resolveOpencodeThinkingBaseline({
          observed: typeof observedValue === "string" && observedValue.length > 0 ? observedValue : null,
          efforts: effortsFor !== null ? await effortsFor() : null,
          bindingReady,
        });
        values[field] = plan.baseline;
        sources[field] = plan.baselineSource;
      } catch {
        // 基线不可知 → 缺值如实记录(supervisor 判 not_proven,不伪填)。
      }
    } else if (field === "permission") {
      // 状态栏 permission 段是真实屏幕解析;读不到 = 没有当轮证据,
      // 不盲按、不伪填(没有可回落的原生探测)。
      if (typeof observedValue === "string" && observedValue.length > 0) {
        values[field] = observedValue;
        sources[field] = "status_bar";
      }
    } else {
      // 状态栏 model 段映射成功时直接采用(与 A 的基线同来源同口径),
      // 不触发原生 probe;段缺失 / 绑定兜底形态 → 回落 probe,不伪填。
      const observedAlias =
        typeof observedValue === "string" && observedValue.length > 0
          ? opencodeAliasForSegment(observedValue, rows)
          : null;
      if (observedAlias !== null) {
        values[field] = observedAlias;
        sources[field] = "status_bar";
      } else {
        try {
          values[field] = await probe(field);
          sources[field] = "native_probe";
        } catch (error) {
          errors[field] = probeErrorCode(error);
          stages[field] = probeStageOf(error?.probeStage);
        }
      }
    }
    if (index < fields.length - 1 && settle !== null) await settle();
  }
  return { values, errors, stages, sources };
}

// —— opencode 网关绑定(idempotent:库里的绑定已经是 via_gateway 才跳过)——
//
// 判据是**绑定**(`model library overview` 的 bindings[opencode]
// .via_gateway),不能看网关目录里有没有 `kaya/` 行(目录行来自**库里的
// 模型**(provider 有 key 就有凭据),与「这个 agent 是否已接入」无关)。
export async function ensureOpencodeBinding(ctx) {
  const overview = await readOnly.modelLibraryOverview().catch(() => null);
  const binding = overview?.bindings?.[AGENT_ID];
  if (binding?.via_gateway === true) return;
  await bindAgent(ctx, AGENT_ID); // gateway.mjs 的真实 UI 绑定流程
}

// —— A/B 两个并发 opencode 实例(tab-strip agent 菜单真实启动)——
//
// 工作目录约束:隔离 PTY 的 seatbelt 只读白名单含系统目录 / install_roots /
// 运行 HOME,**不含 checkout**;opencode(bun)启动即 uv_cwd,目录不可读会
// 静默退出(与 kimi / codex 同款实测)。所以 agent tab 必须落在 $HOME
// (运行 HOME)—— 真实用户路径:新建 shell tab,cd ~,再从 tab-strip
// 启动 agent(新 tab 继承活动 tab 的 cwd)。
export async function launchOpencodeTab(ctx) {
  const { signal } = ctx;
  await prepareWorkspaceTab(ctx); // 活动 tab = $HOME,agent 新 tab 继承它
  const before = new Set((await running.list()).map((a) => a.paneId));
  // 保持菜单打开,等异步 agents 探测完成后点真实启动项(统一入口)。
  await launchAgentFromMenu(ctx, AGENT_ID);
  let previous = null;
  return ui.waitForStep(async () => {
    const agents = await running.list();
    const summary = JSON.stringify(agents.map((a) => ({ paneId: a.paneId, state: a.state, status: a.status ?? null })));
    if (summary !== previous) {
      console.log(`[dev-verify] running_agents ${summary}`);
      previous = summary;
    }
    const found = agents.find((a) => a.agentId === AGENT_ID && !a.origin && !before.has(a.paneId));
    return found ? found.paneId : null;
  }, { signal, timeout: 90_000, code: "opencode-agent-pane" });
}

export async function ensureTwoOpencodeInstances(ctx) {
  const have = async () => (await running.list()).filter((a) => a.agentId === AGENT_ID && !a.origin).sort((x, y) => x.seq - y.seq);
  let agents = await have();
  while (agents.length < 2) {
    await launchOpencodeTab(ctx);
    agents = await have();
  }
  return { aPane: agents[0].paneId, bPane: agents[1].paneId };
}

// —— 场景入口 ——
// opencode-instances(setup 相,supervisor 在 opencode 字段场景前自动前置):
// 登录 + provider + 绑定 + A/B 两个并发实例就绪。不判 diff —— 字段场景的
// 基线快照只在 A/B 稳定后取(native_harness 同口径:A/B 稳定 → 基线 →
// 操作)。
export async function runOpencodeInstances(ctx) {
  const { signal } = ctx;
  await ensurePaidLogin(ctx);
  await ensureFixtureProvider(ctx);
  await ensureOpencodeBinding(ctx);
  const { aPane, bPane } = await ensureTwoOpencodeInstances(ctx);
  if (!ctx.deferIdle) {
    await waitIdle(aPane, { signal, requireModel: true, code: "opencode-agent-idle" });
    await waitIdle(bPane, { signal, requireModel: true, code: "opencode-agent-idle" });
  }
  return { ok: true, instances: 2 };
}

export async function runOpencodeField(ctx, { field, target, mode = "forward" }) {
  if (!OPENCODE_FIELDS.includes(field)) throw new Error("scenario_error");
  const { signal } = ctx;
  await ensurePaidLogin(ctx);
  await ensureFixtureProvider(ctx);
  await ensureOpencodeBinding(ctx);
  const { aPane, bPane } = await ensureTwoOpencodeInstances(ctx);
  await waitIdle(aPane, { signal, requireModel: true, code: "opencode-agent-idle" });
  await waitIdle(bPane, { signal, requireModel: true, code: "opencode-agent-idle" });

  const secondBefore = statusSummary((await running.get(bPane))?.status);
  // 实例代号(Rust 侧真实身份)是否存在:弹窗保存按钮在没有代号时恒禁用,
  // 这里只回布尔,不回代号本身。
  const instance = await readOnly.agentRuntimeInstance(aPane).catch(() => null);
  const instanceGenerationPresent =
    typeof instance?.generation === "string" && instance.generation.length > 0;

  if (field !== "model") {
    return runOpencodeSessionField(ctx, {
      field,
      target,
      mode,
      aPane,
      bPane,
      secondBefore,
      instanceGenerationPresent,
    });
  }

  // —— 数据层事实先行:credential-ready 目录 ——
  //
  // 目录读不出来 = **读失败**(read_only_failed → not_proven),不是「目标
  // 不在闭集」;只有读成功且目录里确实没有该目标行,才允许 unsupported。
  const rows = await credentialReadyRows(ctx);
  const candidates = rows
    .map((r) => r.alias)
    .filter((a) => typeof a === "string" && a.length > 0);
  if (candidates.length === 0) throw new Error("read_only_failed");

  // 「模型 id → 别名」的解析池:**绑定 provider** 的行优先(agent 只服务它
  // 绑的那一个 provider);绑定 provider 没有可用行时才回落到全部行 ——
  // 闭集判定(candidates)始终用全部 credential-ready 行。
  const overview = await readOnly.modelLibraryOverview().catch(() => null);
  const binding = overview?.bindings?.[AGENT_ID] ?? null;
  const boundRows = binding ? rows.filter((r) => r.provider_id === binding.provider_id) : [];
  const pool = boundRows.length > 0 ? boundRows : rows;

  // 当轮**真实基线**(前向写入之前取证):
  // - 前向:基线是必须的 —— 读不到(`verify_baseline_unknown`)、读到但
  //   不可往返(`verify_baseline_not_returnable`)、或状态栏段是绑定兜底
  //   且探测也失败,都**零提交**(not_proven);
  // - 返回:基线是佐证(当前值应等于前向目标);探测失败如实记录
  //   `baselineProbeError`,不阻断返回本身(返回的证明是生产对返回目标
  //   的写后核验,不是这次探测)。
  let baseline = null;
  let baselineSource = null;
  let baselineProbeError = null;
  if (mode === "return") {
    try {
      const probed = await probeOpencodeBaseline(ctx, aPane, rows);
      baseline = probed.baseline;
      baselineSource = probed.baselineSource;
    } catch (error) {
      baselineProbeError = corroboratingProbeError(error);
    }
  } else {
    const probed = await probeOpencodeBaseline(ctx, aPane, rows);
    baseline = probed.baseline;
    baselineSource = probed.baselineSource;
  }

  // 目标:
  // - 前向:场景声明的模型 id(从 credential-ready 目录取别名);
  // - 返回:**它自己的前向**在当轮取到的真实基线别名(supervisor 传
  //   进来);本轮没有前向 → 零提交 not_proven(不回退场景声明目标,不拿
  //   它自证 proven)。
  let goal = null;
  if (mode === "return") {
    goal = opencodeReturnGoal({ returnTarget: ctx.returnTarget, candidates });
  } else {
    const requested = pool.find((r) => r.model_id === target)?.alias ?? null;
    if (!requested) {
      // 数据层明确证明目标不在 credential-ready 闭集 → unsupported(零写入)。
      throw new Error("verify_target_not_in_closed_set");
    }
    // 前向场景允许在「目标 == 基线」时换一个候选集合里的别的值,避免
    // 无变化提交(返回场景走上面的闸,不替换)。
    goal = opencodeModelGoal({ requested, baseline, options: candidates, allowSubstitute: true });
  }

  // 生效判据:生产 watcher 的状态栏 model 段(完整行锚点形态)→ 映射回
  // 目录别名 == 目标别名。apply 后状态栏是真实屏幕解析;映射拒收绑定兜底
  // 形态(裸 id),所以观测到裸 id 时继续等(它可能是旧渲染或兜底,不是
  // 目标生效的证据)。
  const matches = (v) => opencodeAliasForSegment(v, rows) === goal;

  let apply;
  try {
    apply = await applyOpencodeField(ctx, aPane, "model", async (select) => {
      await ui.selectOption(select, (o) => o.value === goal);
    });
  } catch (error) {
    // 目录里有 credential-ready 目标、生产弹窗却没提供 → **生产缺陷**
    // (不是 unsupported)。
    if (/^option_not_found/.test(String(error?.message ?? ""))) {
      throw new Error("verify_model_option_missing");
    }
    throw error;
  }

  const { applied } = await readApplied(aPane, "model", matches, { signal });
  // 保存后的输入检查:四家共用同一入口(门禁 + 写结算判据见 runtime-field.mjs)。
  const inputCheck = await postSaveInputCheck(ctx, aPane, apply);
  const secondAfter = statusSummary((await running.get(bPane))?.status);
  const agents = await readOnly.agentsList().catch(() => null);
  const entry = agents?.agents?.find((a) => a.id === AGENT_ID) ?? null;
  const version = typeof entry?.version === "string" && entry.version.length > 0 ? entry.version : null;
  return {
    applied,
    // 提交尝试:第一次的结局 / 尝试次数 / 第一次的固定错误码(非敏感)。
    applyOutcome: apply?.outcome ?? null,
    applyAttempts: apply?.attempts ?? null,
    applyFirstError: apply?.firstError ?? null,
    targetPane: aPane,
    targetValue: goal,
    // 该字段**当轮真实基线**(状态栏锚点段 / 只读原生探测的目录别名)。
    // 返回场景据此恢复前向之前的值;基线来源一并带出,报告据此判断基线
    // 证据强度。
    baselineValue: baseline,
    baselineSource,
    // 返回场景的基线探测失败码(佐证缺失如实记录;null = 探测成功或是
    // 前向场景)。
    baselineProbeError,
    instanceGenerationPresent,
    secondInstanceBefore: secondBefore,
    secondInstanceAfter: secondAfter,
    nativeEvidenceTypes: ["rust_runtime_apply_field"],
    // 保存后终端仍可写(见 runtime-field.mjs::verifyTerminalInput)。
    inputCheck,
    version,
  };
}

/**
 * thinking / Permission 的字段场景(Task 6M)。
 *
 * 生效路径是**生产已验收的原生适配**:thinking 走 `Ctrl+T` variant 循环
 * (未选 variant 时首键按当前模型有效集合的生产默认首项预判并立即读回;
 * 目标在有效集合外零写入),Permission 走 Tab/Shift+Tab 在 build/plan 间
 * 有界循环(当前模式读不到绝不盲按)—— 都在 Rust 生产适配器
 * (`agent_runtime/opencode.rs`)里,本页只经生产弹窗的真实控件提交字段并
 * 读生产投影;「是否真的生效」由生产侧写出的
 * `runtime_apply_field field=… result=applied` 裁决(Node 侧)。
 *
 * 基线口径(brief):thinking 当前 variant 由新鲜状态栏读取;没有已选
 * variant 时,只有「当前模型完整行锚点(状态栏锚点段唯一映射)+ 绑定
 * 身份(via_gateway)+ 有效集合(生产同一 trim/lowercase、闭集过滤、去重、
 * 字典序)」均可核验,才允许首键/以生产默认首项为基线;Permission 基线 =
 * 状态栏 permission 段(真实屏幕解析),当前模式未知不盲按。返回目标 =
 * supervisor 传入的当轮前向真实基线;standalone return 缺 baseline 由
 * `opencodeReturnGoal` 零提交 `verify_baseline_unknown`(not_proven)。
 *
 * **只提交一次,不重试**:error 相位如实返回真实失败证据(结局 / 尝试
 * 次数 / 第一次的固定错误码),由人判断要不要重试 —— 场景可见码分不出
 * 「零字节拒写」与「已写但核验失败」,重试会拼出半份许可。
 */
async function runOpencodeSessionField(
  ctx,
  { field, target, mode, aPane, bPane, secondBefore, instanceGenerationPresent },
) {
  const { signal } = ctx;

  // catalog rows:thinking 的结构化默认证据需要「当前模型完整行锚点 →
  // 目录行」的唯一映射;读失败 = 读失败(read_only_failed → not_proven),
  // 不是「目标不在闭集」。
  const rows = await credentialReadyRows(ctx);

  const probeBaseline = async () => {
    const status = (await running.get(aPane))?.status ?? {};
    if (field === "thinking") {
      // 结构化默认证据的一环:绑定身份必须可核验(via_gateway);
      // 当前模型身份 + 有效集合由 opencodeCurrentModelEfforts 反查
      // (状态栏锚点段不可核验时返回 null → 基线不可知,不猜)。
      const overview = await readOnly.modelLibraryOverview().catch(() => null);
      const bindingReady = overview?.bindings?.[AGENT_ID]?.via_gateway === true;
      const efforts = bindingReady
        ? await opencodeCurrentModelEfforts(status.model, rows).catch(() => null)
        : null;
      return resolveOpencodeThinkingBaseline({
        observed: status.thinking,
        efforts,
        bindingReady,
      });
    }
    return resolveOpencodePermissionBaseline({ observed: status.permission });
  };

  // 当轮**真实基线**(前向写入之前取证):
  // - 前向:基线是必须的 —— 读不到(`verify_baseline_unknown`)都**零提交**
  //   (not_proven);
  // - 返回:基线是佐证(当前值应等于前向目标);探测失败如实记录
  //   `baselineProbeError`,不阻断返回本身(返回的证明是生产对返回目标的
  //   写后核验,不是这次探测)。
  let baseline = null;
  let baselineSource = null;
  let baselineProbeError = null;
  if (mode === "return") {
    try {
      const probed = await probeBaseline();
      baseline = probed.baseline;
      baselineSource = probed.baselineSource;
    } catch (error) {
      baselineProbeError = corroboratingProbeError(error);
    }
  } else {
    const probed = await probeBaseline();
    baseline = probed.baseline;
    baselineSource = probed.baselineSource;
  }

  // 生效判据:生产投影值 = 目标逐字。thinking 的已选 variant / Permission
  // 模式都在状态栏上(真实屏幕解析);applied 的最终裁决是 Rust
  // `runtime_apply_field`,这里的 `readApplied` 只是投影佐证。
  let goal = null;
  const matches = (v) => v === goal;
  let apply;
  try {
    apply = await applyOpencodeField(ctx, aPane, field, async (select) => {
      try {
        // 候选取值 = 生产弹窗的下拉候选(数据层闭集 ∩ 当前模型有效集合)。
        const options = await ui.optionValues(select);
        if (mode === "return") {
          // 返回目标(= 前向当轮真实基线)必须仍在生产候选集合里 ——
          // 不在 = 数据层明确证明不可选(unsupported 语义,零提交);
          // 缺 returnTarget(standalone return)→ 零提交
          // `verify_baseline_unknown`(not_proven 语义)。
          goal = opencodeReturnGoal({ returnTarget: ctx.returnTarget, candidates: options });
        } else {
          goal = resolveOpencodeFieldTarget({
            requested: target,
            baseline,
            options,
            // 前向场景允许在「目标 == 基线」时换一个候选集合里的别的值,
            // 避免无变化提交(返回场景走上面的闸,不替换)。
            allowSubstitute: true,
          });
        }
        await ui.selectOption(select, (o) => o.value === goal);
      } catch (error) {
        // 目标解析 / 选项选择失败都发生在**提交之前**(还没点保存)→ 零提交。
        if (error && typeof error === "object") error.preSubmit = true;
        throw error;
      }
    });
  } catch (error) {
    if (error?.preSubmit === true && typeof error.applyAttempts === "number") {
      // 零提交 ≠ 提交过一次:报告里如实分开(没点保存就没有写入尝试)。
      error.applyAttempts = 0;
    }
    // 目标在候选集合里但生产弹窗没提供 → **生产缺陷**,不是 unsupported。
    if (/^option_not_found/.test(String(error?.message ?? ""))) {
      throw new Error("verify_field_option_missing");
    }
    throw error;
  }

  const { applied } = await readApplied(aPane, field, matches, { signal });
  // 保存后的输入检查:四家共用同一入口(门禁 + 写结算判据见 runtime-field.mjs)。
  const inputCheck = await postSaveInputCheck(ctx, aPane, apply);
  const secondAfter = statusSummary((await running.get(bPane))?.status);
  const agents = await readOnly.agentsList().catch(() => null);
  const entry = agents?.agents?.find((a) => a.id === AGENT_ID) ?? null;
  const version = typeof entry?.version === "string" && entry.version.length > 0 ? entry.version : null;
  return {
    applied,
    // 提交尝试:第一次的结局 / 尝试次数 / 第一次的固定错误码(非敏感)。
    applyOutcome: apply?.outcome ?? null,
    applyAttempts: apply?.attempts ?? null,
    applyFirstError: apply?.firstError ?? null,
    targetPane: aPane,
    targetValue: goal,
    // 该字段**当轮真实基线**(thinking = 状态栏 variant / 生产默认首项;
    // Permission = 状态栏模式段)。返回场景据此恢复前向之前的值;基线
    // 来源一并带出,报告据此判断基线证据强度。没有第三档:历史默认不是
    // 当轮证据。
    baselineValue: baseline,
    baselineSource,
    // 返回场景的基线探测失败码(佐证缺失如实记录;null = 探测成功或是
    // 前向场景)。
    baselineProbeError,
    instanceGenerationPresent,
    secondInstanceBefore: secondBefore,
    secondInstanceAfter: secondAfter,
    nativeEvidenceTypes: ["rust_runtime_apply_field"],
    // 保存后终端仍可写(见 runtime-field.mjs::verifyTerminalInput)。
    inputCheck,
    version,
  };
}
