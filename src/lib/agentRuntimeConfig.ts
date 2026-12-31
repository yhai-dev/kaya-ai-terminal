// 运行中 Agent 实例级运行时配置 —— 前端待生效队列(2026-10-29,spec
// docs/superpowers/specs/2026-10-29-agent-runtime-config-design.md §5):
// 模块级 Map + 订阅器(同 runningAgents 的易失事实状态范式),不进
// zustand persist —— 待生效控制意图不落盘,重启应用不回放。
//
// 调度口径:
// - busy / waiting / 状态未知 → 零写入,只排队;
// - idle → 恰好一次执行(保存时已 idle 则立即执行;否则等 runningAgents
//   报告新的 idle 态,不做周期轮询);
// - 每 pane 单飞:执行期间的新保存按字段合并到下一版意图,不交叉写入;
// - 同一字段 latest-wins,不同字段合并;
// - 执行完成只结算它那一版 revision:确认生效的字段才从待生效集合移除,
//   执行期间被改过的同名字段保留为下一版;
// - blocked(not_idle / waiting)只等 idle 边沿可能永远等不到(亚轮询周期
//   的活动 / resize 后 idle 证明重签期间保存):保留**有界**的超时兜底
//   (固定两次,不是轮询、不无界重试;12s 检查 non-idle 仍排剩余 45s,
//   45s 检查 non-idle 零写且不再排);仍失败交给用户手动 retry;
//   兜底走自动执行器,不升级为显式路径;
// - agent 退出 / 同 pane 前台身份变化 → 旧意图作废。
//
// executor 由后续任务在 App boot 安装(Task 4 提供真实 IPC);未安装时
// 队列只排队、零写入。

// per-agent 可选值闭集的**单一来源** JSON(Rust `include_str!` 读同一
// 文件)—— 改表只动 JSON,双端零漂移(2026-10-30 review I3)。
import runtimeFieldOptionsJson from "../../crates/kaya-core/data/runtime_field_options.json";

import {
  listRunningAgents,
  runningAgentsVersion,
  subscribeRunningAgents,
  type RunningAgentInfo,
} from "./runningAgents";

/** 待生效的字段变更(model → thinking → permission 是后端的执行顺序)。 */
export type RuntimeConfigChanges = {
  model?: string;
  thinking?: string;
  permission?: string;
};

/** 原生能力证据沿用后端 snake_case wire；不进入持久化。 */
export interface RuntimeCapabilityEvidence {
  model_alias: string;
  available_values: string[];
}

/** 单字段失败(field + 固定错误码 + 可选的结构化能力证据)。 */
export interface RuntimeConfigFieldFailure {
  field: string;
  code: string;
  evidence?: RuntimeCapabilityEvidence;
}

/** executor 的执行结果:逐字段生效结果。 */
export interface RuntimeConfigApplyResult {
  /** 已确认生效的字段名。 */
  applied: string[];
  /** 未生效的字段与失败码。 */
  failed: RuntimeConfigFieldFailure[];
}

/**
 * 执行器:Task 5 在 App boot 注入(Task 4 的真实 IPC 包装成这个形状)。
 * 只接收结构化值 —— 模型别名 / 思考档位 / Permission 枚举,不传任意按键。
 *
 * 第 4 参 `expectedGeneration` 是**闸**,不是配置值:调用方保存时看到的
 * 实例代号。后端在执行前复核 —— 代号变了 = 用户编辑的那个实例已被同类型
 * 的另一个顶替 → 旧意图零写入地作废。老的三参执行器语义不变(参数可选)。
 */
export type AgentRuntimeConfigExecutor = (
  paneId: string,
  agentId: string,
  changes: RuntimeConfigChanges,
  expectedGeneration?: string,
) => Promise<RuntimeConfigApplyResult>;

/**
 * 保存时的**实例守卫**(Task 5 fix round 1)。
 *
 * 「同一种 agent 的两个实例」在 agentId 上分辨不出来 —— 前台 Kimi A 退出、
 * 另一个 Kimi B 在同一个 pane 顶上,agentId 完全一样,但实例已经换了。
 * 旧意图绝不能落到新实例头上。
 *
 * - `instanceId`:前端显示口径的实例 ID(打开弹窗时冻结)。与当前实例不符
 *   → 拒收(不入队);
 * - `expectedGeneration`:Rust 侧的真实实例代号(进程 id + 启动时间合成),
 *   一路带到执行前复核 —— **端到端的保护落在后端那道闸上**,前端的
 *   instanceId 只是快速反馈。
 */
export interface RuntimeConfigGuard {
  instanceId?: string;
  /**
   * Rust 侧的真实实例代号(**不透明字符串**)。
   *
   * 刻意不是数字:数字形态在真实系统上会溢出 u64 / 超出 JS 安全整数范围
   * (经 IPC 往返被四舍五入 → 假「实例已换」)。这里只做**逐字比对**。
   */
  expectedGeneration?: string;
}

