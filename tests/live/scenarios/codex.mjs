// Task 6H: codex model 字段场景(页面) —— 真实模型库 → 网关绑定 → 两个真实
// codex PTY → AgentRuntimeConfigDialog 真实控件提交 model 字段(生产待生效
// 队列)。页面职责红线(与 kimi.mjs 同款):
//   - 只做真实 UI setup(登录 seam / 模型库编辑 / 网关绑定 / 启动 agent)
//     与生产只读投影读取;
//   - A 上经**生产弹窗的真实控件**提交字段(不自由 invoke、不手改配置);
//   - 返回非敏感原始证据 { applied, secondInstanceBefore,
//     secondInstanceAfter, nativeEvidenceTypes, version };
//   - 不算 verdict、不碰配置、不读 token、不启动 C —— 那些全是 Node 侧。
//
// **只做 model 字段**:Codex 的 `/model <kaya/<slug>>` 是**当前会话**直参
// (session-only),生产核验走**新鲜 `/status` 的完整行锚点**
// (`provider 名 (模型 id)`),不足时按生产适配器重开 `/model` picker 读
// 目标行的 `(current)`。命令回显与历史 transcript 都**不算** applied ——
// 因此本页只提交字段并读**状态**;「是否真的生效」由生产侧写出的
// `runtime_apply_field field=model result=applied` 裁决(Node 侧)。
//
// Task 6I:追加 thinking / permission 字段(同样是**当前会话直参**:
// `/model --reasoning=<档位>` 与 `/permissions :workspace
// --reviewer=user` / `/permissions :read-only`),核验走**生产适配器**读
// 的新鲜 `/status`(reasoning 后缀 / `Permissions:` 精确值),不足时才走
// 生产 picker 的 current 标记。**历史 transcript / 输入回显不算**。
// 这两个字段**不上状态栏** → 前向 baseline / 返回当前值 / fresh C 默认
// 一律取**当轮只读原生探测**(Rust 侧 `agent_runtime_native_field_probe`,
// 新鲜 `/status` 同款证据口径);历史默认(medium / auto)不是当轮证据,
// 绝不冒充基线;探测缺失 / 读到闭集外的真实值("unknown")一律 not_proven。
import { ui, readOnly, running, statusSummary, openSettingsTab } from "../webdriver-page.mjs";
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
import { PROBE_ERROR_CODES_WITH_BRIDGE } from "./probe-error-codes.mjs";
import { probeStageOf } from "./probe-stages.mjs";
import { waitProbeIdleEdge } from "./idle-edge.mjs";
import { join } from "node:path";

// 兼容 re-export(实现已提取为 agent 无关的 idle-edge.mjs;claude 6P
// fix round 4 起同源复用,codex.test.mjs 的导入路径不变)。
export { waitProbeIdleEdge };

export const AGENT_ID = "codex";

/** 本场景覆盖的三个原生字段(与生产 `RuntimeConfigField` 同名)。 */
export const CODEX_FIELDS = ["model", "thinking", "permission"];

// —— 受控初始状态(fixture setup,controller fix round 3 书面裁决)——
//
// 为测产品 session-only 往返,在 A/B/C 启动前与配置快照前**显式**建立
// 所有实例共享的受控初始状态 thinking=medium、permission=auto(controller
// 裁决)。这**不证明厂商出厂默认**(出厂是 none / granular),报告必须披露
// 该覆盖边界。probe 仍当轮真实读 `/status`;不得把 medium/auto 写进
// probe 返回值,不得跳过真实探测。
//
// thinking=medium 经 Settings 模型编辑器写入绑定模型行的
// `thinking_default`(驱动 catalog `default_reasoning_level` 与 profile
// `model_reasoning_effort`,绑定 sync 的 covers 检查强制一致);只动
// codex 绑定模型(live-a),Kimi 场景不调用本步骤(Kimi 已验收行为不变)。

/** 受控初始思考档(闭集内固定值)。 */
export const CODEX_THINKING_DEFAULT = "medium";

/** 受控初始思考档落在哪个模型行(codex 绑定模型;live-b 不动)。 */
const CODEX_THINKING_DEFAULT_MODEL = "live-a";

