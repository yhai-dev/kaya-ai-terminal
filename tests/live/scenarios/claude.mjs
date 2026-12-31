// Task 6J: claude model 字段场景(页面) —— 真实模型库 → 网关绑定 → 两个真实
// claude PTY → AgentRuntimeConfigDialog 真实控件提交 model 字段(生产待生效
// 队列)。页面职责红线(与 kimi.mjs / codex.mjs 同款):
//   - 只做真实 UI setup(登录 seam / 模型库编辑 / 网关绑定 / 启动 agent)
//     与生产只读投影读取;
//   - A 上经**生产弹窗的真实控件**提交字段(不自由 invoke、不手改配置);
//   - 返回非敏感原始证据 { applied, secondInstanceBefore,
//     secondInstanceAfter, nativeEvidenceTypes, version };
//   - 不算 verdict、不碰配置、不读 token、不启动 C —— 那些全是 Node 侧。
//
// **只做 model 字段**:Claude 的 `/model` picker 提交只用 `s`
// (session-only;Enter 会写成新会话默认,绝不用)—— 提交与核验都在
// Rust 生产适配器(`agent_runtime/claude.rs`)里完成,本页只提交字段并
// 读**生产投影**的状态;「是否真的生效」由生产侧写出的
// `runtime_apply_field field=model result=applied` 裁决(Node 侧)。
//
// **基线口径(与 codex 不同的关键一点)**:Claude 的状态栏**没有模型段**
// (catalog:模型由模型库绑定兜底)—— 绑定兜底不是当轮真实证据,绝不
// 冒充。前向基线与 fresh C 的当前模型只认**当轮只读原生探测**(重开
// `/model` picker 读「当前模型」行的 ✔,反查目录行得别名;Rust 侧
// `agent_runtime_native_field_probe`,与字段核验同一证据口径)。apply 后
// 状态栏上的已核验运行时状态(verified alias)是生产投影的第二顺位证据,
// `readApplied` 读的就是它。
// **Task 6K 追加 thinking / permission 两个字段**:
// - thinking 走生产 `/effort` slider(提交只用 `s`,session-only;Enter 会写
//   成默认档位,绝不用)——生产适配器(`agent_runtime/claude.rs` 的
//   `apply_effort`)已验收,本任务只接场景与当轮证据;
// - Permission 走生产 Shift+Tab 有界循环(`apply_permission`:当前模式读不到
//   绝不盲按)——同样是复用已验收的生产路径;
// - thinking 基线 = 当轮只读原生探测(重开 `/effort` 读 `▲` 当前档位;
//   Claude 状态栏没有思考段);Permission 基线 = 生产 watcher 的新鲜状态栏
//   精确值(权限段是真实屏幕解析,不是绑定兜底),读不到时回落零按键的
//   只读原生探测(同一解析口径);fresh C 两个字段各自取当轮真实探测值。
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
  codexIdleProofSettle,
  ensureFixtureThinkingDefault,
  probeErrorCode,
  wrapProbeFailure,
} from "./codex.mjs";
import { probeStageOf } from "./probe-stages.mjs";
import { readProbeIdleEdge, waitProbeIdleEdge } from "./idle-edge.mjs";
import { join } from "node:path";

export const AGENT_ID = "claude-code";

/** 本场景覆盖的原生字段(与生产 `RuntimeConfigField` 同名)。 */
export const CLAUDE_FIELDS = ["model", "thinking", "permission"];

/**
 * Claude 字段场景的 A pane idle 闸是否要求状态栏模型段(纯函数;Task 6P)。
 *
 * Claude 的状态栏**没有模型段**(catalog:模型由模型库绑定兜底/已核验
 * 运行时状态投影)——项目证据层级明文:「绑定兜底不是当轮真实证据」。
 * A pane 在自己每次 apply 后,已核验运行时状态可能按实例代号被作废
 * (spec §7,实例换代号时旧核验事实整体失效,正确行为),此后投影里的
 * 模型段只剩绑定兜底一路 —— 它是易失投影,不是字段证据:
 * - model 字段与 fresh-default 的默认态比对:比的就是模型本身 → 仍要求;
 * - thinking / permission:字段证据走当轮只读原生探测 / 权限段(真实
 *   屏幕解析),与模型段无关 → 不要求(controller run c470966f96e8
 *   实证:thinking apply 后 verified 按代号作废,permission 场景在
 *   waitIdle(requireModel) 上空等到超时,而权限段「auto」一直在屏上)。
 * B 实例的 idle 闸不受影响(无 apply,verified 不在其窗口内作废)。
 */