// ─── 可选值投影(2026-10-29 Task 5)────────────────────────────────────
//
// 两张表的来源:
//
// 1. `runtime_field_options`
//    (crates/kaya-core/src/agents/runtime_config.rs::runtime_field_options):
//    per-agent 的思考档位 / Permission 闭集。前端只列这些值;后端也只收
//    这些值(枚举外 → `agent_runtime_invalid_value:<field>`)。**per-agent,
//    不是全局统一词表** —— 不把不同产品的模式强行统一成一个语义。
//    **单一来源 JSON** `crates/kaya-core/data/runtime_field_options.json`
//    (Rust `include_str!` + 这里的 `import` 共读同一文件)—— 2026-10-30
//    review I3:此前两端各存一张字面表,改一侧忘另一侧就漂移(Kimi 的
//    Permission 闭集已真实漂移过:Rust 仍含 `plan`,本表已按真机验收删掉),
//    而两侧的「漂移锁」只与各自硬编码期望比对,互相比对不到。
// 2. `production_verified_fields`
//    (src-tauri/src/agent_runtime_config_tauri.rs::production_verified_fields):
//    生产上拿得到生效证据的字段。不在表里的字段后端**不执行、不写盘**,
//    字段级 `agent_runtime_unsupported` —— 前端据此禁用对应控件,不给
//    「点了必然失败」的假可编辑控件。

/** 可编辑字段名(与 Rust `RuntimeConfigField` 同形)。 */
export type RuntimeConfigFieldName = "model" | "thinking" | "permission";

/** 某 agent 声明的运行时可编辑取值集合(数据层)。 */
export interface RuntimeFieldOptions {
  /** 思考档位闭集(小写)。 */
  thinking: readonly string[];
  /** Permission 模式闭集(小写、空格分词)。 */
  permission: readonly string[];
}

/** agent id → 声明的可选值;未声明 = 该 agent 没有可靠的实例级控制面
 *  (fail-closed,不是「放开」)。 */
const RUNTIME_FIELD_OPTIONS: Record<string, RuntimeFieldOptions | undefined> =
  runtimeFieldOptionsJson;

/** 该 agent 声明的思考档位 / Permission 闭集;未声明 → undefined。 */
export function runtimeFieldOptions(agentId: string): RuntimeFieldOptions | undefined {
  return RUNTIME_FIELD_OPTIONS[agentId];
}

/**
 * 生产上**可核验**的字段(数据层镜像)。
 *
 * - claude-code:三项保留既有核验通道;
 * - kimi-code:模型/思考保留;Permission 已取得隔离环境 Kimi Code 2.5.0
 *   三实例 session-only 证据(A 改、与 A 并发运行的 B 不变、全新默认实例
 *   不变、配置无未声明写入),支持;当前状态是 Plan 时后端字段级
 *   unsupported、零按键;
 * - opencode:模型已取得隔离环境 OpenCode 1.19.5 真机证据(样式焦点证据:
 *   `/models` 对话框的行焦点是背景色,目标行由完整行锚点唯一定位,提交
 *   前必须确认弹层里唯一的 focused-row 背景落在目标行上)→ 支持;思考 /
 *   Permission 靠状态栏 → 支持;
 * - codex:模型 / 思考有 0.166.0 证据;Permission 在 0.167.0 走
 *   thread-scoped 闭集直参 `/permissions :workspace --reviewer=user` 与
 *   `/permissions :read-only`(旧 picker 不再用于提交,服务发现 picker
 *   仅作只读核验),两个目标与往返均通过三实例 session-only 验收 → 支持。
 *
 * 不在表里的字段前端禁用,后端也字段级 `agent_runtime_unsupported`。
 */
const PRODUCTION_VERIFIED_FIELDS: Record<
  string,
  readonly RuntimeConfigFieldName[] | undefined
> = {
  "claude-code": ["model", "thinking", "permission"],
  "kimi-code": ["model", "thinking", "permission"],
  opencode: ["model", "thinking", "permission"],
  codex: ["model", "thinking", "permission"],
};

/** 该 agent 在生产上可核验(可执行)的字段。 */
export function productionVerifiedFields(
  agentId: string,
): readonly RuntimeConfigFieldName[] {
  return PRODUCTION_VERIFIED_FIELDS[agentId] ?? [];
}

/** 该字段在生产上是否可执行(前端据此禁用控件)。 */
export function runtimeFieldSupported(
  agentId: string,
  field: RuntimeConfigFieldName,
): boolean {
  return productionVerifiedFields(agentId).includes(field);
}

/**
 * per-agent 的 Permission 取值文案与说明(i18n key,不含具体文字)。
 *
 * **同一个内部值在不同 Agent 里的真实语义不同**,不能共用一套文案:
 *
 * - Claude Code 的 `auto` = auto mode(自动模式)—— 放开询问;
 * - Codex 的 `auto` = codex approval preset `auto`(reviewer=user),真机
 *   picker 里的**行标签是 `Ask for approval`** —— 工作区内的编辑与命令
 *   自动执行,**联网或访问工作区外仍需你批准**。拿 Claude 的「自动 /
 *   可能不经询问」去说 Codex 的这一项是不准确的(用户会以为 codex 不再
 *   询问),所以 Codex 用**自己的**文案与说明。
 *
 * 未列出的 agent / 取值 → 通用文案(`permissionValue` / `riskNote`),
 * **其它 Agent 的行为一字不变**。
 */
const AGENT_PERMISSION_COPY: Record<
  string,
  Record<string, { label: string; note: string }>
> = {
  codex: {
    auto: {
      label: "runtimeConfig.agentPermissionValue.codex.auto",
      note: "runtimeConfig.agentPermissionNote.codex.auto",
    },
  },
};