/**
 * Codex 字段场景的 A pane idle 闸是否要求状态栏模型段(纯函数;6P
 * fix round 2)。与 claude 的 `claudeIdleRequiresModel` 同口径:codex
 * 投影的模型段只有两条非屏幕来源(已核验运行时状态 / 模型库绑定兜底
 * 补发),都不是 thinking / permission 的当轮字段证据(字段证据 = 当轮
 * 只读原生探测 `/status`);A 自己 apply 后 verified 可能按实例代号被
 * 作废(spec §7,正确行为),此后补发又只在模型库变更时触发 → 投影
 * 模型段可能长期缺失(controller run 84f3bc85db0a 实证:waitIdle
 * requireModel 空等 120s,而权限 / 思考字段证据与模型段无关)。model
 * 字段与 fresh-default 比的就是模型本身 → 仍要求;B 实例无 apply,
 * verified 不在其窗口内作废,闸不变。
 */
export function codexIdleRequiresModel(field) {
  return field === "model";
}

/**
 * 受控初始思考档的写入计划(纯函数;可回归):哪些模型行需要把
 * `thinking_default` 设为 medium。已设 → 空计划(幂等,零写入);
 * 目标行不在 → 空计划(不猜)。
 */
export function codexThinkingDefaultPlan(models) {
  const target = (Array.isArray(models) ? models : []).find(
    (m) => m && m.id === CODEX_THINKING_DEFAULT_MODEL,
  );
  if (!target) return [];
  if (target.thinking_default === CODEX_THINKING_DEFAULT) return [];
  return [{ id: CODEX_THINKING_DEFAULT_MODEL, thinkingDefault: CODEX_THINKING_DEFAULT }];
}

/**
 * 建立受控初始思考档(真实 Settings UI 路径,幂等):live-a 行的
 * `thinking_default` 不是 medium 时,打开 provider 编辑器把它设为
 * medium 并保存;已是 → 零写入。绑定 sync 随后把 medium 投影进
 * catalog 与 profile(covers 检查强制一致)。
 *
 * 这是 **fixture 级**的受控初始状态,不是 codex 专属(Task 6P):模型行
 * 的 `thinking_default` 同时驱动 codex 的 `model_reasoning_effort` 与
 * claude 的 `effortLevel`(agent_model_sync 的 covers 投影,实测
 * agent_model_sync.rs::sync_claude_reapplies_kaya_written_thinking_effort_
 * values)。`--all-agents` 全矩阵下 A 的 HOME 里 codex 场景先把它设为
 * medium → claude A 的默认档 = medium;claude 的 fresh C 必须同口径
 * 建立(否则 C 读到厂商内置默认,与 A 的当轮真实基线不可比,controller
 * run c470966f96e8 实证 A=medium / C=high)。fresh-default.mjs 的
 * codex / claude C 都在绑定前调用本步骤。
 */
export async function ensureFixtureThinkingDefault(ctx) {
  const { signal } = ctx;
  const lib = await readOnly.modelLibraryList().catch(() => []);
  const provider = (Array.isArray(lib) ? lib : []).find(
    (p) => p && Array.isArray(p.models) && p.models.some((m) => m && m.id === CODEX_THINKING_DEFAULT_MODEL),
  );
  const plan = codexThinkingDefaultPlan(provider?.models ?? []);
  if (plan.length === 0) return;
  await openSettingsTab("models", { signal });
  // 桌面列表项可见 → 点它;窄屏不可见 → 走 mobile provider picker
  // （真实 run fdfc11fa2bcf:直接点列表项会 wait_for_timeout）。
  await ui.openProviderEditor(provider.id, { signal });
  // 找到 live-a 行(与 ensureModelRow 同款行扫描),把默认档设为 medium。
  await ui.waitTestId("settings-model-id-0", { signal, timeout: 15_000 });
  let rowIndex = -1;
  for (let i = 0; i < 16; i++) {
    const input = ui.byTestId(`settings-model-id-${i}`);
    if (!(await ui.visible(input))) break;
    if ((await input.getValue()) === CODEX_THINKING_DEFAULT_MODEL) {
      rowIndex = i;
      break;
    }
  }
  if (rowIndex < 0) throw new Error("wait_for_timeout:settings-model-default-row");
  const select = await ui.waitTestId(`settings-model-effort-default-${rowIndex}`, { signal });
  await ui.selectOption(select, (o) => o.value === CODEX_THINKING_DEFAULT);
  await ui.clickTestId("settings-detail-save", { signal });
  // 保存落定:库回读必须看到 medium。
  await ui.waitFor(async () => {
    const lib2 = await readOnly.modelLibraryList().catch(() => null);
    const p = (Array.isArray(lib2) ? lib2 : []).find((c) => c && c.id === provider.id);
    return p?.models?.find((m) => m.id === CODEX_THINKING_DEFAULT_MODEL)?.thinking_default === CODEX_THINKING_DEFAULT
      ? true
      : null;
  }, { signal, timeout: 30_000 });
}