export function claudeIdleRequiresModel(field) {
  return field === "model";
}

/**
 * Claude 数据层闭集(唯一来源 `runtime_field_options.json` 的同一词表;
 * 场景不扩展、不猜测)。thinking 的可达档位还要与当前模型的有效集合求交
 * (生产弹窗候选 = 这个交集的生产投影)。
 */
export const CLAUDE_THINKING_LEVELS = Object.freeze(["low", "medium", "high", "xhigh", "max", "auto"]);
export const CLAUDE_PERMISSION_LEVELS = Object.freeze(["manual", "accept edits", "plan", "auto"]);

/**
 * Claude model 的**基线**解析(纯函数;可回归)。
 *
 * 基线只有一个来源:当轮只读原生探测(✔ 行反查目录行得别名)。
 * **没有第二档** —— 状态栏模型段是模型库绑定兜底,不是当轮真实证据,
 * 绝不冒充基线。
 */
export function resolveClaudeBaseline({ probed = null }) {
  if (typeof probed !== "string" || probed.length === 0) {
    throw new Error("verify_baseline_unknown");
  }
  // 读到真实值但不在目录闭集 → 不可作为往返锚点(不猜、不换档)。
  if (probed === "unknown") throw new Error("verify_baseline_not_returnable");
  return { baseline: probed, baselineSource: "native_probe" };
}

/**
 * Claude model 的**目标**解析(纯函数;可回归)。
 *
 * 复用共享的候选选择口径(数据层闭集 = credential-ready 目录行别名)。
 * 基线缺失 = 基线不可知(不猜);目标不在候选集合 = 数据层明确证明
 * 不在闭集(unsupported 语义,零写入)。
 */
export function claudeModelGoal({ requested, baseline, options, allowSubstitute = true }) {
  if (typeof baseline !== "string" || baseline.length === 0) {
    throw new Error("verify_baseline_unknown");
  }
  return selectFieldTarget({ requested, baseline, options, allowSubstitute });
}

/**
 * Claude **返回场景**的目标闸(纯函数;可回归;fix round 1,controller
 * 升级 Important)。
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
export function claudeReturnGoal({ returnTarget, candidates }) {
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
 * fresh C 的逐字段证据收集(与 codex 的逐字段收集同款纪律):model /
 * thinking / permission **独立**,一个字段失败不阻断另一个字段的证据
 * (run 9d5c9ee2e623 的教训);逐字段记**实际值**(闭集 token 或固定
 * `"unknown"`)、**固定错误码**(过闭集,自由文本一律归
 * `read_only_failed`,绝不外泄)与**来源**(`native_probe` /
 * `status_bar`)。缺值 / unknown / 不一致仍由 supervisor 判不 proven,
 * 这里不猜、不伪填。`probe(field)` 注入以便契约测试;`settle` 注入
 * **相邻字段之间**的等待(model / thinking 的原生 probe 之间必须等 pane
 * 回 idle;C 实测:上一探测的渲染让 pane 离开 idle,下一个 probe 被空闲
 * 闸拒掉)。
 *
 * `observed`(fix round 1,controller run 2ed865aea22c):逐字段的**生产
 * watcher 状态栏读数**。Permission 的 C 证据与 A 的基线完全同来源同口径
 * (状态栏权限段是 catalog status_patterns 的真实屏幕解析,不是绑定兜底)
 * —— 有新鲜读数时**不触发原生 probe**。读数缺失 / 空串 → 该字段回落
 * 原生 probe,不伪填。
 */