/**
 * 该 agent 的某个 Permission 取值的**专属** i18n key(没有专属文案 → null)。
 *
 * 专属文案**优先**于通用文案与通用风险说明 —— Codex 的 `auto` 不适用
 * 「可能不经询问直接执行改动」那句话。
 */
export function agentPermissionCopyKeys(
  agentId: string,
  value: string,
): { label: string; note: string } | null {
  return AGENT_PERMISSION_COPY[agentId]?.[permissionValueKey(value)] ?? null;
}

/** 通用 Permission 取值的 i18n key(空格 → 下划线,与闭集取值一致)。 */
export function permissionValueKey(value: string): string {
  return value.replace(/\s+/g, "_");
}

/** 对外暴露的 per-pane 状态(浅拷贝,改写返回值不污染内部状态)。 */
export interface AgentRuntimeConfigState {
  /** 预期前台身份;身份变化即作废旧意图。 */
  agentId: string;
  /** 保存时冻结的实例 ID(同类型换实例 → 旧意图作废)。 */
  instanceId?: string;
  /** 保存时记下的真实实例代号(执行时交给后端复核;不透明字符串)。 */
  expectedGeneration?: string;
  /** 单调递增的意图代际。 */
  revision: number;
  /** 当前仍待生效的合并后变更。 */
  changes: RuntimeConfigChanges;
  phase: "pending" | "applying" | "error";
  /** 固定错误码(phase === "error" 时有意义)。 */
  error?: string;
  /** 写入域暂忙时允许用户立即重试。 */
  retryable?: boolean;
  /** 当前实例最近一次原生拒绝的已校验能力证据；仅易失保存。 */
  evidence?: RuntimeCapabilityEvidence;
}

/**
 * 后端报这些码时保持待生效,不记为失败(spec §8)。resolved 的字段级失败
 * 与 rejected 走同一个分类器,两侧口径一致。
 * - `not_idle` / `waiting`:此刻不可执行,等下一次 idle 边沿;
 * - `busy`:另一次执行在途(瞬时),保持待生效且不得重复启动执行器。
 */
const KEEP_PENDING_CODES = new Set([
  "agent_runtime_not_idle",
  "agent_runtime_waiting",
  "agent_runtime_busy",
]);

/** 后端报这些码时旧意图作废,禁止写入新实例(spec §8)。 */
const INVALIDATE_CODES = new Set(["agent_runtime_instance_changed"]);

/** 一次执行的结局分类(resolved 的字段级失败与 rejected 共用)。 */
type ExecutionOutcome =
  /** 实例已换:旧意图作废,不得写入新实例。 */
  | { kind: "invalidate" }
  /** 暂不可执行(not_idle / waiting):保持待生效并阻断紧密重试。 */
  | { kind: "blocked"; retryable: boolean }
  /** 可见错误:卡片展示固定错误码,等用户手动重试。 */
  | { kind: "error"; code: string };

/**
 * 结局分类器:resolved 的字段级失败与 rejected 共用同一张表 ——
 * not_idle / waiting → 保持待生效 + 阻断重试;instance_changed → 作废;
 * 其它码 → 可见错误。
 */
function classifyOutcome(codes: string[]): ExecutionOutcome {
  if (codes.some((c) => INVALIDATE_CODES.has(c))) return { kind: "invalidate" };
  if (codes.length > 0 && codes.every((c) => KEEP_PENDING_CODES.has(c))) {
    return { kind: "blocked", retryable: codes.every((c) => c === "agent_runtime_busy") };
  }
  const code = codes.find((c) => !KEEP_PENDING_CODES.has(c)) ?? codes[0];
  return { kind: "error", code: code ?? "agent_runtime_failed" };
}

/** 字段的待生效意图:值 + 写下它的那一版 revision。 */
interface FieldIntent {
  value: string;
  revision: number;
}

/** 在途执行:只捕获发起那一刻的 changes 快照。 */
interface InFlight {
  revision: number;
  changes: RuntimeConfigChanges;
  /** 发起那一刻各字段的 revision(结算时据此判断是否被改过)。 */
  fieldRevisions: Map<string, number>;
}

interface PaneRecord {
  agentId: string;
  /** 保存时冻结的实例 ID(前端显示口径);同类型换实例 → 旧意图作废。 */
  instanceId?: string;
  /** 保存时记下的真实实例代号;执行时交给后端复核(不透明字符串)。 */
  expectedGeneration?: string;
  /** 该 pane 的最新意图代际。 */
  revision: number;
  /** 仍待生效的字段意图(按字段 latest-wins)。 */
  outstanding: Map<string, FieldIntent>;
  phase: "pending" | "applying" | "error";
  error?: string;
  /** 在途执行;结算时按对象身份核对,防止过期事件结算到别的记录上。 */
  inFlight?: InFlight;
  /** 后端报 not_idle / waiting 后不再紧密重试,直到 agent 离开 idle 再回来。 */
  blocked: boolean;
  retryable?: boolean;
  /** 当前实例最近一次原生拒绝的已校验能力证据；仅易失保存。 */
  evidence?: RuntimeCapabilityEvidence;
  /** 上一次观察到的 agent 状态:自动执行只在 non-idle → idle 边沿触发。 */
  lastState?: RunningAgentInfo["state"];
  /** blocked 超时兜底已用次数(有界:见 `BLOCKED_FALLBACK_DELAYS_MS`)。 */
  fallbackAttempt: number;
  /** 当前挂着的 blocked 超时兜底定时器。 */
  fallbackTimer?: ReturnType<typeof setTimeout>;
}