/**
 * Codex 字段的**基线**解析(纯函数;可回归)。
 *
 * codex 的思考 / 权限**不上状态栏**(watcher 的 codex status_patterns 只
 * 解析 model)→ 生产只读投影上读不到会话里的当前值。基线按证据强度取:
 *
 * 1. `observed` —— 生产投影里的实测值(真实会话值);
 * 2. `probed` —— **当轮只读原生探测**的值(新鲜 `/status` 的 reasoning
 *    后缀 / `Permissions:` 精确值,经 Rust 侧 Driver 全套闸采集;
 *    `"unknown"` = 读到真实值但不在闭集)。
 *
 * 两个都拿不到 → 基线不可知(`verify_baseline_unknown`,不猜)。
 * **没有第三档**:历史默认(medium / auto)不是当轮证据,绝不冒充基线。
 */
export function resolveCodexBaseline({ observed = null, probed = null }) {
  // 投影值先过占位语义:非空但只是占位(`-` / `n/a` / 空白)不是当轮证据,
  // 必须让位给原生探测(否则一次可恢复的读缺口会被报成「不可往返」)。
  if (!isStatusPlaceholder(observed)) {
    return { baseline: observed, baselineSource: "projection" };
  }
  if (typeof probed === "string" && probed.length > 0) {
    return { baseline: probed, baselineSource: "native_probe" };
  }
  throw new Error("verify_baseline_unknown");
}

/**
 * 探测命令可能带回的**固定**错误码闭集(零正文;自由文本绝不外泄)。
 *
 * fix round 1(controller run 08f237729e72 的教训):探测失败曾被吞成笼统
 * 的 `verify_baseline_unknown`,报告无法分辨 verify_failed /
 * instance_changed / not_idle / read_only_failed —— 固定码必须原样带出,
 * 但只限这张闭集。
 *
 * **单一来源**(2026-11-14 #185):闭集住在 `probe-error-codes.mjs`,页面桥
 * (`verify-scope.mjs`)与场景侧读同一份 —— 两处各存一份字面量迟早漂移,
 * 漂移会把真机失败静默降级成 `read_only_failed`。场景侧的闭集 =
 * 后端探测码 + 桥兜底码(`read_only_failed` / `read_only_rejected`)。
 */
export const PROBE_ERROR_CODES = PROBE_ERROR_CODES_WITH_BRIDGE;

/** 桥 / 命令返回的固定错误码;闭集外(自由文本 / 非 Error)一律归
 * `read_only_failed`,不外泄。 */
export function probeErrorCode(error) {
  const code = typeof error?.message === "string" ? error.message : "";
  return PROBE_ERROR_CODES.includes(code) ? code : "read_only_failed";
}

/** 探测失败的场景抛出:场景失败码不变(not_proven),固定错误码挂在
 * `probeError` 上随证据带出(supervisor 侧再过同一道闭集);固定阶段码
 * (fix round 5,闭集校验)挂 `probeStage`,让报告分得清失败落在哪个桥
 * 边界(run 714ea563c775:两个不同边界的失败 outward 都只剩
 * read_only_failed)。 */
export function wrapProbeFailure(error) {
  const wrapped = new Error("verify_baseline_unknown");
  wrapped.probeError = probeErrorCode(error);
  wrapped.probeStage = probeStageOf(error?.probeStage);
  return wrapped;
}

/** 返回模式的佐证基线探测失败码(reviewer minor,fix round 2/3):优先取
 * `probeError`,但它也必须过 `PROBE_ERROR_CODES` 闭集(不依赖页面自觉);
 * 否则取场景自报的固定 message(throw 点全部是场景固定码,无自由文本
 * 路径);都没有才归 `read_only_failed`。 */
export function corroboratingProbeError(error) {
  const probeCode = typeof error?.probeError === "string" ? error.probeError : "";
  if (PROBE_ERROR_CODES.includes(probeCode)) return probeCode;
  return typeof error?.message === "string" && error.message.length > 0
    ? error.message
    : "read_only_failed";
}