export async function probeClaudeNativeFields(probe, { settle = null, observed = {} } = {}) {
  const values = { model: null, thinking: null, permission: null };
  const errors = { model: null, thinking: null, permission: null };
  const stages = { model: null, thinking: null, permission: null };
  const sources = { model: null, thinking: null, permission: null };
  const fields = ["model", "thinking", "permission"];
  for (const [index, field] of fields.entries()) {
    // fix round 1(controller run 2ed865aea22c):有生产 watcher 状态栏读数
    // 的字段(permission —— 与 A 的基线同来源同口径,真实屏幕解析)直接
    // 采用,**不触发原生 probe**(C 实测:上一探测后空闲闸 not_idle 在
    // marker 前拒绝;不拿探测去赌时序);读数缺失/空串 → 回落 probe,不伪填。
    const observedValue = observed?.[field];
    if (typeof observedValue === "string" && observedValue.length > 0) {
      values[field] = observedValue;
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
    if (index < fields.length - 1 && settle !== null) await settle();
  }
  return { values, errors, stages, sources };
}

/**
 * Claude fresh C 探测的 **not_idle 有界重试**(Task 6P fix round 5;
 * controller run 4fd33afac360 / C run dcd9286dff63 字节级时间线)。
 *
 * 竞态:waitProbeIdleEdge 返回后、Rust 探测前置(写域 / 协调权威 / 目录 /
 * 模型库读 / 帧读)期间,C TUI 自发重画 flush 到达 → watcher 清注册表
 * 证明 → 探测空闲闸采样 `agent_runtime_not_idle`(113ms 快败,零正文)。
 * 日志边沿只能保证「返回那一刻」新鲜,管不到 Rust 闸真正采样帧之前;
 * claude C 的实测 idle 窗口仅 ~0.4s(idle emit 后 405ms / 259ms 即有
 * 重画),前置 + IPC 吃 ~100ms+,单次探测必败率不可忽略(实证:同一
 * idle 窗口 model 探测败、130ms 后的 thinking 探测过)。
 *
 * 重试纪律(零闸放宽、零探测语义变化):
 * - 只认 `agent_runtime_not_idle` 固定码 —— 这是与探测意图无关的
 *   瞬时竞态;其余固定码(verify_failed / instance_changed / waiting /
 *   unsupported …)一律零重试原样上抛;
 * - 每次重试前等调用方给的**与生产空闲闸同源**的 settle:
 *   C 与 thinking/permission 用注册表证明重签(`idleProofSettle`,
 *   sample_seq 晚于失败后锚点);A 的 model 用日志边沿(下一条 idle emit
 *   晚于失败时刻)`(真实 run b5c7f9667b30:注册表证明重签了,但现读 tail
 *   在 Claude 启动重绘窗口里已变,三次仍 not_idle)`。两者都不猜、不用
 *   裸墙钟;
 * - 有界 `attempts`(默认 3),耗尽后把最后的 not_idle 原样上抛 ——
 *   不伪报成功、不无限重试;C 每字段独立、单次 UI apply 语义不变。
 */
export const CLAUDE_NOT_IDLE_RETRY_ATTEMPTS = 3;
export async function claudeIdleRetryProbe({
  probe,
  idleProofSettle,
  attempts = CLAUDE_NOT_IDLE_RETRY_ATTEMPTS,
  // 可重试的固定码:**只读**探测重试是安全的(零写入、不改授权语义)。
  // `not_idle` 等注册表 idle 证明重签;其它(如瞬时写闸失败
  // `agent_runtime_verify_failed`)只等一个短延迟,不臆造 idle 边沿。
  retryCodes = ["agent_runtime_not_idle"],
  retryDelayMs = 0,
  sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
} = {}) {
  if (typeof probe !== "function") throw new TypeError("invalid probe");
  if (typeof idleProofSettle !== "function") throw new TypeError("invalid idleProofSettle");
  for (let attempt = 1; ; attempt += 1) {
    try {
      return await probe();
    } catch (error) {
      const code = probeErrorCode(error);
      if (!retryCodes.includes(code) || attempt >= attempts) throw error;
      if (code === "agent_runtime_not_idle") await idleProofSettle();
      else if (retryDelayMs > 0) await sleep(retryDelayMs);
    }
  }
}

/**
 * Claude thinking / permission 的**字段目标**解析(纯函数;可回归)。
 *
 * 候选集合 = 生产弹窗的下拉候选(数据层闭集 ∩ 当前模型有效集合的生产
 * 投影)。纪律与 codex 的 `resolveCodexFieldTarget` 同款:
 *
 * - 基线必须在候选集合里 —— 基线是「要恢复成什么」的锚点;它不在生产
 *   投影给出的闭集里 = 读到但不可作为返回目标 → 不猜
 *   (`verify_baseline_not_returnable`,零提交);
 * - 目标不在候选集合里 = 数据层明确证明不在闭集 →
 *   `verify_target_not_in_closed_set`(unsupported 语义,零写入);
 * - **返回场景不替换目标**(替换等于没返回);前向场景允许「目标 ==
 *   基线」时换一个候选集合里的别的值(避免无变化提交)。
 */
export function resolveClaudeFieldTarget({
  requested,
  baseline,
  options,
  allowSubstitute = true,
}) {
  const candidates = (Array.isArray(options) ? options : []).filter(
    (value) => typeof value === "string" && value.length > 0,
  );
  if (candidates.length === 0) throw new Error("read_only_failed");
  if (typeof baseline !== "string" || !candidates.includes(baseline)) {
    throw new Error("verify_baseline_not_returnable");
  }
  const target = selectFieldTarget({
    requested,
    baseline,
    options: candidates,
    allowSubstitute,
  });
  return { target, baseline };
}

/**
 * Claude Permission 的**基线**解析(纯函数;可回归)。
 *
 * brief:Permission 基线可使用生产 watcher 的新鲜状态栏精确值 —— claude
 * 状态栏的权限段是 catalog status_patterns 的**真实屏幕解析**(`⏵⏵ auto
 * mode on` 这类行),不是绑定兜底,是当轮真实证据;状态栏读不到时回落
 * 只读原生探测(零按键的 verified_status 投影,同一解析口径)。两侧都缺
 * → 基线不可知;探测返回 `"unknown"` → 不可作为往返锚点。
 */
export function resolveClaudePermissionBaseline({ observed = null, probed = null }) {
  if (typeof observed === "string" && observed.length > 0) {
    return { baseline: observed, baselineSource: "status_bar" };
  }
  return resolveClaudeBaseline({ probed });
}

/**
 * 当轮真实基线(异步):
 *
 * - thinking:只读原生探测(重开 `/effort` slider 读 `▲` 当前档位)——
 *   Claude 状态栏没有思考段,探测是唯一当轮真实来源;
 * - permission:生产 watcher 的新鲜状态栏精确值优先(真实屏幕解析);
 *   读不到时回落只读原生探测(零按键投影);
 * - model:只读原生探测(✔ 行反查目录别名,Task 6J)。
 *
 * 探测失败(固定错误码)→ `verify_baseline_unknown`(not_proven),固定码
 * 经 `probeError` 带出;探测返回 `"unknown"` → 基线不可作为往返锚点
 * (`verify_baseline_not_returnable`,not_proven)—— 两种缺口严格区分。
 *
 * **Task 6Q(run 2dae2227adcd):A 侧基线探测接 not_idle 有界重试** ——
 * 与 6P fix round 5 的 C 完全同型的竞态:探测前置(写域 / 协调权威 /
 * 目录 / 模型库读 / 帧读)期间 pane 自发重画 flush 清掉注册表 Idle
 * 证明,空闲闸采样 `agent_runtime_not_idle`(113ms 快败、零正文)→
 * baseline=null → 前向零提交、返回 not_run。该 run 的 claude-thinking
 * 前向即死于此(A 实测 idle 窗口与 C 同款 ~0.4s)。复用 C 已证明的
 * `claudeIdleRetryProbe`:仅 not_idle、最多 3 次、每次等 dispatch 同源
 * 的注册表证明重签(`codexIdleProofSettle`,sample_seq 前进);其余
 * 固定码零重试原样定案,permission 的状态栏直读路径不经探测不受
 * 影响。只读恢复,不重试 UI apply,返回目标与 C 比较口径不变。
 */
export async function probeClaudeBaseline(ctx, paneId, field = "model") {
  // 只读原生探测 + not_idle 有界恢复(runClaudeField / runClaudeSessionField
  // 三字段、前向/返回共用的唯一基线探测路径)。
  // Claude 的 model 探测紧跟双实例启动:延迟 tip / warmup 通知会持续重绘,
  // `watcher_reports_idle` 的证明绑定**帧指纹**,重绘后证明即失效 → 探测在
  // 前置状态闸撞 not_idle(真实 run b5c7f9667b30:注册表证明重签了,但三次
  // 重试仍全部 not_idle;同一 pane 稍后的 thinking 3 次内成功)。C 侧早已
  // 用**帧闸同源**的日志边沿做前置,这里给 A 的 model 补同一条锚点:
  // - 首次探测前:等一条「晚于最后一次 output-flush 的 idle emit」;
  // - not_idle 重试时:只接受**晚于失败时刻**的新 idle 边沿(探测自己改过帧,
  //   旧边沿不能复用),不再靠注册表 sample_seq 快跑。
  const logsDir = typeof ctx.runHome === "string" && ctx.runHome.length > 0
    ? join(ctx.runHome, ".kaya", "logs")
    : null;
  const edgeSettle = async () => {
    if (!logsDir) {
      await codexIdleProofSettle({
        paneId,
        signal: ctx.signal,
        idleProof: () => readOnly.idleProof(paneId, AGENT_ID),
      });
      return;
    }
    const current = readProbeIdleEdge({ logsDir, paneId });
    await waitProbeIdleEdge({ logsDir, paneId, signal: ctx.signal, after: current.lastEmitIndex });
  };
  const registrySettle = () =>
    codexIdleProofSettle({
      paneId,
      signal: ctx.signal,
      idleProof: () => readOnly.idleProof(paneId, AGENT_ID),
    });
  if (field === "model" && logsDir) {
    await waitProbeIdleEdge({ logsDir, paneId, signal: ctx.signal });
  }
  const probeWithRetry = () =>
    claudeIdleRetryProbe({
      probe: () => readOnly.nativeFieldProbe(paneId, field),
      idleProofSettle: field === "model" ? edgeSettle : registrySettle,
      // 真实 run 87d344afc694 的 claude-model:只读 `/model` 探测撞上写闸
      // 身份观察窗口(identity_transient_unavailable /
      // identity_observation_window_exceeded,五次 ps 采样在 ≤1s 窗口内没
      // 完成),随后 driver_picker_region_not_found —— 一个 picker 帧都没
      // 读到,所以不是 20 模型首屏外。只读探测对该固定码有界重试(短延迟)。
      //
      // **只限 model**:它紧跟在 claude-instances 的双实例启动之后(现场最
      // 冷/最抖),是本轮唯一观测到该瞬时失败的方向;thinking / permission
      // 保留既有「非 not_idle 固定码零重试、原样定案」的不变量(6Q)。将来
      // 真机证据若显示另两个字段同样会撞瞬时闸,再按同一证据扩。
      retryCodes: field === "model"
        ? ["agent_runtime_not_idle", "agent_runtime_verify_failed"]
        : ["agent_runtime_not_idle"],
      retryDelayMs: field === "model" ? 400 : 0,
    });
  if (field === "permission") {
    const observed = (await running.get(paneId))?.status?.permission;
    try {
      return resolveClaudePermissionBaseline({ observed });
    } catch (error) {
      // 只有「状态栏读不到」值得再探测一次;「读到但不可往返」已经定案。
      if (String(error?.message ?? "") !== "verify_baseline_unknown") throw error;
    }
  }
  let probed = null;
  try {
    probed = await probeWithRetry();
  } catch (error) {
    throw wrapProbeFailure(error);
  }
  return resolveClaudeBaseline({ probed });
}

// —— claude 网关绑定(idempotent:库里的绑定已经是 via_gateway 才跳过)——
//
// 判据是**绑定**(`model library overview` 的 bindings[claude-code]
// .via_gateway),不能看网关目录里有没有 `kaya/` 行(目录行来自**库里的
// 模型**(provider 有 key 就有凭据),与「这个 agent 是否已接入」无关)。
export async function ensureClaudeBinding(ctx) {
  const overview = await readOnly.modelLibraryOverview().catch(() => null);
  const binding = overview?.bindings?.[AGENT_ID];
  if (binding?.via_gateway === true) return;
  await bindAgent(ctx, AGENT_ID); // gateway.mjs 的真实 UI 绑定流程
}

// —— A/B 两个并发 claude 实例(tab-strip agent 菜单真实启动)——
//
// 工作目录约束:隔离 PTY 的 seatbelt 只读白名单含系统目录 / install_roots /
// 运行 HOME,**不含 checkout**;claude(node)启动即 uv_cwd,目录不可读会
// 静默退出(与 kimi / codex 同款实测)。所以 agent tab 必须落在 $HOME
// (运行 HOME)—— 真实用户路径:新建 shell tab,cd ~,再从 tab-strip
// 启动 agent(新 tab 继承活动 tab 的 cwd)。
export async function launchClaudeTab(ctx) {
  const { signal } = ctx;
  // cwd == HOME 时 claude 的信任弹窗每次必现(home 目录的信任从不被
  // 记录)—— agent tab 必须落在 supervisor 预置的 `<runHome>/work`
  // (信任记录按 realpath 预置在 `.claude/.claude.json`)。
  await prepareWorkspaceTab({ ...ctx, workspaceCwd: `${ctx.runHome}/work` }); // 活动 tab = work 目录,agent 新 tab 继承它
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
  }, { signal, timeout: 90_000, code: "claude-agent-pane" });
}