const records = new Map<string, PaneRecord>(); // paneId → record
const subscribers = new Set<() => void>();
let version = 0; // useSyncExternalStore 快照版本号
let executor: AgentRuntimeConfigExecutor | undefined;
let explicitExecutor: AgentRuntimeConfigExecutor | undefined;
let unsubscribeRunningAgents: (() => void) | undefined;
/** 已处理的 runningAgents 版本号(用于补齐被外部清掉的订阅)。 */
let seenRunningAgentsVersion = -1;

/**
 * `blocked`(not_idle / waiting)的**超时兜底**延迟。
 *
 * 为什么需要:真实的 not_idle 可能来自「保存前刚发生一次 resize / 亚轮询
 * 周期的活动」—— watcher 的 idle 证明在新 resize 代际上要连续
 * `IDLE_THRESHOLD`(4×2s≈8s)轮才重签;前端 store 的状态仍是 idle,
 * 之后也不会再发 idle 边沿 → 只等边沿会一直挂到验收超时。
 *
 * 纪律:固定**两次**、按证据窗口取值(快档 ~8s、慢档 ~4×10s),不是轮询,
 * 也不无界重试;用尽后保留待生效,交给用户手动 retry。每次兜底重跑**完整**
 * 闸(idle / 身份 / 代号 / executor),不放宽任何身份或写入门槛。
 */
const BLOCKED_FALLBACK_DELAYS_MS = [12_000, 45_000] as const;

export function subscribeAgentRuntimeConfig(fn: () => void): () => void {
  subscribers.add(fn);
  return () => {
    subscribers.delete(fn);
  };
}

/** React useSyncExternalStore 的 getSnapshot:必须返回稳定值。 */
export function agentRuntimeConfigVersion(): number {
  return version;
}

function notify(): void {
  version++;
  for (const fn of Array.from(subscribers)) fn();
}

/**
 * 安装执行器(Task 5 在 App boot 幂等安装一次)。返回退订函数;重复安装
 * 时旧退订函数不得误摘掉新执行器。
 */
export function installAgentRuntimeConfigExecutor(
  next: AgentRuntimeConfigExecutor,
  explicit?: AgentRuntimeConfigExecutor,
): () => void {
  executor = next;
  explicitExecutor = explicit;
  return () => {
    if (executor === next) { executor = undefined; explicitExecutor = undefined; }
  };
}

function findAgent(paneId: string): RunningAgentInfo | undefined {
  return listRunningAgents().find((a) => a.paneId === paneId);
}

/** 待生效字段 → 展示/提交用的 changes 快照(固定字段顺序)。 */
function outstandingChanges(rec: PaneRecord): RuntimeConfigChanges {
  const out: RuntimeConfigChanges = {};
  for (const field of ["model", "thinking", "permission"] as const) {
    const intent = rec.outstanding.get(field);
    if (intent) out[field] = intent.value;
  }
  return out;
}

/** 把一次保存合并进待生效集合:同字段覆盖、不同字段合并。 */
function mergeChanges(
  rec: PaneRecord,
  changes: RuntimeConfigChanges,
): void {
  rec.revision++;
  for (const field of ["model", "thinking", "permission"] as const) {
    const value = changes[field];
    if (value === undefined) continue;
    rec.outstanding.set(field, { value, revision: rec.revision });
  }
}

/**
 * 尝试执行一次:只有当前 pane 的 agent 处于 idle 时才写,其余(busy /
 * waiting / 状态未知 / executor 未安装 / 已有在途执行)一律零写入。
 */
function tryExecute(paneId: string, explicitUserAction = false): boolean {
  const rec = records.get(paneId);
  if (!rec) return false;
  if (rec.inFlight) return false; // 每 pane 单飞
  if (rec.phase !== "pending") return false; // error 相位须显式 retry
  if (rec.blocked) return false; // not_idle / waiting 后等新的 idle 边沿
  if (!executor) return false;
  const agent = findAgent(paneId);
  if (!agent || agent.state !== "idle") return false;
  if (agent.agentId !== rec.agentId) return false; // 身份已换:不得写入新实例

  const changes = outstandingChanges(rec);
  if (Object.keys(changes).length === 0) return false;

  const fieldRevisions = new Map<string, number>();
  for (const [field, intent] of rec.outstanding) {
    fieldRevisions.set(field, intent.revision);
  }
  const inFlight: InFlight = {
    revision: rec.revision,
    changes: { ...changes },
    fieldRevisions,
  };
  rec.inFlight = inFlight;
  rec.phase = "applying";
  rec.error = undefined;
  // 实际启动:本记录的兜底定时器使命结束(它的窗口不再有意义),
  // 后续若再 blocked,只用剩余次数重排。
  clearBlockedFallback(rec);

  // 当前点击只对这一笔生效；排队、idle 边沿与结算驱动一律走自动检查。
  const run = explicitUserAction ? (explicitExecutor ?? executor) : executor;
  let promise: Promise<RuntimeConfigApplyResult>;
  try {
    // 期望代号是**可选**第 4 参:老的三参执行器语义不变(不传即 undefined)。
    promise = Promise.resolve(
      rec.expectedGeneration === undefined
        ? run(paneId, rec.agentId, { ...changes })
        : run(paneId, rec.agentId, { ...changes }, rec.expectedGeneration),
    );
  } catch (err) {
    settleFailure(paneId, rec, inFlight, err);
    return true;
  }
  // rec / inFlight 都按对象身份捕获:记录被作废重建后,过期事件的结算会被
  // 身份闸挡下(记录删除后 revision 会从头数,只看 revision 会撞号)。
  promise.then(
    (result) => settleSuccess(paneId, rec, inFlight, result),
    (err) => settleFailure(paneId, rec, inFlight, err),
  );
  return true;
}