/**
 * fresh C 的逐字段只读探测(fix round 4):thinking / permission **独立**
 * 探测,一个字段失败不阻断另一个字段的证据(controller run
 * 9d5c9ee2e623 的教训:C 的 thinking 探测失败把 permission 一起吞掉,
 * supervisor 只收到整个 null,报告完全看不到原因)。
 *
 * 逐字段记**实际值**(闭集 token 或固定 `"unknown"`)或**固定错误码**
 * (过 `PROBE_ERROR_CODES` 闭集,自由文本一律归 `read_only_failed`,
 * 绝不外泄);缺值 / unknown / 不一致仍由 supervisor 判不 proven,这里
 * 不猜、不换档。`probe(field)` 注入以便契约测试。
 *
 * fix round 5(run 714ea563c775):逐字段收集**固定阶段码**(闭集,
 * `error.probeStage` 经 `probeStageOf` 校验,缺省/闭集外记 null);两个
 * 字段之间可注入 `settle`(C 的实测根因:第一个探测的 /status 渲染让
 * pane 离开 idle,第二个探测被空闲闸正确拒成 not_idle —— 探测之间必须
 * 等 pane 回到 idle,与生产闸无关,只是真实时序)。
 */
export async function probeCodexNativeFields(probe, { settle = null } = {}) {
  const values = { thinking: null, permission: null };
  const errors = { thinking: null, permission: null };
  const stages = { thinking: null, permission: null };
  const fields = ["thinking", "permission"];
  for (const [index, field] of fields.entries()) {
    try {
      values[field] = await probe(field);
    } catch (error) {
      errors[field] = probeErrorCode(error);
      stages[field] = probeStageOf(error?.probeStage);
    }
    if (index < fields.length - 1 && settle !== null) await settle();
  }
  return { values, errors, stages };
}

// —— Task 6N:探测前的「真实新 idle 边沿」等待(controller run
// d79a0a862b3b 实证;实现为 agent 无关的 idle-edge.mjs,claude 6P
// fix round 4 起同源复用)——
//
// C 的 permission 探测(上一字段 thinking 探测后 106ms)被生产空闲闸
// 正确拒成 not_idle:thinking 探测的 /status 块留在屏上,投影仍报**旧**
// idle(watcher 无新 emit),生产注册表的 Idle 证明因帧尾不匹配已判 Busy。
// 投影轮询(waitIdle)看到的是旧边沿,等不到这个状态。A 侧同理:上一
// 字段场景 apply 后 codex 后台工作使 pane 在场景级 waitIdle **之后**转
// busy(busy emit 在探测前 14ms 到达)。
//
// 等待锚点与超时语义见 idle-edge.mjs;零墙钟(轮询 + 有界超时),零闸
// 放宽。busy 边沿 / 旧于 flush 的 idle 边沿一律不放行;超时 fail-closed
// (场景记 not_proven,不猜)。

/** C 的探测间 settle(Task 6N):等真实新 idle 边沿(见 idle-edge.mjs)。 */
export function codexProbeSettle(ctx, paneId) {
  return waitProbeIdleEdge({
    logsDir: join(ctx.runHome, ".kaya", "logs"),
    paneId,
    signal: ctx.signal,
  });
}

// —— Task 6N fix round 4:探测后的「同源 runtime idle proof 重签」等待 ——
//
// controller run eddaf8fb8c4c 字节级时间线:permission 探测(40.995 标记,
// 41.236/41.483 两次 flush,43.482 driver gate 收尾)全程落在 watcher 轮询
// 间隙;40.788 的 idle emit 是**探测前**最后一次迁移 → round 3 的
// IdleStore settle 首轮查询(43.521)读到的是 40.788 探测前的旧入列,
// 立即放行;而 42.8 轮 poll 已因探测活动把稳定性计数清零、注册表证明被
// 清除(replace_runtime_idle_proofs 缺失即清除)→ 43.655 dispatch
// `watcher_reports_idle` 帧闸不过 → agent_runtime_not_idle 拒写 → 队列
// 等一条永不来的 store 边沿 → 240s 超时(config-queue-settled)。
// 根因:IdleStore 入列是迁移事件驱动、无采样时刻/序号;dispatch 帧闸消费
// 的是注册表 proof(常驻 watcher 每轮 poll 静默重签,同一观察链)——
// 两者不同源。round 3 的「pane 在 IdleStore」不能证明「证明已按探测后
// 帧重签」。修复:等**与 dispatch 完全同源**的新证明 —— 注册表 proof 的
// 全局单调签发序号 sample_seq 晚于探测后首次查询锚到的序号
// (`agent_runtime_idle_proof_now`,isolated-test 只读,结构元数据)。
// 零墙钟(轮询只读命令 + 有界超时)、零闸放宽、不碰队列、单次保存不变。
const IDLE_PROOF_POLL_MS = 500;