export async function ensureTwoClaudeInstances(ctx) {
  const have = async () => (await running.list()).filter((a) => a.agentId === AGENT_ID && !a.origin).sort((x, y) => x.seq - y.seq);
  let agents = await have();
  while (agents.length < 2) {
    await launchClaudeTab(ctx);
    agents = await have();
  }
  return { aPane: agents[0].paneId, bPane: agents[1].paneId };
}

// —— 场景入口 ——
// claude-instances(setup 相,supervisor 在 claude 字段场景前自动前置):
// 登录 + provider + 绑定 + A/B 两个并发实例就绪。不判 diff —— 字段场景的
// 基线快照只在 A/B 稳定后取(native_harness 同口径:A/B 稳定 → 基线 →
// 操作)。
export async function runClaudeInstances(ctx) {
  const { signal } = ctx;
  await ensurePaidLogin(ctx);
  await ensureFixtureProvider(ctx);
  // Task 6P fix round 1(reviewer Important):与 fresh C / codex setup 同
  // 口径的**受控初始思考档** —— 共享 fixture 行的 thinking_default 经
  // 绑定 sync 投影成 claude settings.json 的 effortLevel(claude 的默认
  // 思考档)。单跑 claude 场景时 setup 相不建 → A 保持厂商内置默认档,
  // 与 C(medium)不可比。幂等(codexThinkingDefaultPlan 空计划零写入);
  // 全矩阵下 codex 场景已建 → 本步骤零写入,字段场景顺序不变。
  await ensureFixtureThinkingDefault(ctx);
  await ensureClaudeBinding(ctx);
  const { aPane, bPane } = await ensureTwoClaudeInstances(ctx);
  if (!ctx.deferIdle) {
    await waitIdle(aPane, { signal, requireModel: true, code: "claude-agent-idle" });
    await waitIdle(bPane, { signal, requireModel: true, code: "claude-agent-idle" });
  }
  return { ok: true, instances: 2 };
}