/**
 * 结算闸:record 与在途对象都必须仍是当前那一个,否则是过期事件
 * (记录被作废重建 / 在途已被新的执行顶替),一律忽略。
 */
function isCurrentExecution(
  paneId: string,
  rec: PaneRecord,
  inFlight: InFlight,
): boolean {
  return records.get(paneId) === rec && rec.inFlight === inFlight;
}

/** 是否还有比这次 dispatch 更新的待生效工作。 */
function hasNewerWork(rec: PaneRecord, inFlight: InFlight): boolean {
  for (const intent of rec.outstanding.values()) {
    if (intent.revision > inFlight.revision) return true;
  }
  return false;
}

/**
 * 结算后排空:若仍有更新的待生效工作、且当前 agent 空闲、不在阻断态,
 * 恰好再执行一次。严格 idle 边沿闸只管「新的空闲报告」,不能压掉这条
 * 结算驱动的排空 —— 否则执行期间的新编辑会在 agent 一直空闲时永远排队。
 */
function drainAfterSettle(
  paneId: string,
  rec: PaneRecord,
  inFlight: InFlight,
): void {
  if (records.get(paneId) !== rec) return; // 已被作废重建
  if (rec.phase !== "pending") return; // error 相位须显式 retry
  if (rec.blocked) return; // not_idle / waiting / busy 后等新的 idle 边沿
  if (!hasNewerWork(rec, inFlight)) return; // 没有更新的工作 → 不排下一轮
  tryExecute(paneId); // 自带单飞 / idle / 身份 / executor 闸
}

/** 结算后落到 pending(仍有待生效工作),并按需排空一次。 */
function settlePending(
  paneId: string,
  rec: PaneRecord,
  inFlight: InFlight,
): void {
  rec.phase = "pending";
  rec.error = undefined;
  drainAfterSettle(paneId, rec, inFlight);
}

/** 执行成功:只结算它那一版 revision 确认生效的字段。 */
function settleSuccess(
  paneId: string,
  rec: PaneRecord,
  inFlight: InFlight,
  result: RuntimeConfigApplyResult | undefined,
): void {
  if (!isCurrentExecution(paneId, rec, inFlight)) return; // 过期事件
  rec.inFlight = undefined;

  for (const field of result?.applied ?? []) {
    const intent = rec.outstanding.get(field);
    // 只有仍是发起时那一版的值才移除;执行期间被改过的同名字段保留为下一版。
    if (intent && intent.revision === inFlight.fieldRevisions.get(field)) {
      rec.outstanding.delete(field);
    }
  }

  const failed = result?.failed ?? [];
  const thinkingIntent = rec.outstanding.get("thinking");
  const dispatchedThinkingRevision = inFlight.fieldRevisions.get("thinking");
  rec.evidence = undefined;
  if (
    dispatchedThinkingRevision !== undefined &&
    thinkingIntent?.revision === dispatchedThinkingRevision
  ) {
    const evidence = failed.find(
      (failure) =>
        failure.field === "thinking" &&
        failure.code === "agent_runtime_unsupported" &&
        failure.evidence,
    )?.evidence;
    if (
      evidence &&
      typeof evidence.model_alias === "string" &&
      Array.isArray(evidence.available_values) &&
      evidence.available_values.every((value) => typeof value === "string")
    ) {
      rec.evidence = {
        model_alias: evidence.model_alias,
        available_values: [...evidence.available_values],
      };
    }
  }
  if (failed.length === 0) {
    if (rec.outstanding.size === 0) {
      clearBlockedFallback(rec);
      records.delete(paneId); // 意图已全部生效,不留待生效状态
      notify();
      return;
    }
    // 仍有待生效意图(执行期间的新保存 / 未成功的字段)→ 保持 pending,
    // 并在 agent 仍空闲时把更新的那一版排空执行一次。
    settlePending(paneId, rec, inFlight);
    notify();
    return;
  }
  // 字段级失败与 rejected 走同一个分类器。
  settleOutcome(
    paneId,
    rec,
    inFlight,
    classifyOutcome(failed.map((f) => f.code)),
  );
}

/** 执行失败:交给统一分类器判定结局。 */
function settleFailure(
  paneId: string,
  rec: PaneRecord,
  inFlight: InFlight,
  err: unknown,
): void {
  if (!isCurrentExecution(paneId, rec, inFlight)) return; // 过期事件
  rec.inFlight = undefined;
  const code = extractCode(err);
  settleOutcome(paneId, rec, inFlight, classifyOutcome(code ? [code] : []));
}

/** 清掉该记录的 blocked 超时兜底(记录删除 / 成功 / 取消 / 重新保存时)。 */
function clearBlockedFallback(rec: PaneRecord): void {
  if (rec.fallbackTimer !== undefined) {
    clearTimeout(rec.fallbackTimer);
    rec.fallbackTimer = undefined;
  }
}