export async function codexIdleProofSettle({
  paneId,
  idleProof,
  signal,
  timeoutMs = 60_000,
  intervalMs = IDLE_PROOF_POLL_MS,
  sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
  now = () => Date.now(),
}) {
  if (typeof paneId !== "string" || paneId.length === 0) throw new TypeError("invalid paneId");
  if (typeof idleProof !== "function") throw new TypeError("invalid idleProof");
  const deadline = now() + timeoutMs;
  let anchorSeq; // undefined = 尚未锚定(首次**成功**读才消耗锚)
  for (;;) {
    if (signal?.aborted) throw new DOMException("aborted", "AbortError");
    let status = null;
    try {
      status = await idleProof();
    } catch {
      status = null; // 读失败 = 尚未可证,继续轮询,不臆造、不消耗锚
    }
    if (status && typeof status === "object") {
      const seq = Number.isFinite(status.sample_seq) ? status.sample_seq : null;
      // 形状闸:present=true 必须有具体序号;非法形状按读失败处理。
      const wellFormed = status.present === true ? seq !== null : true;
      if (wellFormed) {
        if (anchorSeq === undefined) {
          // 锚定(探测后首次成功读):present=false → 锚 null(此刻无证明,
          // 之后任何新证明都晚于此刻);present=true → 锚该序号(可能是
          // 探测前旧证明,必须等严格更新的签发)。
          anchorSeq = seq;
        } else {
          const fresh = status.present === true
            && (anchorSeq === null || seq > anchorSeq);
          if (fresh) return;
        }
      }
    }
    if (now() >= deadline) throw new Error("wait_for_timeout:codex-idle-proof");
    await sleep(intervalMs);
  }
}

/** 探测后的保存前 settle:等注册表 Idle 证明按探测后当前帧重签。 */
export function codexPostProbeSettle(ctx, paneId) {
  return codexIdleProofSettle({
    paneId,
    signal: ctx.signal,
    idleProof: () => readOnly.idleProof(paneId),
  });
}

/**
 * 投影状态里的**非值占位**白名单(2026-11-14 #185)。
 *
 * 为什么需要它:TUI 在「该项被隐藏 / 不适用」时会画出占位符而不是真实
 * 值;生产 watcher 如实把读到的文本投影进 `status`,于是 `status.thinking`
 * 可能是 `"-"` 这种**非空但不是值**的串。旧实现只判「非空字符串」,占位
 * 值会挡住只读原生探测的 fallback,把一次可恢复的读缺口变成
 * `verify_baseline_not_returnable`(看起来像「数据层证明不可往返」)。
 *
 * 语义:占位 = **没读到**(不是值、不是证据)。仍按 not_proven 收口 ——
 * 绝不把占位当基线,也绝不用历史默认档补位。
 */
export const STATUS_PLACEHOLDER_TOKENS = Object.freeze(["-", "–", "—", "n/a"]);

/** 该投影值是否是占位(空白 / 占位 token,大小写不敏感)。 */
export function isStatusPlaceholder(value) {
  if (typeof value !== "string") return true;
  const trimmed = value.trim();
  if (trimmed === "") return true;
  return STATUS_PLACEHOLDER_TOKENS.includes(trimmed.toLowerCase());
}

/**
 * 当轮真实基线(异步):投影优先,否则只读原生探测。
 *
 * 探测失败(固定错误码)→ `verify_baseline_unknown`(not_proven),
 * 固定码经 `probeError` 带出;探测返回 `"unknown"`(读到真实值但不在
 * 闭集)→ 基线不可作为往返锚点(`verify_baseline_not_returnable`,
 * not_proven)—— 两种缺口严格区分。
 *
 * 投影里的**占位值**(见 [`isStatusPlaceholder`])不算「读到了」:按没读到
 * 处理,继续走原生探测 fallback;两者都拿不到仍是 not_proven。
 */