export async function runClaudeField(ctx, { field, target, mode = "forward" }) {
  if (!CLAUDE_FIELDS.includes(field)) throw new Error("scenario_error");
  const { signal } = ctx;
  await ensurePaidLogin(ctx);
  await ensureFixtureProvider(ctx);
  await ensureClaudeBinding(ctx);
  const { aPane, bPane } = await ensureTwoClaudeInstances(ctx);
  // A pane:model 字段要求状态栏模型段(比的是模型本身);thinking /
  // permission 不要求 —— Claude 无模型段,绑定兜底不是当轮真实证据,
  // A 自己 apply 后 verified 可能按实例代号作废(见 claudeIdleRequiresModel)。
  await waitIdle(aPane, { signal, requireModel: claudeIdleRequiresModel(field), code: "claude-agent-idle" });
  await waitIdle(bPane, { signal, requireModel: true, code: "claude-agent-idle" });

  const secondBefore = statusSummary((await running.get(bPane))?.status);
  // 实例代号(Rust 侧真实身份)是否存在:弹窗保存按钮在没有代号时恒禁用,
  // 这里只回布尔,不回代号本身。
  const instance = await readOnly.agentRuntimeInstance(aPane).catch(() => null);
  const instanceGenerationPresent =
    typeof instance?.generation === "string" && instance.generation.length > 0;

  if (field !== "model") {
    return runClaudeSessionField(ctx, {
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

  // 当轮**真实基线**(前向写入之前取证,只读原生探测):
  // - 前向:基线是必须的 —— 读不到(`verify_baseline_unknown`)或读到但
  //   不可往返(`verify_baseline_not_returnable`)都**零提交**(not_proven);
  // - 返回:基线是佐证(当前值应等于前向目标);探测失败如实记录
  //   `baselineProbeError`,不阻断返回本身(返回的证明是生产对返回目标的
  //   写后核验,不是这次探测)。
  let baseline = null;
  let baselineSource = null;
  let baselineProbeError = null;
  if (mode === "return") {
    try {
      const probed = await probeClaudeBaseline(ctx, aPane);
      baseline = probed.baseline;
      baselineSource = probed.baselineSource;
    } catch (error) {
      baselineProbeError = corroboratingProbeError(error);
    }
  } else {
    const probed = await probeClaudeBaseline(ctx, aPane);
    baseline = probed.baseline;
    baselineSource = probed.baselineSource;
  }

  // 目标:
  // - 前向:场景声明的模型 id(从 credential-ready 目录取别名);
  // - 返回:**它自己的前向**在当轮取到的真实基线别名(supervisor 传
  //   进来);本轮没有前向 → 零提交 not_proven(fix round 1,controller
  //   升级 Important:不回退场景声明目标,不拿它自证 proven)。
  let goal = null;
  if (mode === "return") {
    goal = claudeReturnGoal({ returnTarget: ctx.returnTarget, candidates });
  } else {
    const requested = pool.find((r) => r.model_id === target)?.alias ?? null;
    if (!requested) {
      // 数据层明确证明目标不在 credential-ready 闭集 → unsupported(零写入)。
      throw new Error("verify_target_not_in_closed_set");
    }
    // 前向场景允许在「目标 == 基线」时换一个候选集合里的别的值,避免
    // 无变化提交(返回场景走上面的闸,不替换)。
    goal = claudeModelGoal({ requested, baseline, options: candidates, allowSubstitute: true });
  }

  // 生效判据:生产核验值 = **别名**(apply 后 registry 的已核验运行时状态
  // 并入状态栏;Claude 状态栏没有模型段,这是生产投影能给出的最强证据)。
  const matches = (v) => v === goal;

  let apply;
  try {
    apply = await applyField(ctx, aPane, "model", async (select) => {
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
    // 该字段**当轮真实基线**(只读原生探测的目录别名)。返回场景据此
    // 恢复前向之前的值;基线来源一并带出,报告据此判断基线证据强度。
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
 * thinking / permission 的字段场景(Task 6K)。
 *
 * 生效路径是**生产已验收的原生适配**:thinking 走 `/effort` slider 左右
 * 导航 + `s`(session-only;Enter 会写成默认档位,绝不用),Permission 走
 * Shift+Tab 有界循环(当前模式读不到绝不盲按)—— 都在 Rust 生产适配器
 * (`agent_runtime/claude.rs`)里,本页只经生产弹窗的真实控件提交字段并读
 * 生产投影;「是否真的生效」由生产侧写出的
 * `runtime_apply_field field=… result=applied` 裁决(Node 侧)。
 *
 * 基线口径(brief):thinking 基线必须来自当轮生产只读原生证据(重开
 * `/effort` 的当前档位);Permission 基线可用生产 watcher 的新鲜状态栏
 * 精确值(权限段是真实屏幕解析)。返回目标 = supervisor 传入的当轮前向
 * 真实基线;standalone return 缺 baseline 由 `claudeReturnGoal` 零提交
 * `verify_baseline_unknown`(not_proven)。
 *
 * **只提交一次,不重试**:error 相位如实返回真实失败证据(结局 / 尝试
 * 次数 / 第一次的固定错误码),由人判断要不要重试 —— 场景可见码分不出
 * 「零字节拒写」与「已写但核验失败」,重试会拼出半份许可。
 */
async function runClaudeSessionField(
  ctx,
  { field, target, mode, aPane, bPane, secondBefore, instanceGenerationPresent },
) {
  const { signal } = ctx;

  // 当轮**真实基线**(前向写入之前取证):
  // - 前向:基线是必须的 —— 读不到(`verify_baseline_unknown`)或读到但
  //   不可往返(`verify_baseline_not_returnable`)都**零提交**(not_proven);
  // - 返回:基线是佐证(当前值应等于前向目标);探测失败如实记录
  //   `baselineProbeError`,不阻断返回本身(返回的证明是生产对返回目标的
  //   写后核验,不是这次探测)。
  let baseline = null;
  let baselineSource = null;
  let baselineProbeError = null;
  if (mode === "return") {
    try {
      const probed = await probeClaudeBaseline(ctx, aPane, field);
      baseline = probed.baseline;
      baselineSource = probed.baselineSource;
    } catch (error) {
      baselineProbeError = corroboratingProbeError(error);
    }
  } else {
    const probed = await probeClaudeBaseline(ctx, aPane, field);
    baseline = probed.baseline;
    baselineSource = probed.baselineSource;
  }

  // 生效判据:生产投影值 = 目标逐字。permission 的已核验运行时状态并入
  // 状态栏(真实屏幕解析,读得到);thinking 不在状态栏上 —— applied 的
  // 最终裁决是 Rust `runtime_apply_field`,这里的 `readApplied` 只是投影
  // 佐证(与 codex 的 thinking / permission 同款口径)。
  let goal = null;
  const matches = (v) => v === goal;
  let apply;
  try {
    apply = await applyField(ctx, aPane, field, async (select) => {
      try {
        // 候选取值 = 生产弹窗的下拉候选(数据层闭集 ∩ 当前模型有效集合)。
        const options = await ui.optionValues(select);
        if (mode === "return") {
          // 返回目标(= 前向当轮真实基线)必须仍在生产候选集合里 ——
          // 不在 = 数据层明确证明不可选(unsupported 语义,零提交);
          // 缺 returnTarget(standalone return)→ 零提交
          // `verify_baseline_unknown`(not_proven 语义,fix round 1)。
          goal = claudeReturnGoal({ returnTarget: ctx.returnTarget, candidates: options });
        } else {
          const plan = resolveClaudeFieldTarget({
            requested: target,
            baseline,
            options,
            // 前向场景允许在「目标 == 基线」时换一个候选集合里的别的值,
            // 避免无变化提交(返回场景走上面的闸,不替换)。
            allowSubstitute: true,
          });
          goal = plan.target;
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
    // 该字段**当轮真实基线**(thinking = 只读原生探测;permission = 状态栏
    // 精确值 / 探测)。返回场景据此恢复前向之前的值;基线来源一并带出,
    // 报告据此判断基线证据强度。没有第三档:历史默认不是当轮证据。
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