/**
 * 为 blocked 记录安排**有界**超时兜底:固定两次(12s / 45s),每次重跑
 * `tryExecute` 的完整闸。用尽后不再自动尝试(保留待生效 + 手动 retry)。
 *
 * 触发时的纪律(2026-11-21,台账 254):
 * - **定时器自身的存在**即证明这一轮来自 blocked 结算 ——
 *   `processRunningAgents` 在 agent 离开 idle 时会清掉 `blocked` 位,
 *   触发时不得因该位已清就丢机会,也不得据此重复触发;
 * - 非 idle / 不能执行:零写入,按**相对延迟**排剩余窗口(12s 检查 non-idle
 *   → 排 45s;45s 检查 non-idle → 零写且不再排),用尽后等真实 idle 边沿;
 * - 兜底是**自动**重试:走自动执行器(不升级为显式路径),期望代号随记录
 *   保留、由 `tryExecute` 交给后端复核;
 * - 真实启动后立即 `notify`,订阅者不等到 promise settle;同步结算
 *   (throw → 分类器已通知,可能已作废记录)不重复通知。
 */
function scheduleBlockedFallback(paneId: string, rec: PaneRecord): void {
  clearBlockedFallback(rec);
  const delay = BLOCKED_FALLBACK_DELAYS_MS[rec.fallbackAttempt];
  if (delay === undefined) return; // 有界:交给用户手动 retry
  rec.fallbackAttempt += 1;
  rec.fallbackTimer = setTimeout(() => {
    rec.fallbackTimer = undefined;
    if (records.get(paneId) !== rec) return; // 已作废/取消
    if (rec.inFlight || rec.phase !== "pending") return; // 相位已变:不盲目重发
    const agent = findAgent(paneId);
    if (!agent || agent.state !== "idle") {
      // 非 idle:不越过闸。仍剩窗口 → 排剩余兜底;用尽 → 零写,
      // 保留现状等真实 idle 边沿(或下一次 blocked 结算用剩余次数)。
      if (
        records.get(paneId) === rec &&
        rec.fallbackAttempt < BLOCKED_FALLBACK_DELAYS_MS.length
      ) {
        scheduleBlockedFallback(paneId, rec);
      }
      return;
    }
    // 兜底就是一次**自动**再试:先解除 blocked 让 tryExecute 的完整闸重跑;
    // 自动 executor + 记录里的期望代号,不升级为显式路径。
    const wasBlocked = rec.blocked;
    const wasRetryable = rec.retryable;
    rec.blocked = false;
    rec.retryable = false;
    const started = tryExecute(paneId);
    if (!started) {
      // 未能启动(executor 未安装等):只有记录仍是这一条时才**原样恢复**
      // 两个标志 —— 不覆盖任何已发生的同步结算;随后按相对延迟保留
      // 剩余窗口(机会不丢),用尽则保持现状等真实边沿 / 手动 retry。
      if (records.get(paneId) === rec) {
        rec.blocked = wasBlocked;
        rec.retryable = wasRetryable;
        if (rec.fallbackAttempt < BLOCKED_FALLBACK_DELAYS_MS.length) {
          scheduleBlockedFallback(paneId, rec);
        }
      }
      return;
    }
    // 实际启动:订阅者立即看到 applying;同步结算(throw → 分类器
    // 已通知,可能已作废/转相位)不重复通知。
    if (records.get(paneId) === rec && rec.inFlight) notify();
  }, delay);
}

/**
 * 统一落地执行结局:作废 / 保持待生效 + 阻断 / 可见错误。
 * 旧 dispatch 的失败不得把更新的工作打成 error —— 更新的一版仍是待生效。
 */
function settleOutcome(
  paneId: string,
  rec: PaneRecord,
  inFlight: InFlight,
  outcome: ExecutionOutcome,
): void {
  switch (outcome.kind) {
    case "invalidate":
      clearBlockedFallback(rec);
      records.delete(paneId); // 实例已换:旧意图作废,不得写入新实例
      break;
    case "blocked":
      rec.phase = "pending";
      rec.error = undefined;
      rec.blocked = true; // 等 agent 离开 idle 再回来,避免紧密重试
      rec.retryable = outcome.retryable;
      // 边沿可能永远不来(resize / 亚轮询活动后保存):有界超时兜底。
      scheduleBlockedFallback(paneId, rec);
      break;
    case "error":
      clearBlockedFallback(rec);
      if (hasNewerWork(rec, inFlight)) {
        // 旧 dispatch 的失败不得把更新的工作打成 error:更新的一版仍是待生效,
        // 空闲时排空执行一次。
        settlePending(paneId, rec, inFlight);
      } else {
        rec.phase = "error";
        rec.error = outcome.code;
        rec.retryable = false;
      }
      break;
  }
  notify();
}

/** 从 executor 的拒绝值里取固定错误码(字符串 / Error.message / .code)。 */
function extractCode(err: unknown): string | undefined {
  if (typeof err === "string") return err.trim() || undefined;
  if (err && typeof err === "object") {
    const code = (err as { code?: unknown }).code;
    if (typeof code === "string" && code.trim()) return code.trim();
    const message = (err as { message?: unknown }).message;
    if (typeof message === "string" && message.trim()) return message.trim();
  }
  return undefined;
}

/**
 * runningAgents 变化时重新对账:作废已退出 / 已换身份的 pane 意图,并在
 * agent 报出新的 idle 边沿(non-idle → idle)时触发执行(不使用 timer)。
 * not_idle / waiting 之后会阻断本轮重试,直到 agent 离开 idle 再回来。
 */