export async function probeCodexBaseline(ctx, paneId, field) {
  const projected = (await running.get(paneId))?.status?.[field];
  const observed = isStatusPlaceholder(projected) ? null : projected;
  if (observed !== null) return resolveCodexBaseline({ observed });
  let probed = null;
  try {
    probed = await readOnly.nativeFieldProbe(paneId, field);
  } catch (error) {
    throw wrapProbeFailure(error);
  }
  if (probed === "unknown") throw new Error("verify_baseline_not_returnable");
  return resolveCodexBaseline({ probed });
}

/**
 * Codex 字段的**目标**解析(纯函数;可回归)。
 *
 * 复用共享的候选选择口径(数据层闭集 ∩ 当前模型有效集合 = 生产弹窗的
 * 下拉候选),额外加一条 Codex 专属闸:
 *
 * - **基线必须在候选集合里** —— 基线是「要恢复成什么」的锚点;它不在
 *   生产投影给出的闭集里 = 读到但不可作为返回目标 → 不猜
 *   (`verify_baseline_not_returnable`,零提交);
 * - 目标不在候选集合里 = 数据层明确证明不在闭集 → `verify_target_not_in_closed_set`
 *   (unsupported 语义,零写入);
 * - **返回场景不替换目标**(替换等于没返回);前向场景允许「目标 == 基线」
 *   时换一个候选集合里的别的值(避免无变化提交)。
 */
export function resolveCodexFieldTarget({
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

// —— codex 网关绑定(idempotent:库里的绑定已经是 via_gateway 才跳过)——
//
// 判据是**绑定**(`model library overview` 的 bindings[codex].via_gateway),
// 不能看网关目录里有没有 `kaya/` 行:目录行来自**库里的模型**(provider 有
// key 就有凭据),与「这个 agent 是否已接入」无关。
export async function ensureCodexBinding(ctx) {
  const overview = await readOnly.modelLibraryOverview().catch(() => null);
  const binding = overview?.bindings?.[AGENT_ID];
  if (binding?.via_gateway === true) return;
  await bindAgent(ctx, AGENT_ID); // gateway.mjs 的真实 UI 绑定流程
}

// —— A/B 两个并发 codex 实例(tab-strip agent 菜单真实启动)——
//
// 工作目录约束:隔离 PTY 的 seatbelt 只读白名单含系统目录 / install_roots /
// 运行 HOME,**不含 checkout**;codex(node)启动即 uv_cwd,目录不可读会静默
// 退出(实测:error: failed to start shell: EPERM ... uv_cwd)。所以 agent tab
// 必须落在 $HOME(运行 HOME)—— 真实用户路径:新建 shell tab,cd ~,再从
// tab-strip 启动 agent(新 tab 继承活动 tab 的 cwd)。
export async function launchCodexTab(ctx) {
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
  }, { signal, timeout: 90_000, code: "codex-agent-pane" });
}

export async function ensureTwoCodexInstances(ctx) {
  const have = async () => (await running.list()).filter((a) => a.agentId === AGENT_ID && !a.origin).sort((x, y) => x.seq - y.seq);
  let agents = await have();
  while (agents.length < 2) {
    await launchCodexTab(ctx);
    agents = await have();
  }
  return { aPane: agents[0].paneId, bPane: agents[1].paneId };
}

/**
 * A 当前模型值 → **别名**的归一。
 *
 * codex 的状态行(空闲帧 `<model> · <cwd>`)在网关形态下显示的是网关别名
 * (`kaya/<slug>`),而**未核验**时 watcher 的绑定兜底给的是**模型 id**
 * (`live-a`)。两种形态都指向同一个模型,判「是不是当前值」时必须都认 ——
 * 否则「已经是目标模型」会被误判成「变了」(白写一次),或反过来把
 * 无变化提交当成真变更。
 */
export function normalizeModelValue(value, rows) {
  if (typeof value !== "string" || value.length === 0) return null;
  const byAlias = rows.find((r) => r.alias === value);
  if (byAlias) return byAlias.alias;
  const byId = rows.find((r) => r.model_id === value);
  return typeof byId?.alias === "string" && byId.alias.length > 0 ? byId.alias : null;
}

// —— 场景入口 ——
// codex-instances(setup 相,supervisor 在 codex 字段场景前自动前置):
// 登录 + provider + 绑定 + A/B 两个并发实例就绪。不判 diff —— 字段场景的
// 基线快照只在 A/B 稳定后取(native_harness 同口径:A/B 稳定 → 基线 → 操作)。
export async function runCodexInstances(ctx) {
  const { signal } = ctx;
  await ensurePaidLogin(ctx);
  await ensureFixtureProvider(ctx);
  // 受控初始状态(controller fix round 3 裁决):先建 thinking=medium,
  // 再绑定(绑定 sync 把 medium 投影进 catalog 与 profile)。
  await ensureFixtureThinkingDefault(ctx);
  await ensureCodexBinding(ctx);
  const { aPane, bPane } = await ensureTwoCodexInstances(ctx);
  if (!ctx.deferIdle) {
    await waitIdle(aPane, { signal, requireModel: true, code: "codex-agent-idle" });
    await waitIdle(bPane, { signal, requireModel: true, code: "codex-agent-idle" });
  }
  return { ok: true, instances: 2 };
}

export async function runCodexField(ctx, { field, target, mode = "forward" }) {
  if (!CODEX_FIELDS.includes(field)) throw new Error("scenario_error");
  const { signal } = ctx;
  await ensurePaidLogin(ctx);
  await ensureFixtureProvider(ctx);
  await ensureFixtureThinkingDefault(ctx);
  await ensureCodexBinding(ctx);
  const { aPane, bPane } = await ensureTwoCodexInstances(ctx);
  // A pane:model 字段要求状态栏模型段(比的是模型本身);thinking /
  // permission 不要求 —— 字段证据是当轮只读原生探测,投影模型段
  // (verified/绑定兜底)可能按 spec §7 作废后长期缺失(见
  // codexIdleRequiresModel)。
  await waitIdle(aPane, { signal, requireModel: codexIdleRequiresModel(field), code: "codex-agent-idle" });
  await waitIdle(bPane, { signal, requireModel: true, code: "codex-agent-idle" });

  const secondBefore = statusSummary((await running.get(bPane))?.status);
  // 实例代号(Rust 侧真实身份)是否存在:弹窗保存按钮在没有代号时恒禁用,
  // 这里只回布尔,不回代号本身。
  const instance = await readOnly.agentRuntimeInstance(aPane).catch(() => null);
  const instanceGenerationPresent =
    typeof instance?.generation === "string" && instance.generation.length > 0;

  if (field !== "model") {
    return runCodexSessionField(ctx, {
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

  // A 当轮**真实基线**:当前生效的模型(状态值,归一到别名)。
  const currentValue = (await running.get(aPane))?.status?.model ?? null;
  const currentAlias = normalizeModelValue(currentValue, pool);
  if (!currentAlias) throw new Error("verify_baseline_unknown");

  // 目标:
  // - 前向:场景声明的模型 id(从 credential-ready 目录取别名);
  // - 返回:**它自己的前向**在当轮取到的基线别名(supervisor 传进来);
  //   本轮没有前向 → 用场景声明的出厂默认目标(不盲等、不猜)。
  const requested = mode === "return"
    ? (typeof ctx.returnTarget === "string" && ctx.returnTarget.length > 0
        ? ctx.returnTarget
        : pool.find((r) => r.model_id === target)?.alias ?? null)
    : pool.find((r) => r.model_id === target)?.alias ?? null;
  if (!requested) {
    // 数据层明确证明目标不在 credential-ready 闭集 → unsupported(零写入)。
    throw new Error("verify_target_not_in_closed_set");
  }

  // 返回场景**不替换**目标(替换等于没返回);前向场景允许在「目标 ==
  // 基线」时换一个候选集合里的别的值,避免无变化提交。
  const allowSubstitute = mode !== "return";
  const goal = selectFieldTarget({ requested, baseline: currentAlias, options: candidates, allowSubstitute });
  const targetRow = pool.find((r) => r.alias === goal) ?? rows.find((r) => r.alias === goal) ?? null;
  const targetModelId = targetRow?.model_id ?? null;

  // 生效判据:生产核验值 = **别名**(已核验事实)或**完整行锚点**
  // (`provider 名 (模型 id)`,屏幕解析形态)。两者都不是命令回显。
  const matches = (v) =>
    typeof v === "string" &&
    (v === goal || (targetModelId !== null && v.includes(`(${targetModelId})`)));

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
    // 该字段**当轮真实基线**(别名)。返回场景据此恢复前向之前的值。
    baselineValue: currentAlias,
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
 * thinking / permission 的字段场景(Codex 的**当前会话直参**)。
 *
 * - 生效路径:`/model --reasoning=<档位>` 与 `/permissions :workspace
 *   --reviewer=user` / `/permissions :read-only`(生产适配器的闭集映射);
 * - 生效核验:**生产适配器**读的新鲜 `/status`(reasoning 后缀 /
 *   `Permissions:` 精确值),不足时生产 picker 的 current 标记 —— 历史
 *   transcript 与输入回显都不算;本页只提交字段并读**生产投影**的状态,
 *   「是否真的生效」由生产侧写出的
 *   `runtime_apply_field field=… result=applied` 裁决(Node 侧)。
 *
 * **只提交一次,不重试**:error 相位如实返回真实失败证据(结局 / 尝试
 * 次数 / 第一次的固定错误码),由人判断要不要重试 —— 场景可见码分不出
 * 「零字节拒写」与「已写但核验失败」,重试会拼出半份许可。
 */
async function runCodexSessionField(
  ctx,
  { field, target, mode, aPane, bPane, secondBefore, instanceGenerationPresent },
) {
  const { signal } = ctx;

  // Task 6N:基线探测前等「真实新 idle 边沿」。controller run d79a0a862b3b
  // 实证:上一字段场景的 apply 后 codex 后台工作使 pane 在场景级
  // waitIdle **之后**转 busy(busy emit 在探测前 14ms 到达),探测撞生产
  // 空闲闸 not_idle。生产闸零放宽;取证前按 app_log 锚定 watcher 重新
  // 签发的 Idle 证明(与闸同源,见 waitProbeIdleEdge)。
  await codexProbeSettle(ctx, aPane);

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
      const probed = await probeCodexBaseline(ctx, aPane, field);
      baseline = probed.baseline;
      baselineSource = probed.baselineSource;
    } catch (error) {
      // reviewer minor:优先取 probeError(wrapProbeFailure 校验过的真实
      // 固定码),不再丢成笼统 read_only_failed。
      baselineProbeError = corroboratingProbeError(error);
    }
  } else {
    const probed = await probeCodexBaseline(ctx, aPane, field);
    baseline = probed.baseline;
    baselineSource = probed.baselineSource;
  }

  // 目标:
  // - 前向:场景声明的档位 / preset;
  // - 返回:**它自己的前向**在当轮取到的真实基线(supervisor 传进来);
  //   本轮没有前向 → 基线不可知(不猜、不用历史默认)。
  const requested = mode === "return"
    ? (typeof ctx.returnTarget === "string" && ctx.returnTarget.length > 0
        ? ctx.returnTarget
        : null)
    : target;
  if (mode === "return" && requested === null) {
    throw new Error("verify_baseline_unknown");
  }

  let goal = null;
  const matches = (v) => v === goal;
  // 探测后的 IdleStore 重稳定(controller run 0bb0669b13f2 实证):探测改
  // 了帧,注册表 Idle 证明每轮 poll 静默刷新但无任何事件;立刻保存会撞
  // 帧闸(not_idle 拒写),而队列 blocked 等的 store 边沿在「探测短于
  // watcher 轮询周期」时永远不会来(队列卡死 240s,open_sequence=0)。
  // 等 pane 重新入列 IdleStore = 证明已按当前帧重签,dispatch 必过闸。
  await codexPostProbeSettle(ctx, aPane);
  let apply;
  try {
    apply = await applyField(ctx, aPane, field, async (select) => {
      try {
        // 候选取值 = 生产弹窗的下拉候选(数据层闭集 ∩ 当前模型有效集合)。
        const options = await ui.optionValues(select);
        if (mode === "return") {
          // 返回目标(= 前向当轮真实基线)必须仍在生产候选集合里 ——
          // 不在 = 数据层明确证明不可选(unsupported 语义,零提交)。
          if (!options.includes(requested)) {
            throw new Error("verify_target_not_in_closed_set");
          }
          goal = requested;
        } else {
          const plan = resolveCodexFieldTarget({
            requested,
            baseline,
            options,
            // 前向场景允许在「目标 == 基线」时换一个候选集合里的别的值,
            // 避免无变化提交(返回场景走上面的分支,不替换)。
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
    // 该字段**当轮真实基线**(投影实测 / 当轮只读原生探测)。返回场景
    // 据此恢复前向之前的值;基线来源一并带出,报告据此判断基线证据强度。
    // 没有第三档:历史默认不是当轮证据。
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