function processRunningAgents(): boolean {
  const current = listRunningAgents();
  const byPane = new Map(current.map((a) => [a.paneId, a]));
  let changed = false;

  for (const [paneId, rec] of Array.from(records)) {
    const agent = byPane.get(paneId);
    if (!agent) {
      clearBlockedFallback(rec);
      records.delete(paneId); // agent 退出 / pane 关闭 → 旧意图作废
      changed = true;
      continue;
    }
    if (agent.agentId !== rec.agentId) {
      clearBlockedFallback(rec);
      records.delete(paneId); // 同 pane 前台身份变化 → 旧意图作废
      changed = true;
      continue;
    }
    // 同类型换实例(agentId 不变、实例变了)→ 旧意图同样作废。
    // 前端的 instanceId 是显示口径(watcher 漏掉退出事件时它未必变),
    // 所以这只是**快速反馈**;端到端的保护在后端执行前的代号复核。
    if (rec.instanceId && agent.instanceId !== rec.instanceId) {
      clearBlockedFallback(rec);
      records.delete(paneId);
      changed = true;
      continue;
    }
    const prevState = rec.lastState;
    rec.lastState = agent.state;
    if (agent.state !== "idle") {
      if (rec.blocked) {
        rec.blocked = false; // 离开 idle:下一轮 idle 边沿可以再试
        rec.retryable = false;
        changed = true;
      }
      continue;
    }
    // 自动执行只在 non-idle → idle 的边沿上触发:重复的 idle 报告不是边沿,
    // 不得重复触发(保存时已经 idle 的那条路径走 tryExecute,不受此闸约束)。
    const idleEdge = prevState !== "idle" && agent.state === "idle";
    if (!idleEdge) continue;
    if (rec.phase === "pending" && !rec.inFlight && !rec.blocked) {
      if (tryExecute(paneId)) changed = true;
    }
  }
  return changed;
}

function onRunningAgentsChanged(): void {
  seenRunningAgentsVersion = runningAgentsVersion();
  if (processRunningAgents()) notify();
}

/**
 * 补齐被外部清掉的订阅(runningAgents 的测试 reset 会清空它自己的订阅集):
 * 版本号对不上说明中间漏了通知,按当前快照重新对账一次。
 */
function ensureFresh(): void {
  if (runningAgentsVersion() !== seenRunningAgentsVersion) onRunningAgentsChanged();
}

/**
 * 装订 runningAgents 订阅。runningAgents 的测试 reset 会清空它自己的
 * 订阅集,本模块无从感知 —— 所以每个公开入口都退订旧句柄再订阅同一个
 * 回调(fn 引用稳定,不会留下重复订阅),保证订阅始终恰好一条。
 */
function ensureSubscribed(): void {
  if (unsubscribeRunningAgents) unsubscribeRunningAgents();
  unsubscribeRunningAgents = subscribeRunningAgents(onRunningAgentsChanged);
}

/**
 * 保存待生效变更:不要求 agent 当前空闲。busy / waiting 时只排队,
 * agent 报告 idle 后自动执行;已经 idle 则立即执行一次。
 *
 * `guard`(Task 5 fix round 1):实例守卫。守卫里的实例与当前实例不符
 * → **拒收**(不入队、不执行):用户编辑的是另一个实例(同类型换过),
 * 旧意图不得落到它头上。
 */
export function saveAgentRuntimeConfig(
  paneId: string,
  agentId: string,
  changes: RuntimeConfigChanges,
  guard?: RuntimeConfigGuard,
): void {
  ensureSubscribed();
  ensureFresh();
  const agent = findAgent(paneId);
  if (agent?.origin) return; // 远程 agent 只读
  const hasField = (["model", "thinking", "permission"] as const).some(
    (f) => changes[f] !== undefined,
  );
  if (!hasField) return; // 空保存:不建队列、不触发执行
  // 实例守卫:当前实例已经不是用户编辑的那个 → 拒收。
  if (guard?.instanceId && agent && agent.instanceId !== guard.instanceId) {
    return;
  }

  let rec = records.get(paneId);
  if (rec && rec.agentId !== agentId) {
    // 前台身份已换:旧意图作废,按新身份重建;兜底定时器先撤掉,
    // 不留只读到已删记录的孤儿定时器。
    clearBlockedFallback(rec);
    records.delete(paneId);
    rec = undefined;
  }
  // 跨代保存(fix round 2):新保存带来的**代号与记录里的不同** → 那是另一
  // 个实例,旧记录整条作废。
  //
  // 旧实现只把代号**覆写**掉、留着旧的待生效字段 —— 结果是「A 的待生效
  // 字段 + B 的代号」被一起执行到 B 上(用户编辑的是 A,配置却落到 B)。
  // 代号不同 = 实例不同,旧字段绝不能跨代带过去:整条记录作废,新记录
  // 只含本次保存的内容。
  //
  // 「代号不同」包含「记录没有代号(老调用方 / 未带守卫)而新保存有」——
  // 那是**未知**与已知的边界,同样不能假定同一实例。
  if (
    rec &&
    guard?.expectedGeneration !== undefined &&
    rec.expectedGeneration !== guard.expectedGeneration
  ) {
    // 同上:整条作废前先撤掉兜底定时器。
    clearBlockedFallback(rec);
    records.delete(paneId);
    rec = undefined;
  }
  if (!rec) {
    rec = {
      agentId,
      instanceId: guard?.instanceId ?? agent?.instanceId,
      expectedGeneration: guard?.expectedGeneration,
      revision: 0,
      outstanding: new Map(),
      phase: "pending",
      blocked: false,
      // 起始状态就是当前状态:只有之后的 non-idle → idle 边沿才自动触发。
      lastState: agent?.state,
      fallbackAttempt: 0,
      fallbackTimer: undefined,
    };
    records.set(paneId, rec);
  } else {
    // 同一代:只更新显示口径的实例 ID;代号已经一致(不同的话上面已整条
    // 作废重建),未带守卫的保存也不动它 —— 记录继续用自己那一代的代号。
    if (guard?.instanceId) rec.instanceId = guard.instanceId;
  }
  mergeChanges(rec, changes);
  // 在途执行期间的保存属于下一版意图,不得把「执行中」相位降回 pending。
  if (rec.phase !== "applying") rec.phase = "pending";
  rec.error = undefined;
  // **显式保存解除阻断**(2026-10-30 最终评审 IMPORTANT 6)。
  //
  // 阻断态来自后端报的 not_idle / waiting / busy —— 那是**上一次**执行的
  // 瞬时结论。用户又保存了一次 = 新的显式意图,**必须立刻再试一次**;
  // 否则这条意图会一直卡到「agent 离开 idle 再回来」的那条边沿(agent
  // 一直空闲时那条边沿**永远不会来**)—— 用户看到的就是「保存了但
  // 什么都没发生」。
  //
  // 自动触发(运行中 agent 报 idle 边沿)仍然只认边沿,不重复触发。
  rec.blocked = false;
  rec.retryable = false;
  // 新的显式保存 = 新的意图:重置有界兜底的次数,并清掉旧定时器。
  clearBlockedFallback(rec);
  rec.fallbackAttempt = 0;
  tryExecute(paneId, true);
  notify();
}

/** 取消待生效变更:只取消尚未执行的 revision,在途执行不受影响。 */
export function cancelAgentRuntimeConfig(paneId: string): void {
  ensureSubscribed();
  ensureFresh();
  cancelPending(paneId);
}

/** 恢复原生自动操作前先作废旧意图；不得刷新状态并触发 idle-edge。 */
export function cancelAgentRuntimeConfigForInstance(paneId: string, agentId: string, generation: string): void {
  const rec = records.get(paneId);
  if (!rec || rec.agentId !== agentId || (rec.expectedGeneration !== undefined && rec.expectedGeneration !== generation)) return;
  cancelPending(paneId);
}

function cancelPending(paneId: string): void {
  const rec = records.get(paneId);
  if (!rec) return;
  if (rec.inFlight) {
    // 在途 revision 已经发起,取消不了:只清掉比它更新的那部分意图,并把被
    // 取消的字段恢复成在途快照里的值 —— 否则在途执行失败后,那个值就没了
    // 可重试的落点。
    const inFlight = rec.inFlight;
    for (const [field, intent] of Array.from(rec.outstanding)) {
      if (intent.revision <= inFlight.revision) continue;
      rec.outstanding.delete(field);
      const value = inFlight.changes[field as keyof RuntimeConfigChanges];
      if (value !== undefined) {
        rec.outstanding.set(field, {
          value,
          revision: inFlight.fieldRevisions.get(field) ?? inFlight.revision,
        });
      }
    }
    notify();
    return;
  }
  clearBlockedFallback(rec);
  records.delete(paneId);
  notify();
}

/** 重试:错误或暂忙的 pending 可手动重试;agent 仍空闲则立即执行。 */
export function retryAgentRuntimeConfig(paneId: string): void {
  ensureSubscribed();
  ensureFresh();
  const rec = records.get(paneId);
  if (!rec || (rec.phase !== "error" && !(rec.phase === "pending" && rec.retryable))) return;
  rec.phase = "pending";
  rec.error = undefined;
  rec.blocked = false;
  rec.retryable = false;
  clearBlockedFallback(rec);
  rec.fallbackAttempt = 0;
  rec.revision++;
  tryExecute(paneId, true);
  notify();
}

/** 当前 pane 的待生效状态(浅拷贝)。 */
export function getAgentRuntimeConfigState(
  paneId: string,
): AgentRuntimeConfigState | undefined {
  const rec = records.get(paneId);
  if (!rec) return undefined;
  return {
    agentId: rec.agentId,
    instanceId: rec.instanceId,
    expectedGeneration: rec.expectedGeneration,
    revision: rec.revision,
    changes: outstandingChanges(rec),
    phase: rec.phase,
    error: rec.error,
    retryable: rec.retryable,
    evidence: rec.evidence
      ? {
          model_alias: rec.evidence.model_alias,
          available_values: [...rec.evidence.available_values],
        }
      : undefined,
  };
}

/** 测试用重置:清空队列与执行器,并重新装订 runningAgents 订阅。 */
export function __resetAgentRuntimeConfigForTests(): void {
  for (const rec of records.values()) clearBlockedFallback(rec);
  records.clear();
  subscribers.clear();
  executor = undefined;
  explicitExecutor = undefined;
  version = 0;
  ensureSubscribed();
  seenRunningAgentsVersion = runningAgentsVersion();
}

ensureSubscribed();
seenRunningAgentsVersion = runningAgentsVersion();
