import { launchInNewTab } from "../lib/agentLaunch";
import { isTerminalOnlyAgent } from "../lib/antigravity";
import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { localizeAgentError } from "../lib/agentErrors";
import { useStore } from "../lib/store";
import { SettingsItemRow } from "./SettingsItemRow";
import { SettingsDetailPage } from "./SettingsDetailPage";
import { useOptionalAppNavigation, useScopedDraft } from "./AppNavigation";
import { AgentObservationPanel } from "./AgentObservationPanel";
import { ConfigOptimizePanel } from "./ConfigOptimizePanel";
import {
  agentOverridesSet,
  agentProtocol,
  agentsInstall,
  agentsInstallRuntime,
  agentsModelBind,
  agentsModelConfigGet,
  agentsModelSetGlobalTakeover,
  agentsModelSetScope,
  agentsModelSetViaGateway,
  agentsTuneApply,
  agentsTuneGet,
  agentsTuneUnapply,
  agentsUninstall,
  agentsUpdate,
  disabledEndpointFor,
  protocolEndpointUsable,
  resolveEndpoint,
  type AgentInfo,
  type ModelConfigStatus,
  type TuneStatus,
} from "../lib/agents";
import { gatewayGetStatus, gatewaySetEnabled, gatewaySetFlags, type GatewayStatus } from "../lib/gateway";
import {
  formatContextWindow,
  gatewayOpenAiSlices,
  modelLibraryList,
  modelLibraryOverview,
  modelLibrarySync,
  modelProtocolCovers,
  type ModelLibraryOverview,
  type ModelProvider,
  type ProviderModel,
} from "../lib/modelLibrary";
import {
  agentCatalogRouteBadge,
  groupCatalogRows,
  mergeGatewayCatalog,
  mergedRowReason,
  type MergedGatewayRow,
} from "../lib/modelStatus";
import { useTerminalTabs } from "../lib/terminalTabs";
import { useProviderCatalog } from "../lib/providerCatalog";
import { appendAppLog, openExternalUrl } from "../lib/tauri";
import { askConfirm } from "../lib/confirmDialog";
import { toast } from "../lib/toast";
import { analyzeAgentConfig } from "../lib/configOptimize";
import {
  agentTasksSnapshot,
  agentTasksVersion,
  dismissAgentTask,
  ensureAgentTaskListener,
  failAgentTask,
  hideSucceededAgentTasks,
  onAgentTaskDone,
  setAgentTaskCommand,
  startAgentTask,
  subscribeAgentTasks,
  type AgentTaskState,
} from "../lib/agentTaskState";
import {
  getCachedAgents,
  refreshAgentsCache,
} from "../lib/agentsCache";
import {
  listRunningAgents,
  runningAgentsVersion,
  subscribeRunningAgents,
} from "../lib/runningAgents";

/**
 * 设置页「编程 Agent」tab(2026-10-12 设置页重设计 Task 2,由原独立弹窗
 * AgentsPanel 并入;此前履历:2026-08-15 v2 独立面板,2026-09-10 退化为
 * 选择器)—— 能力边界:安装 + 更新 + **模型网关卡(「经网关接入」开关 +
 * 默认模型 select,2026-10-15 UI 收敛 §20.5)** + 命令名覆盖
 * (2026-09-13 改名 agent)+ 卡片头部运行态徽标(2026-10-12)。
 *
 * - 安装/更新走后台(Rust agents_install / agents_update,npm > brew > script 优先),
 *   进度/结果以 `agents-install` / `agents-update` 事件回流到卡片内联状态行;
 *   安装失败时保留「在终端安装」fallback。
 * - 启动不在本面板 —— agent 的启动是终端 TabStrip 的职责。
 * - **模型配置的唯一入口在「模型」tab**(2026-09-10 agent 配置归属
 *   收敛 §3.3):条目在这里只能**选**,不能新增 / 编辑 / 删除 —— 本面板不再
 *   解析端点、不再读 keychain、不再写 agent 配置文件。绑定 = 调
 *   `agents_model_bind(agentId, providerId, modelId)`,base_url / model / key 由 Rust 从
 *   库 + keychain 解析并在同一把锁内收敛(旧路径 `agents_model_config_apply`
 *   接受裸的模型身份字段,能绕过库写配置,已删除)。
 *   当前生效项 = 该 agent 的**显式绑定**(status.entry_id);配置被外部
 *   改过的冲突徽标(drift_conflict,Rust 复算)挂「重新接入」按钮收敛。
 * - 2026-10-15 UI 收敛(严格边界 §20.5):详情页「模型供应商」条目卡片
 *   列表收敛为一张「模型网关」卡(AgentGatewayCard)——「经网关接入」
 *   开关 + 「默认模型」select;「使用 / 解除使用」逐条目按钮、unbind 确认流、
 *   端点副行、网关目录同族行、codex 启动提示随之删除(`agents_model_unbind`
 *   命令保留,详情页不再有解绑 UI)。
 * - 2026-10-12:组件随 tab 切换真正 unmount(不再是常驻 + open 显隐),
 *   安装/更新/卸载任务状态因此提升到模块级常驻 store
 *   (`lib/agentTaskState.ts`,监听常驻、状态跨 mount 存活);本组件只负责
 *   渲染快照与「可见期间」的 toast(不可见时全局 agentInstallNotices 兜底)。
 * - 2026-10-13 下钻重构(阶段 2):列表(AgentRow)↔ 详情(AgentDetail)
 *   二级视图,组件自持 selected 状态;详情页分区:安装管理 / 识别名 /
 *   模型网关(恒展开,不再有 config toggle)。立即生效语义,返回无确认闸;
 *   任务状态在模块级 agentTaskState,离开详情页任务不中断。
 */

// 模块级缓存(2026-08-21;2026-10-12 Task 5 起抽到公共叶子模块
// lib/agentsCache.ts,与 SettingsModels 的绑定标签共用同一份缓存):
// agents_list 逐 agent `--version` 探测是秒级(并行化后仍需 ~2s),面板
// 每次打开都白等不可接受 —— 重开时先用上次结果即时渲染,后台 refresh
// 完成后覆盖。
// `__resetAgentsCacheForTests` 从 agentsCache 透传再导出(既有测试从
// 本文件 import,签名与语义不变)。
export { __resetAgentsCacheForTests } from "../lib/agentsCache";

/** 2026-10-06(P1-3):invoke 失败 toast / 卸载确认框用显示名 —— 从模块级
 *  缓存(每次 refresh 更新)查 display_name,查不到回退 agent_id。
 *  用缓存而不是组件 state:useCallback 闭包不会因列表刷新而失效。 */
function displayNameOf(agentId: string): string {
  return getCachedAgents()?.find((a) => a.id === agentId)?.display_name ?? agentId;
}

/** 安装日志渲染上限(2026-09-18 E14):只渲染尾部 N 行;单行 500 字符的
 *  截断在 Rust 侧,这里是第二道(行数)上限。 */
const INSTALL_LOG_MAX_LINES = 200;
/** 方式降级链尝试清单里,每次尝试附带的输出尾部行数(2026-10-07 review P2:
 *  只看综合 error 常常看不出 npm / brew 各自死在哪;每尝试取最后几行,
 *  缩进渲染在尝试行下,总量有界)。 */
const ATTEMPT_TAIL_LINES = 3;

/** provider 是否属于该 agent 的协议族(2026-10-15 模型网关卡;2026-10-16
 *  v2 起端点在 provider 级):anthropic 族只认 anthropic 切片;openai 族
 *  (kimi-code / opencode / codex)含 chat 回退 —— 与 `resolveEndpoint`
 *  的回退口径一致。codex 自 2026-11-21 起同样认 Chat 适配切片;模型级
 *  enabled/protocols 判定不进这里(禁选项仍要列在 select 里带原因后缀)。 */
function providerInAgentFamily(p: ModelProvider, agentId: string): boolean {
  const proto = agentProtocol(agentId);
  if (proto === "anthropic") return p.anthropic != null;
  if (proto === "openai") return p.openai != null || p.chat != null;
  return false;
}

/** 「默认模型」select 的一个选项(2026-10-16 v2):provider × 模型展开,
 *  值 = `<provider_id>:<model_id>` compound(provider id 是 p_+8hex 不含
 *  ":",模型 id 可含 ":" —— 一律按第一个冒号切分)。 */
interface ModelOption {
  key: string;
  provider: ModelProvider;
  model: ProviderModel;
}

/** 禁选原因(2026-10-15;2026-10-16 v2 起按 (provider, model) 判定):null
 *  = 可选。判定与原条目卡片的「使用」禁用同口径 —— `resolveEndpoint` 解析
 *  不出(缺端点 / 端点或模型被停用 / 模型 protocols 不覆盖 / codex 的行级
 *  Responses 切片缺失,Chat 适配同样可服务);「模型级停用」优先给精确的
 *  modelDisabled(2026-10-17
 *  review M6:原来落到 noEndpoint,报「没有该协议端点」误导 —— 端点其实在,
 *  可行动路径是去「设置 → 模型」重新启用该模型),其次是「模型协议归属不
 *  覆盖」的 protocolNotCovered(见下),再是「端点存在但被停用」的
 *  endpointDisabled;Codex 强制经 Chat 但无 Chat 切片时另给可行动的
 *  responsesViaChatUnavailable,均复用 `gatewayOpenAiSlices` 的模型级口径。
 *
 * 2026-10-28:新增 `protocolNotCovered` —— 「对应端点可用,但模型显式声明
 * 的 protocols 不覆盖该 agent 协议」。此前这类情形也落到 noEndpoint,报
 * 「没有 Anthropic 端点」把用户引到错误的行动路径(端点明明在,缺的是模型
 * 的协议归属)。
 *
 * 2026-10-28(review):`protocolNotCovered` 排在 `disabledEndpointFor` **之前** ——
 * 「openai 切片停用但 chat 回退可用 + 模型 protocols 不覆盖 openai」这种混合
 * 情形里,端点并未真的不可用(chat 回退同属 openai 族),报「OpenAI 端点已停用」
 * 会把用户引到走不通的行动路径;真缺的是模型的协议归属。`protocolEndpointUsable`
 * 与 `resolveEndpoint` 的端点闸同源,所以端点真不可用时会自然落到后面的
 * endpointDisabled / noEndpoint / responsesViaChatUnavailable。 */
type EntryDisableReason =
  | { kind: "noEndpoint" | "endpointDisabled"; protocol: "chat" | "anthropic" | "openai" }
  | { kind: "modelDisabled"; modelId: string }
  | { kind: "protocolNotCovered"; protocol: "chat" | "anthropic" | "openai" }
  | { kind: "responsesViaChatUnavailable" };

function modelDisableReason(
  p: ModelProvider,
  m: ProviderModel,
  agentId: string,
): EntryDisableReason | null {
  if (resolveEndpoint(p, m, agentId) !== null) {
    return null;
  }
  // 模型级停用(resolveEndpoint 的 enabled 闸):与端点无关,报模型语义。
  if (m.enabled === false) return { kind: "modelDisabled", modelId: m.id };
  // 端点可用、却因模型显式声明的 protocols 被挡住 → 精确原因(报「没有
  // 端点」/「端点已停用」都会把用户引到错误的行动路径:端点明明在,缺的是
  // 模型的协议归属)。排在 disabledEndpointFor 之前:混合情形(openai 停用
  // + chat 回退可用)下端点并未真的不可用。
  const proto = agentProtocol(agentId);
  if (
    proto !== null &&
    protocolEndpointUsable(p, agentId) &&
    !modelProtocolCovers(m, proto)
  ) {
    return { kind: "protocolNotCovered", protocol: proto };
  }
  if (agentId === "codex" && m.responses_via_chat === true) {
    return { kind: "responsesViaChatUnavailable" };
  }
  const disabledSlice = disabledEndpointFor(p, agentId);
  if (disabledSlice !== null) return { kind: "endpointDisabled", protocol: disabledSlice };
  return { kind: "noEndpoint", protocol: proto ?? "openai" };
}

/** 禁选原因后缀文案(select option 里的括号段)。 */
function disableReasonText(
  reason: EntryDisableReason,
  t: (key: string, opts?: Record<string, unknown>) => string,
): string {
  switch (reason.kind) {
    case "endpointDisabled":
      return t("agents.gateway.reason.endpointDisabled", {
        protocol: t(`agents.gateway.protocol.${reason.protocol}`),
      });
    case "modelDisabled":
      // 复用 agents.errors.modelDisabled(与 Rust sentinel
      // `model_provider_model_disabled:<id>` 同一份文案)。
      return t("agents.errors.modelDisabled", { id: reason.modelId });
    case "protocolNotCovered":
      return t("agents.gateway.reason.protocolNotCovered", {
        protocol: t(`agents.gateway.protocol.${reason.protocol}`),
      });
    case "responsesViaChatUnavailable":
      return t("agents.errors.responsesViaChatUnavailable");
    case "noEndpoint":
      return t("agents.gateway.reason.noEndpoint", {
        protocol: t(`agents.gateway.protocol.${reason.protocol}`),
      });
  }
}

/** 单个 agent 详情页的**模型网关卡**(2026-10-15 UI 收敛,替代原
 *  AgentModelPicker 条目卡片列表;设计定稿见 spec §20.5):严格边界下
 *  「绑定」与「经网关接入」二概念合一 —— 卡内只有「经网关接入」开关 +
 *  「默认模型」select,不再有逐条目的「使用 / 解除使用」按钮、端点副行、
 *  codex 启动提示。
 *
 *  2026-10-19(全量模型目录 Task 15)新增:
 *  - 「只显示绑定模型」开关(`agents_model_set_scope`,2026-10-19 Task 2):
 *    初始态经 `model_library_overview` 的 `bindings[agent].only_bound_model`;
 *  - 「网关模型目录」区块:`mergeGatewayCatalog`(库 × gateway_get_status
 *    快照合并)按 provider 分组,行徽标 = 协议 / 凭据 / 视觉 / 思考 /
 *    上下文 / Responses→Chat 适配;不可用行灰显 + 原因(模型停用 / 端点缺失 /
 *    协议不支持 / 缺少凭据);非 kaya 行(快照独有)提示「不会经网关」;
 *    网关未启用时仍展示库全量并标注;
 *  - codex 专属「全局接管」开关(`agents_model_set_global_takeover`,
 *    2026-10-19 Task 13;文案含 mandated copy「影响所有 codex 会话,含
 *    ChatGPT 桌面版」,开启前二次确认)。
 *
 *  行为:
 *  - 开关 ON:已绑定 → `agents_model_set_via_gateway(agentId, true)`;未绑定
 *    → `agents_model_bind(agentId, providerId, modelId)`(后端默认 via=true;
 *    选中值 = `<provider_id>:<model_id>` compound,2026-10-16 Task 13 起
 *    select 按 provider 分组成两级 provider→model)。
 *    网关未运行时两者都复用「现在启用网关?」确认流(offerGatewayEnable)。
 *  - 开关 OFF:`agents_model_set_via_gateway(agentId, false)`(后端 Revoke:
 *    撤除 kaya 写入的配置,库模型不直达该 agent;binding 记录保留)。
 *  - select 变更:开关 ON → 立即 `agents_model_bind` 换默认模型;开关 OFF →
 *    只更新本地 selectedModelKey,不发请求,下次开 ON 生效。
 *  - 选项 = 模型库中该 agent 协议族的 (provider, model) 展开(端点解析 /
 *    停用 / codex wire 校验全部由 `resolveEndpoint` / `disabledEndpointFor` /
 *    `gatewayOpenAiSlices` 纯函数判定,**不参与写入**);禁选项保留在 option
 *    里并带原因后缀。
 *
 *  当前生效判定不变:该 agent 的**显式绑定**(status.entry_id)。冲突徽标
 *  (drift_conflict,Rust 复算)+ 「重新接入」按钮保留在本卡。 */
function AgentGatewayCard({
  agentId,
  status,
  onStatusChange,
  onGoModels,
  onLibraryChanged,
}: {
  agentId: string;
  status: ModelConfigStatus | null;
  onStatusChange: (s: ModelConfigStatus) => void;
  /** 空库引导的出口:切到「模型」tab(2026-10-12 起同弹窗内切 tab,
   *  原 onOpenModelLibrary「开设置跳到模型列表」语义随之改名)。 */
  onGoModels: (target?: { providerId: string; modelId?: string }) => void;
  /**
   * 通知父组件**重读全部卡片的 status**(决策 D3,2026-09-10 复审):绑定走的是
   * 整条 `mutate_library` 编排,而编排无条件跑 `sync_locked` → `sync_agents`
   * 遍历**全部** `SUPPORTED_AGENT_IDS`(`src-tauri/src/model_library.rs:1253-1254`
   * → `src-tauri/src/agent_model_sync.rs:471-493`)—— 点一次「使用」可能顺带改写
   * 甚至 un-apply **另一个** agent 的配置。不重读的话,另一张卡片的详情页
   * 打开时会显示过期状态(`AgentDetail` 的 `statusRevision` 进 `useEffect` deps)。
   */
  onLibraryChanged: () => void;
}) {
  const { t } = useTranslation("settings");
  // 测试环境 mock 的 t 每次 render 都是新引用,不能进 load 的 deps。
  const tRef = useRef(t);
  tRef.current = t;
  const [providers, setProviders] = useState<ModelProvider[] | null>(null);
  // 目录徽标的视觉能力来自共享目录缓存;订阅保证冷启动加载到达后重算。
  const providerCatalog = useProviderCatalog();
  // 2026-10-07 round-1 复审:加载失败要有终态 —— 此前 catch 只 toast,
  // providers 恒 null,「加载模型列表…」永久停留(比空白更误导)。
  const [loadFailed, setLoadFailed] = useState(false);
  // §17.3(2026-10-14):per-agent 网关开关需要网关全局状态(置灰条件 =
  // owner 被异 variant 持有;toast 分支 = 网关是否启用)。打开详情即读一次,
  // 不轮询(网关状态翻转走 Settings 网关 tab,与本面板同窗口生命周期)。
  const [gateway, setGateway] = useState<GatewayStatus | null>(null);
  // 2026-10-20(批次一 Task 5,spec §5.2):投影诊断警示行展开态(默认收起)。
  const [projectionExpanded, setProjectionExpanded] = useState(false);
  const [viaBusy, setViaBusy] = useState(false);
  // 2026-10-19(全量目录 Task 15):overview(bindings + key 存在性)—— 目录
  // 排序桶 0 的绑定 provider 锚、only-bound / codex 全局接管开关的初始态
  // 都从这里读。best-effort:读不到 → null(开关不渲染,目录退化为纯库视图)。
  const [overview, setOverview] = useState<ModelLibraryOverview | null>(null);
  const openBoundModel = () => {
    const binding = overview?.bindings[agentId];
    onGoModels(binding
      ? { providerId: binding.provider_id, modelId: binding.model_id ?? undefined }
      : undefined);
  };
  const [scopeBusy, setScopeBusy] = useState(false);
  const [takeoverBusy, setTakeoverBusy] = useState(false);
  // 「默认模型」select 的本地选中(2026-10-15;2026-10-16 v2 起值为
  // `<provider_id>:<model_id>` compound):初始 = 当前绑定模型 || 同族第一
  // 个未禁用模型(下方同步 effect);开关 OFF 时的变更只落这里,下次开
  // ON 生效。
  const [selectedModelKey, setSelectedModelKey] = useState<string | null>(null);

  // review m2:setVia 尾部的 gatewayGetStatus 重取与 mount 读同闸 ——
  // 组件卸载后不再 setState。
  const mountedRef = useRef(true);
  const gatewayStatusEpoch = useRef(0);
  useEffect(
    () => () => {
      mountedRef.current = false;
    },
    [],
  );

  const refreshGatewayStatus = useCallback(async () => {
    const epoch = ++gatewayStatusEpoch.current;
    try {
      const g = await gatewayGetStatus();
      if (mountedRef.current && epoch === gatewayStatusEpoch.current) setGateway(g);
    } catch {
      /* 读不到 → 开关按可用渲染,失败在命令侧报 */
    }
  }, []);

  const publishGatewayStatus = useCallback((next: GatewayStatus) => {
    gatewayStatusEpoch.current += 1;
    if (mountedRef.current) setGateway(next);
  }, []);

  useEffect(() => {
    void refreshGatewayStatus();
  }, [refreshGatewayStatus]);

  /** overview 重读(mock / 异常形态统一收敛为 null —— undefined 不得
   *  让开关渲染守卫(overview !== null)误放行)。 */
  const refreshOverview = useCallback(async () => {
    try {
      setOverview((await modelLibraryOverview()) ?? null);
    } catch {
      setOverview(null);
    }
  }, []);

  const load = useCallback(async () => {
    try {
      setProviders(await modelLibraryList());
      setLoadFailed(false);
    } catch (e) {
      setLoadFailed(true);
      toast.error(`${tRef.current("agents.gateway.loadFailed")}: ${String(e)}`);
      return;
    }
    // overview 是目录排序 / 开关态的数据源,但读失败不阻断卡:开关不渲染、
    // 目录按纯库视图展示(与网关未跑的降级同口径)。
    await refreshOverview();
    // model_library_list / model_library_overview 会为已授权外部访问按需
    // 拉起内部监听;目录读完后必须再读一次权威网关状态,不能沿用它
    // 并行取到的恢复前 stopped 快照。
    await refreshGatewayStatus();
  }, [refreshOverview, refreshGatewayStatus]);

  useEffect(() => {
    // 详情页打开即重拉:条目可能在「模型」tab 里刚改过(打开详情是最新鲜的读点)。
    void load();
  }, [load]);

  /** 该 agent 协议族的库 provider(anthropic 族只认 anthropic 切片;openai
   *  族含 chat 回退 —— 与 resolveEndpoint 的回退口径一致;codex 的 wire
   *  校验与模型级判定在禁用原因里,不过滤掉选项)。 */
  const familyProviders = useMemo(
    () => (providers ?? []).filter((p) => providerInAgentFamily(p, agentId)),
    [providers, agentId],
  );

  /** select 选项 = 同族 provider × 模型展开(v2:绑定目标是
   *  (provider, model),不再条目级)。 */
  const familyOptions = useMemo<ModelOption[]>(
    () =>
      familyProviders.flatMap((p) =>
        p.models.map((m) => ({ key: `${p.id}:${m.id}`, provider: p, model: m })),
      ),
    [familyProviders],
  );

  /** 当前绑定对应的选项 key(status.entry_id = 绑定 provider id,2026-10-16
   *  起 wire 键名保留值换 p_ id;model_id 是同源绑定模型,Task 11 新增 wire
   *  字段)。legacy 载体绑定(entry_id 是 m_ 老 id 且 model_id 为 null)
   *  经 provider.legacy_entry_id 反查 + 该协议第一个启用覆盖模型近似解析
   *  (与 Rust `resolve_binding_target` 的 legacy 唯一服务模型同义;正常
   *  读路径会把绑定回填成新形状,这里是容错兜底)。 */
  const boundKey = useMemo(() => {
    const pid = status?.entry_id;
    if (pid == null) return null;
    const provider = (providers ?? []).find(
      (p) => p.id === pid || p.legacy_entry_id === pid,
    );
    if (!provider) return null;
    if (status?.model_id) {
      const m = provider.models.find((x) => x.id === status.model_id);
      if (m) return `${provider.id}:${m.id}`;
    }
    const proto = agentProtocol(agentId);
    const m = provider.models.find(
      (x) => x.enabled !== false && proto && modelProtocolCovers(x, proto),
    );
    return m ? `${provider.id}:${m.id}` : null;
  }, [providers, status?.entry_id, status?.model_id, agentId]);

  // selectedModelKey 同步:尚未选择(或选中项已不在族内)时,取当前绑定模型
  // (在族内即可,即使后来被禁选 —— select 要如实显示实际绑定),否则取同族
  // 第一个未禁用模型。用户在 OFF 态改选后(cur 非空且在族内)不再覆盖。
  // 2026-11-21(Responses→Chat 默认绑定策略):codex 的初次预选**原生优先** —
  // 先取第一个未禁用、走原生 Responses 的候选;没有原生候选再取第一个
  // Chat 适配候选。用户已选 / 已绑定适配模型 / 行级显式适配都不触发自动
  // 切换(cur 非空即保留,boundKey 优先于预选);其它 Agent 保持原策略
  // (第一个未禁用候选)。
  useEffect(() => {
    if (providers === null) return;
    setSelectedModelKey((cur) => {
      if (cur !== null && familyOptions.some((o) => o.key === cur)) return cur;
      if (boundKey !== null && familyOptions.some((o) => o.key === boundKey)) {
        return boundKey;
      }
      const selectable = familyOptions.filter(
        (o) => modelDisableReason(o.provider, o.model, agentId) === null,
      );
      if (agentId !== "codex") return selectable[0]?.key ?? null;
      const isNative = (o: ModelOption) =>
        !gatewayOpenAiSlices(o.provider, o.model).responsesViaChat;
      return (
        selectable.find(isNative)?.key ?? selectable[0]?.key ?? null
      );
    });
  }, [providers, familyOptions, boundKey, agentId]);

  /** 「现在启用网关?」确认流(setVia 与 bindEntry 共用,
   *  2026-10-14 实机反馈收口):网关已 enabled && running 直接返回 on;
   *  否则询问,确认则顺手启用 —— 否则「开关开了但什么都不会发生」
   *  (双开关陷阱:启用入口在另一个 tab,用户没有理由知道要去那里)。
   *  启用失败(如 keychain 授权被取消)不吞:弹 error 并返回 failed,
   *  调用方不再补 info toast(避免双 toast)。
   *  review R1(Minor-6/7):「网关已接入」的判定收紧为 enabled &&
   *  running 双真(enabled 但 listener 没起来时说「已接入」偏乐观)。
   *  2026-10-15 review F2 两处补强:
   *  - `alreadyGatewayForm`:命令刚回传的 status 已是网关形态(Rust 已写
   *    回环配置 = 网关必在跑)时,本面板 mount 时读的 gateway 快照可能
   *    陈旧 → 短路跳过确认,直接走即时生效分支;
   *  - owner 被异 variant 持有(blocked_by 非空)时不弹确认(与 via
   *    开关置灰同口径)—— 确认后启用只会吃 `gateway_owner_blocked:`
   *    裸 sentinel 上屏。 */
  const offerGatewayEnable = async (opts?: {
    alreadyGatewayForm?: boolean;
  }): Promise<{ on: boolean; failed: boolean }> => {
    if (opts?.alreadyGatewayForm === true) {
      return { on: true, failed: false };
    }
    if (gateway?.enabled === true && gateway?.running === true) {
      return { on: true, failed: false };
    }
    if (gateway?.blocked_by != null) {
      return { on: false, failed: false };
    }
    // 已授权外部访问（enabled=true）只是内部监听暂时未运行：直接补一次
    // 拉起，不再要求用户重复确认同一授权（验收 §7 按需自愈）。
    // 旧快照不代表最新授权：只有本次操作确实拿到用户的新确认，才允许
    // 写回外部访问开关。恢复监听返回 enabled=false 时必须保持关闭，
    // 不得凭陈旧 enabled=true 快照自行重新开启已撤销的外部访问。
    const hasExternalGrant = gateway?.enabled === true;
    if (!hasExternalGrant) {
      const enable = await askConfirm({
        message: t("agents.gateway.enableConfirm"),
      });
      if (!enable) return { on: false, failed: false };
    }
    try {
      const listener = gateway?.running === true ? gateway : await gatewaySetEnabled(true);
      if (!listener.enabled && !hasExternalGrant) {
        const st = await gatewaySetFlags({ external_access: true });
        publishGatewayStatus(st);
        return { on: st.enabled === true && st.running === true, failed: false };
      }
      const st = listener;
      publishGatewayStatus(st);
      return { on: st.enabled === true && st.running === true, failed: false };
    } catch (e) {
      toast.error(
        `${t("agents.gateway.failed")}: ${localizeAgentError(String(e), t)}`,
      );
      void refreshGatewayStatus();
      return { on: false, failed: true };
    }
  };

  /** 绑定一条库条目(2026-10-15 UI 收敛:入口从逐条目「使用」按钮收窄为
   *  开关 ON(未绑定)与默认模型 select 变更(开关 ON)两处):前端只传
   *  「选哪条条目」,base_url / model / key 由 Rust 从库 + keychain 解析并
   *  在同一把锁内收敛,回传收敛后的 status。
   *
   *  严格边界(2026-10-14):库模型的真实 base_url / key 永不落 agent 配置,
   *  直连形态消失 —— 绑定只可能落在网关形态(经网关接入)或 Revoke
   *  (kaya 不写配置,agent 回落自身配置)。新绑定默认 via=true:bind 后
   *  若网关未 enabled && running,复用「现在启用网关?」确认流(确认并
   *  启用成功视同即时生效)。toast 三分支:
   *  网关形态 → 路由只换 bindings 投影,运行中的 agent 下个请求即生效;
   *  via=true 但网关未跑 → 「将在网关启用后生效」(Revoke 待接入);
   *  via=false → 「未下发配置」。 */
  const bindEntry = async (optionKey: string) => {
    // compound key 切分:provider id 不含 ":",模型 id 可含 —— 按第一个
    // 冒号切(与 modelLibrary.profileProviderId 同口径)。
    const sep = optionKey.indexOf(":");
    const providerId = sep === -1 ? optionKey : optionKey.slice(0, sep);
    const modelId = sep === -1 ? "" : optionKey.slice(sep + 1);
    const provider = providers?.find((p) => p.id === providerId);
    const name = provider
      ? `${provider.name} (${modelId})`
      : optionKey;
    setViaBusy(true);
    try {
      const { status: bound, warnings } = await agentsModelBind(agentId, providerId, modelId);
      onStatusChange(bound);
      let gatewayOn = gateway?.enabled === true && gateway?.running === true;
      let enableFailed = false;
      if (bound.via_gateway === true && !gatewayOn) {
        const offer = await offerGatewayEnable({
          alreadyGatewayForm: bound.form === "gateway",
        });
        gatewayOn = offer.on;
        enableFailed = offer.failed;
      }
      if (!enableFailed) {
        toast.info(
          bound.form === "gateway" || (bound.via_gateway === true && gatewayOn)
            ? t("agents.gateway.switchDone", { name })
            : bound.via_gateway === true
              ? t("agents.gateway.pending")
              : // 防御分支:后端 bind 当前恒 via=true(2026-10-14 严格边界),
                // 此分支不可达,保留以兼容未来语义。
                t("agents.gateway.bindNoConfig", { name }),
        );
      }
      // 2026-10-07 review P2:绑定成功但收敛有非致命警告(codex 模型 catalog
      // 生成失败等)时当场提示 —— 此前只落 app_log,面板显示「使用中」而
      // 模型实际找不到。警告是 sentinel(agent_model_catalog_warning:*),
      // 逐条过 localizeAgentError 再拼(未识别的原样透传)。
      if (warnings.length > 0) {
        const detail = warnings.map((w) => localizeAgentError(w, t)).join("; ");
        toast.warning(t("agents.gateway.bindWarning", { detail }));
      }
      // 决策 D3:本次绑定可能顺带改写了**别的** agent 的配置(编排里的 sync
      // 遍历全部受支持 agent)→ 让父组件自增 statusRevision 强制重读
      // (下钻形态下打开的详情页立即重读;列表行回列表重挂时随之重读),
      // 否则详情页/列表行会一直显示过期状态。
      onLibraryChanged();
      // 2026-10-19(Task 17 e2e 抓到的真 bug):overview 是本组件
      // binding(only_bound_model / global_takeover / 目录排序桶)的数据源,
      // 此前只在 mount / setScope / setTakeover 时重读 —— 未绑定 agent
      // 首次 bind 后 overview 里**没有**这条绑定,「全局接管」开关
      // (binding != null 才渲染)要等到离开详情页重进才出现。bind 是
      // 绑定的写入点,成功后必须随之重读 overview。
      await refreshOverview();
    } catch (e) {
      toast.error(`${t("agents.gateway.switchFailed")}: ${localizeAgentError(String(e), t)}`);
      // 失败时同步一次真实状态(绑定可能已落、只是配置没跟上)。
      try {
        const latest = await agentsModelConfigGet(agentId);
        onStatusChange(latest);
        // review m1:select 变更触发的 bind 失败时,本地选中回滚到回读的
        // 真实绑定(回读也失败则保持现状)—— 否则 select 显示与生效条目
        // 永久分叉。无绑定(entry_id=null)不回滚:选中是用户下次开 ON 的
        // 素材,清掉会让开关被「无选中项」闸禁用。
        // v2:回滚选中 = 绑定 provider + model 合成的 compound key
        // (legacy 载体 model_id 为 null 时取 provider 粒度 key 的近似 ——
        // 同步 effect 会以 boundKey 再校准)。
        if (latest.entry_id !== null) {
          const provider = providers?.find(
            (p) => p.id === latest.entry_id || p.legacy_entry_id === latest.entry_id,
          );
          if (provider && latest.model_id) {
            setSelectedModelKey(`${provider.id}:${latest.model_id}`);
          }
        }
      } catch {
        /* 保持旧 status 与本地选中 */
      }
      // 失败路径同样重读全部卡片:目标 agent 收敛失败时,别的 agent 可能已经
      // 被这次编排改过了(sync 遍历全体),不重读会留下过期状态。
      onLibraryChanged();
    } finally {
      // 绑定命令自身也会按需拉起已授权网关(form==="gateway" 时
      // offerGatewayEnable 短路返回);失败也可能已恢复监听,统一收尾重读。
      await refreshGatewayStatus();
      setViaBusy(false);
    }
  };

  /** §17.3/§17.5(2026-10-14):「经网关接入」开关与「重新接入」共用同一个
   *  命令(重新接入 = 置 true,Rust 侧 force 收敛绕过漂移裁决)。Rust 在
   *  同一把锁内置位 + force 全量 sync 并回传收敛后的 status。
   *  严格边界(2026-10-14):置 true 且网关启用 → 接入生效(网关形态);
   *  置 true 但网关未启用 → 「启用后生效」(开关表达接入意图,kaya 配置
   *  维持撤除态);置 false → 撤除 kaya 写入的配置(库模型不直达该
   *  agent)。主动取消(用户在 agent 里删配置)不在这里弹任何 toast ——
   *  那是用户自己做的,徽标随 status 自然消失。 */
  const setVia = async (via: boolean) => {
    setViaBusy(true);
    try {
      const result = await agentsModelSetViaGateway(agentId, via);
      onStatusChange(result.status);
      if (result.warnings.length > 0) {
        const detail = result.warnings.map((w) => localizeAgentError(w, t)).join("; ");
        toast.warning(t("agents.gateway.bindWarning", { detail }));
      }
      // 置 true 而网关未启用时走「现在启用网关?」确认流(与 bind 共用
      // offerGatewayEnable);取消则保留「待启用」意图,via 置位保留。
      let gatewayOn = gateway?.enabled === true && gateway?.running === true;
      let enableFailed = false;
      if (via && !gatewayOn) {
        const offer = await offerGatewayEnable({
          alreadyGatewayForm: result.status.form === "gateway",
        });
        gatewayOn = offer.on;
        enableFailed = offer.failed;
      }
      if (!enableFailed) {
        toast.info(
          via
            ? gatewayOn
              ? t("agents.gateway.on")
              : t("agents.gateway.pending")
            : t("agents.gateway.off"),
        );
      }
      // 与 bind 同理(决策 D3):sync 遍历全部 agent,别的卡片可能顺带被改。
      onLibraryChanged();
    } catch (e) {
      toast.error(
        `${t("agents.gateway.failed")}: ${localizeAgentError(String(e), t)}`,
      );
      // 失败时同步一次真实状态(置位可能已落,只是收敛没跟上)。
      try {
        onStatusChange(await agentsModelConfigGet(agentId));
      } catch {
        /* 保持旧 status */
      }
      onLibraryChanged();
    } finally {
      // 成功/失败收尾都重取网关状态(命令可能已按需恢复监听)。
      await refreshGatewayStatus();
      setViaBusy(false);
    }
  };

  /** 开关翻转(2026-10-15):ON —— 选中项与当前绑定不同(含未绑定)走
   *  bindEntry(selectedModelKey)(bind 默认 via=true,一条命令换绑定 +
   *  接入;OFF 态改选只落本地,「下次开 ON 生效」就落在这一支);选中项
   *  即当前绑定 → setVia(true)。OFF —— setVia(false)(Revoke,binding
   *  记录保留)。未绑定且无选中项(同族无可选条目)时开关本身已被
   *  disabled 挡住,这里是第二道闸。 */
  const onToggle = (on: boolean) => {
    if (on) {
      // review M1:已绑定但 OFF 态改选过(selectedModelKey ≠ 当前绑定)
      // 时必须走 bind 换绑 —— 否则 setVia(true) 会把旧绑定接回,select 显示
      // 与生效条目永久分叉。
      if (selectedModelKey !== null && selectedModelKey !== boundKey) {
        void bindEntry(selectedModelKey);
      } else if (status?.entry_id != null) {
        void setVia(true);
      }
    } else {
      void setVia(false);
    }
  };

  /** 默认模型 select 变更:开关 ON → 立即 bind 切换(运行中的 agent 下个
   *  请求即生效);OFF → 只更新本地选中,不发请求,下次开 ON 生效。 */
  const onSelectModel = (optionKey: string) => {
    setSelectedModelKey(optionKey);
    if (status?.via_gateway === true) void bindEntry(optionKey);
  };

  // ─── 2026-10-19 全量目录 Task 15:目录合并 + only-bound + codex 接管 ───

  /** 当前 agent 的绑定(overview.bindings[agentId];overview 未载入 → null)。 */
  const binding = overview?.bindings[agentId] ?? null;

  /** 网关目录合并行(库 × 网关快照;排序桶见 mergeGatewayCatalog)。
   *  Array.isArray 守卫:测试 mock 可能让 model_library_list resolve
   *  undefined(既有用例),此时目录退化为空。 */
  const catalogRows = useMemo<MergedGatewayRow[]>(
    () =>
      Array.isArray(providers)
        ? mergeGatewayCatalog(
            { providers, bindings: overview?.bindings ?? {}, agentId },
            gateway,
          )
        : [],
    [providers, overview, gateway, agentId, providerCatalog],
  );

  /** 网关在跑 ⟺ 快照是路由事实(未启用 / 异 variant 持有 → 目录按库展示,
   *  凭据就绪状态未知,不按「缺少凭据」灰显)。 */
  const gatewayLive = gateway?.enabled === true && gateway?.running === true;

  /** 行的展示态原因:网关在跑时凭据缺失才算不可用原因;未跑时只有
   *  模型停用 / 端点 / 协议这类库侧事实灰显。 */
  const rowReason = (row: MergedGatewayRow) => {
    const reason = mergedRowReason(row, agentId);
    if (!gatewayLive && reason === "noCredential") return null;
    return reason;
  };

  const catalogStats = useMemo(() => {
    const providerCount = new Set(
      catalogRows.filter((r) => !r.foreign).map((r) => r.provider_id),
    ).size;
    const available = catalogRows.filter((r) => rowReason(r) === null).length;
    return { providerCount, available, unavailable: catalogRows.length - available };
    // rowReason 依赖 gatewayLive:一并进 deps。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [catalogRows, gatewayLive]);

  /** 分组渲染:行已按写入桶排序,相邻同 provider 的行归一组(组头 =
   *  provider_name;foreign 行(provider 已不在库)自然成末组)。
   *  2026-10-19 Task 16 起实现抽到 modelStatus.groupCatalogRows,
   *  SettingsGateway 只读目录共用。 */
  const catalogGroups = useMemo(() => groupCatalogRows(catalogRows), [catalogRows]);

  /** 「只显示绑定模型」开关(2026-10-19 Task 2):命令在同一把锁内置位 +
   *  force sync,回传收敛后的 provider 列表;overview 重读刷新开关态。 */
  const setScope = async (on: boolean) => {
    setScopeBusy(true);
    try {
      setProviders(await agentsModelSetScope(agentId, on));
    } catch (e) {
      toast.error(
        `${t("agents.gateway.onlyBoundModel.failed")}: ${localizeAgentError(String(e), t)}`,
      );
    } finally {
      await refreshOverview();
      await refreshGatewayStatus();
      setScopeBusy(false);
    }
  };

  /** codex「全局接管」开关(2026-10-19 Task 13,spec §7.4):写 base
   *  `~/.codex/config.toml`(快照先行)—— 影响所有 codex 会话(含 ChatGPT
   *  桌面版拉起),开启前必须二次确认;成败都重读 overview 复位开关态。 */
  const setTakeover = async (on: boolean) => {
    if (on) {
      const ok = await askConfirm({
        message: t("agents.gateway.takeover.confirm"),
      });
      if (!ok) return;
    }
    setTakeoverBusy(true);
    try {
      const result = await agentsModelSetGlobalTakeover(agentId, on);
      onStatusChange(result.status);
      if (result.warnings.length > 0) {
        const detail = result.warnings.map((w) => localizeAgentError(w, t)).join("; ");
        toast.warning(t("agents.gateway.bindWarning", { detail }));
      }
      toast.info(t(on ? "agents.gateway.takeover.on" : "agents.gateway.takeover.off"));
    } catch (e) {
      toast.error(
        `${t("agents.gateway.takeover.failed")}: ${localizeAgentError(String(e), t)}`,
      );
    } finally {
      await refreshOverview();
      await refreshGatewayStatus();
      setTakeoverBusy(false);
    }
  };

  if (!status?.supported) return null;

  return (
    <div className="agent-providers" tabIndex={-1} data-testid={`agent-gateway-card-${agentId}`}>
      {providers === null && !loadFailed && (
        // 2026-10-07 review P2:打开详情即重拉库,此前加载中一片空白(慢盘 /
        // keychain 抖动时像坏了)。
        <div className="hint" data-testid={`agent-gateway-loading-${agentId}`}>
          {t("agents.gateway.loading")}
        </div>
      )}
      {providers === null && loadFailed && (
        // 加载失败终态(toast 已带原因):给重试入口,不再永久停在加载态。
        <div className="hint" data-testid={`agent-gateway-loadfailed-${agentId}`}>
          {t("agents.gateway.loadFailed")}
          <button
            className="ghost-btn"
            data-testid={`agent-gateway-retry-${agentId}`}
            onClick={() => {
              setLoadFailed(false);
              void load();
            }}
          >
            {t("agents.refresh")}
          </button>
        </div>
      )}
      {providers !== null && (
        <>
          {/* 2026-10-20(批次一 Task 5,spec §5.2):投影诊断警示行 ——
              gateway.projection_diag 里有该 agent 的 excluded(>0)时
              渲染警示行 + 展开明细 + 「去设置」按钮。点「去设置」走既
              有 onGoModels()(切到「模型」tab,与空库引导同一出口)。
              摘要按 provider 聚合「名(reason)」前 3 条;展开后逐条
              列(provider + model + reason)。best-effort:projection_diag
              缺失 / 该 agent 暂无 excluded → 不渲染。
              2026-10-21(review I1):**凭据判定不权威**时(网关未运行 /
              快照不可用)整段不渲染 —— 此刻诊断不含凭据结论,拿它当
              「未接入」提示是事实性错误(镜像同文件 `rowReason` 的
              `!gatewayLive` 纪律)。 */}
          {gateway != null &&
            (() => {
              const diag = gateway.projection_diag.find(
                (d) => d.agent_id === agentId,
              );
              if (!diag || diag.excluded.length === 0) return null;
              if (diag.authoritative === false) return null;
              const providersCount = new Set(
                diag.excluded.map((e) => e.provider_id),
              ).size;
              // 摘要:按 provider 聚合 → 「名(reason)」前 3 条;reason
              // 经 i18n 翻译(snake_case 直接作 key 末段,2026-10-20 批次一
              // Task 5 review #1)。条目模板与分隔符也走 i18n(2026-10-21
              // review:硬编码全角括号 / 「、」在 en locale 下串味)。
              const summary = (() => {
                const seen = new Map<string, { name: string; reason: string }>();
                for (const e of diag.excluded) {
                  if (!seen.has(e.provider_id)) {
                    seen.set(e.provider_id, {
                      name: e.provider_name,
                      reason: e.reason,
                    });
                  }
                }
                return Array.from(seen.values())
                  .slice(0, 3)
                  .map((s) =>
                    t("agents.gateway.projectionSummaryItem", {
                      name: s.name,
                      reason: t(`agents.gateway.projectionReason.${s.reason}`),
                    }),
                  )
                  .join(t("agents.gateway.projectionListSeparator"));
              })();
              return (
                <div
                  className="agent-gateway-projection-warning"
                  data-testid={`agent-gateway-projection-warning-${agentId}`}
                >
                  <div className="agent-gateway-projection-warning-row">
                    {t("agents.gateway.projectionWarning", {
                      providers: providersCount,
                      models: diag.excluded.length,
                      summary,
                    })}
                  </div>
                  <div className="agent-gateway-projection-warning-actions">
                    <button
                      className="ghost-btn"
                      data-testid={`agent-gateway-projection-details-${agentId}`}
                      onClick={() => setProjectionExpanded((v) => !v)}
                    >
                      {t("agents.gateway.projectionDetails")}
                    </button>
                    <button
                      className="ghost-btn ml-8"
                      data-testid={`agent-gateway-projection-go-settings-${agentId}`}
                      onClick={openBoundModel}
                    >
                      {t("agents.gateway.projectionGoSettings")}
                    </button>
                  </div>
                  {projectionExpanded && (
                    <ul
                      className="agent-gateway-projection-warning-list"
                      data-testid={`agent-gateway-projection-details-list-${agentId}`}
                    >
                      {diag.excluded.map((e, i) => (
                        <li
                          key={`${e.provider_id}:${e.model_id}:${i}`}
                          data-testid={`agent-gateway-projection-detail-${agentId}-${i}`}
                        >
                          <code>{e.provider_name}</code>
                          <span className="hint">
                            {t("agents.gateway.projectionDetail", {
                              model: e.model_id,
                              reason: t(
                                `agents.gateway.projectionReason.${e.reason}`,
                              ),
                            })}
                          </span>
                        </li>
                      ))}
                    </ul>
                  )}
                </div>
              );
            })()}
          {/* 「经网关接入」开关(2026-10-15 UI 收敛,原绑定卡片内 via 开关
              提升为卡的唯一开关):ON = 接入(已绑定置 via=true / 未绑定按
              select 选中项 bind);OFF = Revoke(撤除 kaya 配置,binding
              记录保留)。owner 被异 variant 持有时置灰(与网关总开关同源);
              未绑定且无可选条目时同样置灰(开了也没有可绑的条目)。 */}
          <div className="agent-provider-via">
            <label className="agent-provider-via-label">
              <input
                type="checkbox"
                data-testid={`agent-gateway-toggle-${agentId}`}
                checked={status.via_gateway === true}
                disabled={
                  viaBusy ||
                  gateway?.blocked_by != null ||
                  (status.entry_id == null && selectedModelKey === null)
                }
                onChange={(e) => onToggle(e.target.checked)}
              />
              {t("agents.gateway.toggle")}
            </label>
            <span className="hint">{t("agents.gateway.hint")}</span>
            {gateway?.blocked_by != null && (
              <span className="hint">
                {t("agents.gateway.blocked", { variant: gateway.blocked_by })}
              </span>
            )}
          </div>
          {familyOptions.length === 0 ? (
            // 无同族条目:给出去处(模型统一在「模型」tab 管理)。
            <div className="hint">
              {t("agents.gateway.empty")}
              <button
                className="ghost-btn ml-8"
                data-testid={`agent-gateway-empty-cta-${agentId}`}
                onClick={openBoundModel}
              >
                {t("agents.gateway.emptyCta")}
              </button>
            </div>
          ) : (
            <div className="agent-provider-via">
              <label>{t("agents.gateway.defaultModel")}</label>
              <button className="ghost-btn" data-testid={`agent-model-settings-${agentId}`}
                onClick={openBoundModel}>{t("agents.gateway.projectionGoSettings")}</button>
              <select
                data-testid={`agent-gateway-model-select-${agentId}`}
                value={selectedModelKey ?? ""}
                disabled={viaBusy || gateway?.blocked_by != null}
                onChange={(e) => onSelectModel(e.target.value)}
              >
                {/* 两级 provider→model(2026-10-16 Task 13):optgroup 按
                    provider 分组,组标签 = 供应商名,option = 模型 id(禁选
                    原因后缀不变);值仍是 `<provider_id>:<model_id>` compound。
                    无模型的 provider 产空组,直接跳过。 */}
                {familyProviders
                  .filter((p) => p.models.length > 0)
                  .map((p) => (
                    <optgroup
                      key={p.id}
                      label={p.name}
                      data-testid={`agent-gateway-model-group-${agentId}-${p.id}`}
                    >
                      {p.models.map((m) => {
                        const key = `${p.id}:${m.id}`;
                        const reason = modelDisableReason(p, m, agentId);
                        return (
                          <option key={key} value={key} disabled={reason !== null}>
                            {m.id}
                            {reason !== null ? `(${disableReasonText(reason, t)})` : ""}
                          </option>
                        );
                      })}
                    </optgroup>
                  ))}
              </select>
            </div>
          )}
          {/* 「只显示绑定模型」开关(2026-10-19 全量目录 Task 2):绑定 UX
              规模控制(非安全边界 —— 网关仍接受其它 kaya/ 别名)。开关态 =
              overview.bindings[agent].only_bound_model;overview 未载入不渲染。
              未绑定(entry_id=null)时置灰(命令作用在绑定记录上)。 */}
          {overview !== null && (
            <div className="agent-provider-via">
              <label className="agent-provider-via-label">
                <input
                  type="checkbox"
                  data-testid={`agent-gateway-scope-${agentId}`}
                  checked={binding?.only_bound_model === true}
                  disabled={
                    scopeBusy ||
                    viaBusy ||
                    gateway?.blocked_by != null ||
                    status?.entry_id == null
                  }
                  onChange={(e) => void setScope(e.target.checked)}
                />
                {t("agents.gateway.onlyBoundModel.label")}
              </label>
              <span className="hint">{t("agents.gateway.onlyBoundModel.hint")}</span>
            </div>
          )}
          {/* 冲突徽标(§17.5,数据源是 Rust 回传的 drift_conflict —— 刻意不
              复用值比对:网关形态下端点值与条目永远不相等,值比对必误报)+
              「重新接入」(= setVia(true),Rust force 收敛绕过漂移裁决)。 */}
          {status.drift_conflict === true && (
            <span className="hint" data-testid={`agent-gateway-conflict-${agentId}`}>
              {t("agents.gateway.conflict")}
              {" — "}
              {t("agents.gateway.conflictHint")}
              <button
                className="ghost-btn ml-8"
                disabled={viaBusy}
                onClick={() => void setVia(true)}
                data-testid={`agent-gateway-reattach-${agentId}`}
              >
                {t("agents.gateway.reattach")}
              </button>
            </span>
          )}
          {/* 网关模型目录(2026-10-19 全量目录 Task 15):库 × 网关快照合并,
              按 provider 分组;不可用行灰显 + 原因;非 kaya 行(快照独有)提示
              「不会经网关」;网关未启用时仍展示库全量并标注(凭据状态未知)。 */}
          <div
            className="agent-gateway-catalog"
            data-testid={`agent-gateway-catalog-${agentId}`}
          >
            <div className="agent-gateway-catalog-head">
              <span>{t("agents.gateway.catalog.title")}</span>
              <span className="hint">
                {t("agents.gateway.catalog.stats", {
                  providers: catalogStats.providerCount,
                  available: catalogStats.available,
                  unavailable: catalogStats.unavailable,
                })}
              </span>
            </div>
            {!gatewayLive && (
              <span className="hint" data-testid={`agent-gateway-catalog-off-${agentId}`}>
                {gateway?.running
                  ? t("agents.gateway.catalog.externalAccessOff")
                  : t("agents.gateway.catalog.gatewayOff")}
              </span>
            )}
            <ul className="agent-catalog-list">
              {catalogGroups.map((g) => (
                <li key={g.providerId}>
                  <div
                    className="agent-catalog-provider"
                    data-testid={`agent-gateway-catalog-group-${agentId}-${g.providerId}`}
                  >
                    {g.providerName}
                  </div>
                  <ul className="agent-catalog-rows">
                    {g.rows.map((row) => {
                      const reason = rowReason(row);
                      const route = agentCatalogRouteBadge(row, agentId);
                      return (
                        <li
                          key={row.key}
                          className={
                            reason !== null
                              ? "agent-catalog-row agent-catalog-row--off"
                              : "agent-catalog-row"
                          }
                          data-testid={`agent-gateway-catalog-row-${agentId}-${row.key}`}
                        >
                          <span className="agent-catalog-row-name">
                            {row.display_name}
                          </span>
                          <code className="agent-catalog-alias">{row.alias}</code>
                          <span className="agent-catalog-badges">
                            {row.anthropic && (
                              <span className="agent-chip">
                                {t("agents.gateway.protocol.anthropic")}
                              </span>
                            )}
                            {row.openai_chat && (
                              <span className="agent-chip">
                                {t("agents.gateway.protocol.chat")}
                              </span>
                            )}
                            {row.openai_responses && (
                              <span className="agent-chip">
                                {t("agents.gateway.protocol.responses")}
                              </span>
                            )}
                            {route && (
                              <span className={route === "nativeRoute" ? "agent-chip" : "agent-chip agent-chip--warn"}>
                                {t(`agents.gateway.catalog.${route}`)}
                              </span>
                            )}
                            {reason === null && agentId === "codex" && row.responses_compact_passthrough === false && (
                              <span className="agent-chip agent-chip--warn">
                                {t("agents.gateway.catalog.compactUnavailable")}
                              </span>
                            )}
                            {reason === null && agentId === "claude-code" && row.anthropic_count_tokens_passthrough === false && (
                              <span className="agent-chip agent-chip--warn">
                                {t("agents.gateway.catalog.countTokensUnavailable")}
                              </span>
                            )}
                            {reason === null && agentId === "opencode" && row.context_window != null && row.max_output_tokens == null && (
                              <span className="agent-chip agent-chip--warn">
                                {t("agents.gateway.catalog.outputEstimate")}
                              </span>
                            )}
                            {gatewayLive && row.credential_ready && (
                              <span className="agent-chip">
                                {t("agents.gateway.catalog.credential")}
                              </span>
                            )}
                            {row.vision && (
                              <span className="agent-chip">
                                {t("agents.gateway.catalog.vision")}
                              </span>
                            )}
                            {row.thinking && (
                              <span className="agent-chip">
                                {t("agents.gateway.catalog.thinking")}
                              </span>
                            )}
                            {row.context_window != null && (
                              <span className="agent-chip">
                                {t("agents.gateway.catalog.context", {
                                  value: formatContextWindow(row.context_window),
                                })}
                              </span>
                            )}
                            {row.max_output_tokens != null && (
                              <span className="agent-chip">
                                {t("agents.gateway.catalog.output", {
                                  value: formatContextWindow(row.max_output_tokens),
                                })}
                              </span>
                            )}
                          </span>
                          {reason !== null && (
                            <span className="hint">
                              ({t(`agents.gateway.catalog.reason.${reason}`)})
                            </span>
                          )}
                          {row.foreign && (
                            <span className="hint">
                              {t("agents.gateway.catalog.foreign")}
                            </span>
                          )}
                        </li>
                      );
                    })}
                  </ul>
                </li>
              ))}
            </ul>
          </div>
          {/* codex「全局接管」开关(2026-10-19 Task 13,spec §7.4):只对 codex
              渲染;开启前二次确认(影响所有 codex 会话,含 ChatGPT 桌面版)。 */}
          {agentId === "codex" && overview !== null && binding != null && (
            <div className="agent-provider-via">
              <label className="agent-provider-via-label">
                <input
                  type="checkbox"
                  data-testid={`agent-gateway-takeover-${agentId}`}
                  checked={binding.global_takeover === true}
                  disabled={takeoverBusy || viaBusy || gateway?.blocked_by != null}
                  onChange={(e) => void setTakeover(e.target.checked)}
                />
                {t("agents.gateway.takeover.label")}
              </label>
              <span className="hint">{t("agents.gateway.takeover.hint")}</span>
            </div>
          )}
        </>
      )}
    </div>
  );
}

/** 列表行:状态点(安装态 + 任务进行中)+ 版本/运行徽标 + 接入模型副行。
 *  status 自取(与详情页同一条 agentsModelConfigGet 路径);绑定名经
 *  store 的 modelLibraryProviders 反查(2026-10-16 v2:同时比
 *  legacy_entry_id),查不到显示 entry_id。
 *  2026-10-15 UI 收敛:绑定名只在 `via_gateway === true` 时显示 ——
 *  严格边界下 via=false 的绑定只是占位(Revoke,库模型不直达该 agent),
 *  显示绑定名会误导为「在用」。
 *  2026-10-15 文案收尾:副行不再是裸条目名/「未绑定」—— 接入中带
 *  「模型:」前缀(`agents.boundModel`),未接入显示「未接入模型网关」
 *  (`agents.notBound`,与详情页「模型网关」卡同一术语)。
 *  2026-10-16 round-3 M3:status 读取失败显示「状态读取失败」
 *  (`agents.boundUnknown`),不回落成确定的「未接入」。 */
function AgentRow({
  agent,
  st,
  statusRevision,
  onOpen,
}: {
  agent: AgentInfo;
  st: AgentTaskState | undefined;
  statusRevision: number;
  onOpen: (id: string) => void;
}) {
  const { t } = useTranslation("settings");
  const [status, setStatus] = useState<ModelConfigStatus | null>(null);
  // 2026-10-16 发版 review round-3 M3:读状态失败要显示「未知」而不是
  // 回落「未接入模型网关」—— status 恒 null 时 boundName 的 else 分支会把
  // 读取错误伪装成确定的未接入状态(用户据此操作 = 误判)。行内提示而不
  // toast:每行各自读,失败时一屏 toast 比缺副行更糟。
  const [statusFailed, setStatusFailed] = useState(false);
  const providers = useStore((s) => s.modelLibraryProviders);
  useSyncExternalStore(subscribeRunningAgents, runningAgentsVersion);
  const runningInstances = listRunningAgents().filter((r) => r.agentId === agent.id);

  useEffect(() => {
    let dead = false;
    if (isTerminalOnlyAgent(agent.id)) return;
    agentsModelConfigGet(agent.id)
      .then((s) => {
        if (dead) return;
        setStatus(s);
        setStatusFailed(false);
      })
      .catch(() => {
        /* 读失败:副行显示未知态(不伪装「未接入」),详情页打开时重读 */
        if (!dead) setStatusFailed(true);
      });
    return () => {
      dead = true;
    };
  }, [agent.id, statusRevision]);

  const tone = st?.running ? "warn" : agent.installed ? "ok" : "off";
  const toneTitle = st?.running
    ? t("agents.installing")
    : agent.installed
      ? t("agents.installed")
      : t("agents.notInstalled");
  // v2(2026-10-16):entry_id 装的是 provider id(legacy 载体可能是 m_
  // 老 id,故同时比 legacy_entry_id);显示名带模型 id(与 Rust
  // `provider_model_display` 的「provider 名 (模型 id)」同口径),
  // 查不到显示原始 id。
  const boundProvider =
    status?.entry_id != null
      ? providers.find(
          (e) => e.id === status.entry_id || e.legacy_entry_id === status.entry_id,
        )
      : undefined;
  const boundDisplay = boundProvider
    ? status?.model_id
      ? `${boundProvider.name} (${status.model_id})`
      : boundProvider.name
    : (status?.entry_id ?? "");
  const boundName = statusFailed
    ? t("agents.boundUnknown")
    : status?.entry_id != null && status.via_gateway === true
      ? t("agents.boundModel", { name: boundDisplay })
      : t("agents.notBound");

  return (
    <SettingsItemRow
      statusTone={tone}
      statusTitle={toneTitle}
      statusTestId={`agent-row-status-${agent.id}`}
      title={agent.display_name}
      subtitle={
        <span className="hint hint--sub" data-testid={`agent-bound-${agent.id}`}>
          {st?.running ? (
            <span data-testid={`agent-installing-${agent.id}`}>{t("agents.installing")}</span>
          ) : (
            isTerminalOnlyAgent(agent.id) ? t("agents.nativeTerminal") : boundName
          )}
        </span>
      }
      trailing={
        <>
          {agent.installed ? (
            <span className="agent-chip" data-testid={`agent-version-${agent.id}`}>
              {agent.version ? `v${agent.version}` : t("agents.versionUnknown")}
            </span>
          ) : (
            <span className="agent-chip agent-chip--muted">{t("agents.notInstalled")}</span>
          )}
          {runningInstances.length > 0 && (
            <span
              className="agent-chip"
              data-testid={`agent-running-badge-${agent.id}`}
              title={runningInstances.map((r) => r.instanceId).join(", ")}
            >
              {t("agents.running")}
            </span>
          )}
        </>
      }
      onClick={() => onOpen(agent.id)}
      testId={`agent-card-${agent.id}`}
    />
  );
}

/** 单个 agent 详情页(2026-10-13 下钻化,原 AgentCard 卡片):标题下一行是
 *  版本徽标 / 运行态徽标(自原卡片头迁入,testid 原值),下方三区 ——
 *  安装管理(更新/卸载/安装按钮组 + runtime 分叉警告 + 任务状态行/日志)、
 *  识别名(命令名覆盖编辑)、模型网关(恒展开的 AgentGatewayCard)。
 *  操作区布局(2026-08-15 修复):已装 = 更新 + 卸载(can_uninstall 才显示,
 *  2026-08-27);未装 = 安装/在终端安装。
 *  运行态徽标(2026-10-12 设置页重设计 Task 2):runningAgents 注册表里
 *  有该 agentId 的实例时在版本徽标旁显示「运行中」(title 带实例 ID 列表)。 */
function AgentDetail({
  agent,
  st,
  taskBusy,
  statusRevision,
  onLibraryChanged,
  onGoModels,
  onRefresh,
  onInstall,
  onInstallTerminal,
  onInstallRuntime,
  onUpdate,
  onUpdateTerminal,
  onUninstall,
  onDismissTask,
  onLaunch,
  onOpenTerminal,
  onBack,
}: {
  agent: AgentInfo;
  st: AgentTaskState | undefined;
  /** 面板内有任务在跑(2026-10-06 单任务闸防点):禁用本卡片的后台
   *  安装/更新/卸载/修复按钮(本卡片自身的任务中状态由 st.running
   *  表达,不经过此 prop)。 */
  taskBusy: boolean;
  /** 库被改动后自增的计数(2026-09-10 agent 配置归属收敛 §3.3 决策 D3):
   *  绑定走整条编排,其同步可能改了**任意** agent 的配置文件,所有卡片都要
   *  重读 status。 */
  statusRevision: number;
  onLibraryChanged: () => void;
  /** 空列表引导的出口(切到「模型」tab) */
  onGoModels: (target?: { providerId: string; modelId?: string }) => void;
  /** 面板级刷新(返回新列表,命令名保存后对比 installed 翻转用,
   *  2026-09-13 改名覆盖层) */
  onRefresh: () => Promise<AgentInfo[] | null>;
  onInstall: (agentId: string, enableObservation?: boolean) => void;
  onInstallTerminal: (agent: AgentInfo) => void;
  /** 运行时不可见时的一键修复(装进当前运行时 prefix;刻意多一份副本) */
  onInstallRuntime: (agentId: string) => void;
  onUpdate: (agentId: string) => void;
  onUpdateTerminal: (agentId: string) => void;
  onUninstall: (agentId: string) => void;
  /** 关掉详情页的失败状态块(隐藏 installState 对应条目,条目留作 tombstone;
   *  2026-10-07 review P2:失败块此前只能等下次操作覆盖,面板越用越脏) */
  onDismissTask: (agentId: string) => void;
  onLaunch: () => void;
  onOpenTerminal: () => void;
  /** 返回列表(2026-10-13 下钻化;立即生效语义,无确认闸) */
  onBack: () => void;
}) {
  const { t } = useTranslation("settings");
  /** 当前生效模型配置 + 绑定(supported=false 的 agent 不显示模型入口) */
  const [status, setStatus] = useState<ModelConfigStatus | null>(null);
  // 测试环境 mock 的 t 每次 render 都是新引用,不能进 effect deps(见 AgentGatewayCard)
  const tRef = useRef(t);
  tRef.current = t;

  // 2026-10-12 运行态徽标:订阅 runningAgents 注册表(模块级版本号),
  // 按 agentId 过滤出该卡片的运行中实例。
  useSyncExternalStore(subscribeRunningAgents, runningAgentsVersion);
  const runningInstances = listRunningAgents().filter((r) => r.agentId === agent.id);

  // ─── 2026-09-13 改名覆盖层:命令名编辑(识别名 = builtin ∪ 自定义)───
  const [commandsOpen, setCommandsOpen] = useState(false);
  const [commandsDraft, setCommandsDraft] = useState("");
  const [commandsBusy, setCommandsBusy] = useState(false);
  const commandsPending = useRef(false);
  const commandsBaseline = useRef("");
  const commandsEditorRef = useRef<HTMLDivElement>(null);
  const commandsTriggerRef = useRef<HTMLButtonElement>(null);
  const navigation = useOptionalAppNavigation();
  useEffect(() => {
    if (!commandsOpen) return;
    const editor = commandsEditorRef.current;
    return () => {
      const active = document.activeElement;
      const trigger = commandsTriggerRef.current;
      if ((active === document.body || (active && editor?.contains(active)))
        && trigger?.isConnected && !trigger.closest("[inert]")) trigger.focus();
    };
  }, [commandsOpen]);
  /** 识别名全集:builtin 名在前(检测优先),次接 catalog 进程别名
   *  (2026-09-27 v2.4.4,如 kimi-code 的 proctitle 改写名),后接自定义名
   *  (保序去重,与 Rust effective_commands 同口径)。 */
  const recognizedNames = [
    agent.detect_command,
    ...agent.aliases,
    ...agent.extra_commands,
  ].filter((c, i, arr) => arr.indexOf(c) === i);

  const openCommandsEditor = () => {
    commandsBaseline.current = agent.extra_commands.join(", ");
    setCommandsDraft(commandsBaseline.current);
    setCommandsOpen(true);
  };

  /** 保存命令名:逗号/中文逗号分隔,trim + 去空后整体替换;
   *  空输入 = 删除该 agent 的覆盖。detect 不到不阻止保存(spec §4),
   *  但保存后 installed 由 true 翻成 false 时 toast 警告。 */
  const saveCommands = async (): Promise<boolean> => {
    if (!commandsOpen || commandsPending.current) return false;
    commandsPending.current = true;
    const names = commandsDraft
      .split(/[,，]/)
      .map((s) => s.trim())
      .filter((s) => s.length > 0);
    setCommandsBusy(true);
    const wasInstalled = agent.installed;
    try {
      await agentOverridesSet(agent.id, names);
      toast.info(t("agents.commands.saved", { agent: agent.display_name }));
      setCommandsOpen(false);
      const next = await onRefresh();
      const now = next?.find((a) => a.id === agent.id);
      if (wasInstalled && now && !now.installed) {
        toast.warning(
          t("agents.commands.notDetectedAfterRename", { agent: agent.display_name }),
        );
      }
      return true;
    } catch (e) {
      // 2026-10-06:Rust 校验错误是 sentinel,经 localizeAgentError
      // 映射到当前 locale(此前中文 Err 文案在英文界面原样透出)。
      toast.error(`${t("agents.commands.saveFailed")}: ${localizeAgentError(String(e), t)}`);
      return false;
    } finally {
      commandsPending.current = false;
      setCommandsBusy(false);
    }
  };
  useScopedDraft({
    id: `agents:${agent.id}:commands`,
    label: t("agents.sectionCommands"),
    isDirty: () => commandsOpen && commandsDraft !== commandsBaseline.current,
    isSaving: () => commandsPending.current,
    discard: () => setCommandsOpen(false),
    save: saveCommands,
  });
  const cancelCommands = () => {
    if (!navigation) { setCommandsOpen(false); return; }
    void navigation.confirmLeave().then((allowed) => { if (allowed) setCommandsOpen(false); });
  };

  // ─── 2026-10-21 通用 Agent 配置优化(2026-10-22 内联进本卡)───
  // 设置页「优化配置」发起 inline host 回合:回合消息全部打 hiddenInChat
  // 不上 Chat 屏,进展在本卡内呈现 —— analyzing(回合在途)→ 提案到达
  // 出统一清单(扫 messages 里 origin="settings" 的最新一条,由
  // ConfigOptimizePanel 把 AI 建议与内置推荐 tune 合并成一张可勾选清单,
  // 底部一个「应用所选」;两路**各自**反馈 —— 一路失败另一路照常应用,
  // 失败的那一路在卡上留「未应用」痕迹)→ 回合结束无提案则
  // no_suggestions / failed(chat_finished 钩子推进)。
  // **本卡片自己不写盘** —— 写入的唯一入口是用户在清单上点「应用所选」。
  // 聊天入口(自然语言让 AI 分析 / 装机引导 toast)不变:建议卡照旧在
  // 消息流上屏。
  const [optimizeBusy, setOptimizeBusy] = useState(false);
  // 2026-10-22 review F4-1:切 agent(下钻形态同实例换 prop)时复位 busy ——
  // A 的分析在途时切到 B,B 的「优化配置」按钮不该继续显示「分析中…」
  // (A 的 analyzeConfig 收尾时才会把它置回 false)。
  useEffect(() => {
    setOptimizeBusy(false);
  }, [agent.id]);
  const inlinePhase = useStore((s) => s.configOptimizeInline[agent.id]);
  // Render-isolation 纪律(同 Chat.tsx / StatusPill.tsx):**不要**直接
  // `useStore((s) => s.messages)` —— 每条消息变化都换数组引用 → 详情页
  // 整棵子树(模型库卡 / 网关目录卡 / 配置优化清单)在流式期间逐帧重
  // 渲染,且每个 delta 还要复制一次整份消息数组。inline 分析回合恰好
  // 在详情页打开时流式跑,正好踩满。
  //
  // 窄 selector:只取**匹配本 agent 的那一条** origin="settings" 提案
  // 消息(倒扫取最近一条,与旧的全量倒扫语义一致)。返回消息对象引用
  // 本身(zustand 默认 Object.is 比较)—— 别的消息变化时引用不变,不重
  // 渲染;无提案时返回 null(也是稳定引用)。
  const inlineProposalMsg = useStore((s) => {
    // 过滤依据 = **最近一次 inline 分析的会话**(条目里记的
    // conversationId),不是「用户当前正在看的会话」—— 分析是在设置页
    // 弹窗里发起的,发起时的会话才是那次分析的会话。
    const analysisConversationId = s.configOptimizeInline[agent.id]?.conversationId;
    for (let i = s.messages.length - 1; i >= 0; i--) {
      const m = s.messages[i];
      if (
        m.configOptimizeProposal?.origin === "settings" &&
        m.configOptimizeProposal.agentId === agent.id &&
        (!analysisConversationId ||
          m.configOptimizeProposal.conversationId === analysisConversationId)
      ) {
        return m;
      }
    }
    return null;
  });

  const analyzeConfig = async () => {
    setOptimizeBusy(true);
    try {
      // outcome → toast 的映射在 analyzeAgentConfig 里(两个入口共用);
      // "settings" 入口登记 inline 路由:回合消息打 hiddenInChat,
      // 提案到达后由本卡内联渲染(不进 Chat 消息流)。
      await analyzeAgentConfig(agent.id, "settings");
    } catch (e) {
      toast.error(`${tRef.current("agents.configOptimize.analyzeFailed")}: ${String(e)}`);
    } finally {
      setOptimizeBusy(false);
    }
  };

  // ─── 2026-10-14 Agent 优化配置(Agent Tune)——
  // 不支持的 agent(agents_tune_get reject)整段不渲染,静默降级;
  // apply / unapply 返回的 TuneStatus 原地刷新,不再发 get。
  const [tune, setTune] = useState<TuneStatus | null>(null);
  const [tuneUnavailable, setTuneUnavailable] = useState(false);
  const [tuneBusy, setTuneBusy] = useState<"apply" | "revert" | null>(null);
  // 2026-10-15 review F2:切 agent(下钻形态同实例换 prop)时作废旧 agent
  // 的在途 apply/revert —— 迟到的 setTune 会写进新 agent 的详情页,
  // tuneBusy 不随 agent.id 复位会把新卡片的按钮卡死。cleanup 里 ++
  // (切 agent / 卸载都覆盖),handler 捕获世代、落地前比对。
  const tuneGenRef = useRef(0);

  useEffect(() => {
    let dead = false;
    setTune(null);
    setTuneUnavailable(false);
    if (isTerminalOnlyAgent(agent.id)) return;
    agentsTuneGet(agent.id)
      .then((s) => {
        if (!dead) setTune(s);
      })
      .catch(() => {
        // 未知 / 不支持 tune 的 agent 走 Err —— 静默降级(与
        // supported=false 不提示同口径),整段不渲染。
        if (!dead) setTuneUnavailable(true);
      });
    return () => {
      dead = true;
      // 作废旧 agent 的在途 apply/revert 并复位 busy(见 tuneGenRef)。
      tuneGenRef.current += 1;
      setTuneBusy(null);
    };
  }, [agent.id]);

  // 内置推荐整体应用。返回 false = 失败(壳层已 toast;面板据此在卡上
  // 留痕 —— 统一清单的「应用所选」两路各自反馈,互不吞错)。
  const applyTune = async (): Promise<boolean> => {
    const gen = tuneGenRef.current;
    setTuneBusy("apply");
    try {
      const next = await agentsTuneApply(agent.id);
      if (gen === tuneGenRef.current) setTune(next);
      return true;
    } catch (e) {
      if (gen === tuneGenRef.current) {
        toast.error(`${tRef.current("agents.tune.applyFailed")}: ${String(e)}`);
      }
      return false;
    } finally {
      if (gen === tuneGenRef.current) setTuneBusy(null);
    }
  };

  const revertTune = async () => {
    const ok = await askConfirm({ message: tRef.current("agents.tune.revertConfirm") });
    if (!ok) return;
    const gen = tuneGenRef.current;
    setTuneBusy("revert");
    try {
      const next = await agentsTuneUnapply(agent.id);
      if (gen === tuneGenRef.current) setTune(next);
    } catch (e) {
      if (gen === tuneGenRef.current) {
        toast.error(`${tRef.current("agents.tune.revertFailed")}: ${String(e)}`);
      }
    } finally {
      if (gen === tuneGenRef.current) setTuneBusy(null);
    }
  };

  useEffect(() => {
    let dead = false;
    if (isTerminalOnlyAgent(agent.id)) return;
    agentsModelConfigGet(agent.id)
      .then((s) => {
        if (!dead) setStatus(s);
      })
      .catch((e) => {
        // Ok(supported=false) 表示该 agent 不支持模型配置,
        // 不提示;只有真正读配置失败(如 settings.json 损坏)才提示。
        // 2026-10-06:此前误用 providers.loadFailed(「读取供应商失败」),
        // 读的是 agent 配置文件状态,不是供应商列表。
        if (!dead)
          toast.error(
            `${tRef.current("agents.configLoadFailed")}: ${localizeAgentError(String(e), tRef.current)}`,
          );
      });
    return () => {
      dead = true;
    };
    // statusRevision 进 deps:绑定一次后强制重读全部卡片(绑定编排里的同步
    // 可能改了别的 agent 的配置文件),而不是只在 mount / 换 agent 时读一次。
    // tRef 那条约束(上面)仍然保留。
  }, [agent.id, statusRevision]);

  const [enableObservation, setEnableObservation] = useState(false);
  useEffect(() => setEnableObservation(false), [agent.id]);
  const recommended = agent.install_methods.find((m) => m.recommended);
  const updateError = agent.codex_update_error ? localizeAgentError(agent.codex_update_error, t) : null;
  const terminalOnly = isTerminalOnlyAgent(agent.id);
  const runningText =
    st?.action === "update"
      ? t("agents.updating")
      : st?.action === "uninstall"
        ? t("agents.uninstalling")
        : t("agents.installing");

  return (
    <SettingsDetailPage title={agent.display_name} onBack={onBack}>
      <section className="settings-section agent-detail-summary" data-testid="agent-detail-summary">
      {/* 版本 chip + 运行中徽标:2026-10-13 下钻化自原卡片头迁入详情页
          标题下一行(testid 原值,既有断言不动)。 */}
      <div className="agent-detail-badges">
        {agent.installed ? (
          <span className="agent-chip" data-testid={`agent-version-${agent.id}`}>
            {agent.version ? `v${agent.version}` : t("agents.versionUnknown")}
          </span>
        ) : (
          <span className="agent-chip agent-chip--muted">{t("agents.notInstalled")}</span>
        )}
        {runningInstances.length > 0 && (
          <span
            className="agent-chip"
            data-testid={`agent-running-badge-${agent.id}`}
            title={runningInstances.map((r) => r.instanceId).join(", ")}
          >
            {t("agents.running")}
          </span>
        )}
      </div>
      {agent.id === "codex" && agent.installed && agent.launch_readiness === "ready" && agent.bin_path && (
        <p className="hint agent-install-location" data-testid="agent-install-location-codex">
          {t("agents.codexLaunchPath", {
            source: t(`agents.codexInstallSource.${agent.codex_install_source ?? "system"}`),
          })}{" "}<code>{agent.bin_path}</code>
        </p>
      )}
      {updateError && <p className="hint">{updateError}</p>}
      {terminalOnly && <p className="hint">{t("agents.nativeTerminalHint")}</p>}
      {agent.installed ? (
        <div className="agent-card-actions">
          {agent.launch_readiness === "ready" ? <button type="button" className="primary-btn" data-testid={`agent-launch-${agent.id}`} onClick={onLaunch}>
            {t("agents.launch.start")}
          </button> : <button type="button" className="ghost-btn" data-testid={`agent-open-terminal-${agent.id}`} onClick={onOpenTerminal}>
            {t("agents.launch.manual")}
          </button>}
        </div>
      ) : <>
        {!terminalOnly && <label className="hint"><input type="checkbox" checked={enableObservation} disabled={taskBusy} onChange={(event) => setEnableObservation(event.target.checked)} /> {t("agents.observation.installOption")}</label>}
        <div className="agent-card-actions">
          {st?.running ? (
          <span className="hint" data-testid={`agent-installing-${agent.id}`}>
            {t("agents.installing")}
          </span>
        ) : recommended ? (
          <>
            <button
              className="primary-btn"
              data-testid={`agent-install-${agent.id}`}
              disabled={taskBusy}
              title={taskBusy ? t("agents.errors.taskBusy") : undefined}
              onClick={() => onInstall(agent.id, enableObservation)}
            >
              {t(recommended.kind === "release" ? "agents.installOfficialCodex" : "agents.install")}
            </button>
            {recommended.kind !== "release" && <button
              className="ghost-btn"
              data-testid={`agent-install-terminal-${agent.id}`}
              onClick={() => onInstallTerminal(agent)}
            >
              {t("agents.installInTerminal")}
            </button>}
          </>
        ) : terminalOnly && agent.homepage ? (
          <button type="button" className="ghost-btn" onClick={() => void openExternalUrl(agent.homepage!)}>
            {t("agents.officialInstallGuide")}
          </button>
        ) : (
          <span className="hint">{t("agents.noInstallMethod")}</span>
        )}
        </div>
        {enableObservation && <p className="hint">{t("agents.observation.afterTerminalInstall")}</p>}
      </>}
      {/* 2026-09-12:nvm 多版本分叉 —— 探测到了(搜索路径含全部 nvm 版本
          bin)但新终端 / 新 tab 的 PATH 找不到。只提示 + 显式修复按钮,
          **不自动**装第二份副本(那是用户点按钮的选择)。 */}
      {agent.installed && (agent.launch_readiness ?? (agent.runtime_visible === false ? "not_on_runtime_path" : "unknown")) !== "ready" && (
        <div
          className="agent-runtime-warning"
          data-testid={`agent-runtime-warning-${agent.id}`}
        >
          <span className="hint">
            {t((agent.launch_readiness ?? (agent.runtime_visible === false ? "not_on_runtime_path" : "unknown")) === "not_on_runtime_path"
              ? "common:launch.not_on_runtime_path" : "common:launch.unknown")}
          </span>
          {agent.repair_available ? (
            <button
              className="ghost-btn"
              data-testid={`agent-install-runtime-${agent.id}`}
              disabled={st?.running || taskBusy}
              onClick={() => onInstallRuntime(agent.id)}
            >
              {t("agents.installRuntime")}
            </button>
          ) : (agent.launch_readiness === "not_on_runtime_path" || agent.runtime_visible === false) && (
            <span className="hint" data-testid={`agent-install-runtime-unavailable-${agent.id}`}>
              {t("agents.installRuntimeUnavailable")}
            </span>
          )}
        </div>
      )}
      {/* 安装/更新状态行:进行中显示最后一条日志;结束显示成败;
          失败时附带子进程输出尾部(2026-08-21,诊断用)+ 更新失败给终端兜底。
          文本单独包 span 独占 ellipsis 裁剪,✕ 按钮 flex-shrink:0 恒可见
          (round-1 复审:放在 nowrap 文本流里会被长错误文本裁掉)。 */}
      {st && (
        <div
          className={`agent-install-status${st.success === false ? " agent-install-status--error" : ""}`}
          data-testid={`agent-install-status-${agent.id}`}
        >
          <span className="agent-install-status-text">
            {st.running
              ? st.line || runningText
              : st.success
                ? t(`agents.${st.action}Done`)
                : `${t(`agents.${st.action}FailedShort`)}${st.error ? `: ${localizeAgentError(st.error, t)}` : ""}`}
          </span>
          {/* 2026-10-07 review P2:失败块可 dismiss(清 installState 条目);
              round-1 复审:成功态在面板重开时清理(见 SettingsAgents 的 mount
              effect),不需要常驻 ✕ */}
          {!st.running && st.success === false && (
            <button
              className="icon-btn agent-install-dismiss"
              data-testid={`agent-install-dismiss-${agent.id}`}
              title={t("close")}
              onClick={() => onDismissTask(agent.id)}
            >
              ✕
            </button>
          )}
        </div>
      )}
      </section>
      {!terminalOnly && <section className="settings-section agent-detail-model-access" data-testid="agent-detail-model-access">
      <h3>{t("agents.launch.access")}</h3>
      <p className="hint">{t("agents.launch.accessHint")}</p>
      <AgentGatewayCard
        agentId={agent.id}
        status={status}
        onStatusChange={setStatus}
        onGoModels={onGoModels}
        onLibraryChanged={onLibraryChanged}
      />
      </section>}
      {!terminalOnly && <AgentObservationPanel key={agent.id} agentId={agent.id} />}
      <details className="agent-detail-disclosure" data-testid="agent-detail-advanced">
        <summary>{t("agents.launch.advanced")}</summary>
        {agent.installed && (
          <div className="agent-card-actions">
          <>
            {!st?.running && (
              <button
                data-testid={`agent-update-${agent.id}`}
                disabled={taskBusy || !agent.can_update}
                title={
                  taskBusy
                    ? t("agents.errors.taskBusy")
                    : !agent.can_update
                      ? updateError ?? t("agents.errors.noMethod.update")
                      : undefined
                }
                onClick={() => onUpdate(agent.id)}
              >
                {t("agents.update")}
              </button>
            )}
            {!st?.running && agent.can_uninstall && (
              <button
                className="ghost-btn"
                data-testid={`agent-uninstall-${agent.id}`}
                disabled={taskBusy}
                title={taskBusy ? t("agents.errors.taskBusy") : undefined}
                onClick={() => onUninstall(agent.id)}
              >
                {t("agents.uninstall")}
              </button>
            )}
          </>

          </div>
        )}
      {/* 更新/卸载失败的终端兜底:放在状态行外,避免被 nowrap/ellipsis 行裁剪。
          2026-10-07 review P2:卸载失败此前没有兜底按钮(安装/更新都有)。 */}
      {!st?.running &&
        st?.success === false &&
        st.attempts?.at(-1)?.method !== "release" &&
        (st.action === "update" || st.action === "uninstall") &&
        st.command && (
          <button
            className="ghost-btn"
            data-testid={`agent-${st.action}-terminal-${agent.id}`}
            onClick={() => onUpdateTerminal(agent.id)}
          >
            {st.action === "update" ? t("agents.updateInTerminal") : t("agents.uninstallInTerminal")}
          </button>
        )}
      {/* 2026-09-17 方式降级链:多种方式全失败时列出每次尝试与各自原因
          (综合原因);单次尝试不重复渲染(状态行已带该次 error)。
          2026-10-07 review P2:每次尝试附带自己的输出尾部(最后
          ATTEMPT_TAIL_LINES 行,缩进在尝试行下)—— 只看综合 error 看不出
          npm / brew / script 各自死在哪。 */}
      {!st?.running && st?.success === false && st.attempts && st.attempts.length > 1 && (
        <pre className="agent-install-log" data-testid={`agent-install-attempts-${agent.id}`}>
          {t("agents.attemptsFailed") +
            "\n" +
            st.attempts
              .map((a) => {
                const head = `· ${a.method}(${a.command})→ ${a.error ?? "unknown"}`;
                const tail = a.output_tail.slice(-ATTEMPT_TAIL_LINES);
                return tail.length > 0
                  ? `${head}\n${tail.map((l) => `    ${l}`).join("\n")}`
                  : head;
              })
              .join("\n")}
        </pre>
      )}
      {/* 2026-09-18(E14):安装日志默认折叠(单行已由 Rust 截到 500 字符,
          这里再限制渲染总量为最后 N 行,避免失败长日志把面板撑爆);
          summary 显示行数。testid 留在内层 <pre> 上 —— jsdom 里折叠的
          <details> 子树仍在 DOM 中,既有断言照常可读。 */}
      {!st?.running && st?.success === false && st.outputTail && st.outputTail.length > 0 && (
        <details
          className="agent-install-log-details"
          data-testid={`agent-install-log-details-${agent.id}`}
        >
          <summary data-testid={`agent-install-log-summary-${agent.id}`}>
            {t("agents.installLogSummary", { count: st.outputTail.length })}
          </summary>
          <pre className="agent-install-log" data-testid={`agent-install-log-${agent.id}`}>
            {(st.outputTail.length > INSTALL_LOG_MAX_LINES
              ? `${t("agents.installLogTruncated", { shown: INSTALL_LOG_MAX_LINES })}\n`
              : "") + st.outputTail.slice(-INSTALL_LOG_MAX_LINES).join("\n")}
          </pre>
        </details>
      )}
      <h3>{t("agents.sectionCommands")}</h3>
      {/* 2026-09-13 改名覆盖层:识别名展示 + 自定义命令名编辑。
          builtin 名始终有效,这里只登记额外识别名;保存写
          agent-overrides.json,下次 detect/launch 自然生效。 */}
      <div className="agent-commands" data-testid={`agent-commands-${agent.id}`}>
        {commandsOpen ? (
          <div className="agent-commands-edit" ref={commandsEditorRef} data-local-escape>
            <input
              value={commandsDraft}
              onChange={(e) => setCommandsDraft(e.target.value)}
              // 2026-10-07 review P2:Enter 保存 / Esc 取消(与 TabStrip 重命名
              // 等行内编辑同惯例);busy 时按键不生效(按钮同样禁用)。
              onKeyDown={(e) => {
                if (commandsBusy || e.nativeEvent.isComposing || e.nativeEvent.keyCode === 229) return;
                // IME 组合中的 Enter 是选字,不是提交(与 imeState 同口径)。
                if (e.key === "Enter") void saveCommands();
                else if (e.key === "Escape") {
                  e.preventDefault();
                  e.stopPropagation();
                  cancelCommands();
                }
              }}
              placeholder={t("agents.commands.placeholder")}
              disabled={commandsBusy}
              data-testid={`agent-commands-input-${agent.id}`}
            />
            <button
              disabled={commandsBusy}
              onClick={() => void saveCommands()}
              data-testid={`agent-commands-save-${agent.id}`}
            >
              {t("agents.commands.save")}
            </button>
            <button
              className="ghost-btn"
              disabled={commandsBusy}
              onClick={cancelCommands}
              data-testid={`agent-commands-cancel-${agent.id}`}
            >
              {t("agents.commands.cancel")}
            </button>
          </div>
        ) : (
          <div className="agent-commands-row">
            <span className="hint" data-testid={`agent-commands-recognized-${agent.id}`}>
              {t("agents.commands.recognized", {
                // 2026-10-07 review P2:连接符随语言(zh「、」/ en「, 」),
                // 不再用「 + 」(读起来像组合键)。
                names: recognizedNames.join(t("agents.commands.namesSeparator")),
              })}
            </span>
            <button
              ref={commandsTriggerRef}
              className="ghost-btn"
              onClick={openCommandsEditor}
              data-testid={`agent-commands-edit-${agent.id}`}
            >
              {t("agents.commands.edit")}
            </button>
          </div>
        )}
        {commandsOpen && (
          <span className="hint">{t("agents.commands.hint")}</span>
        )}
      </div>
      {/* 配置优化(2026-10-21 通用 Agent 配置优化;2026-10-22 合并「优化
          配置」tune 卡 + 统一清单化):一个「优化配置」按钮发起 host 回合
          (LLM 读现状 → 提交带出处提案),进展与结果都在卡内 —— AI 建议
          与内置推荐(tune)合并成一张可勾选清单,底部一个「应用所选」
          统一下发(AI 项走一次性授权 + 写入 + 读回校验;内置项走 tune
          整体 apply;两路各自反馈,一路失败另一路照常应用)。本卡片自身
          不写盘(分析路径);tune 的 inspect / apply / unapply 全在 Rust
          (agents::tune),前端只渲染状态 + 发命令;不支持 tune 的 agent
          (get reject)内置组不渲染,静默降级。
          tune 用真值守卫:测试 mock 对未覆盖命令回 undefined 时不渲染。 */}
      {!terminalOnly && <>
      <h3>{t("agents.configOptimize.sectionTitle")}</h3>
      <div className="agent-tune" data-testid={`agent-config-optimize-${agent.id}`}>
        <span className="hint">{t("agents.configOptimize.sectionDesc")}</span>
        <div className="agent-tune-actions">
          <button
            disabled={optimizeBusy || inlinePhase?.phase === "analyzing"}
            onClick={() => void analyzeConfig()}
            data-testid={`agent-config-optimize-analyze-${agent.id}`}
          >
            {optimizeBusy || inlinePhase?.phase === "analyzing"
              ? t("agents.configOptimize.analyzing")
              : t("agents.configOptimize.analyze")}
          </button>
        </div>
        {/* 2026-10-22 inline 流程区:设置页入口的分析进展与统一清单在本卡
            内呈现(回合消息不进 Chat 消息流);聊天入口的提案不在这里
            显示(origin 缺省),两个入口互不串扰。 */}
        {inlinePhase?.phase === "analyzing" && (
          <div
            className="hint agent-config-optimize-inline-hint"
            data-testid={`agent-config-optimize-analyzing-${agent.id}`}
          >
            {t("agents.configOptimize.analyzingHint")}
          </div>
        )}
        {inlinePhase?.phase === "no_suggestions" && (
          <div
            className="hint agent-config-optimize-inline-hint"
            data-testid={`agent-config-optimize-no-suggestions-${agent.id}`}
          >
            {t("agents.configOptimize.noSuggestions")}
          </div>
        )}
        {inlinePhase?.phase === "failed" && (
          <div
            className="hint agent-config-optimize-inline-hint"
            data-testid={`agent-config-optimize-failed-${agent.id}`}
          >
            {t("agents.configOptimize.analyzeFailed")}
          </div>
        )}
        {(inlineProposalMsg || (tune && !tuneUnavailable)) && (
          <div
            className="agent-config-optimize-inline-card"
            data-testid={`agent-config-optimize-card-${agent.id}`}
          >
            <ConfigOptimizePanel
              // 2026-10-22 review F4-1:面板实例必须随 agent 换掉 ——
              // AgentDetail 是「同实例换 prop」渲染(无 key),面板的组件态
              // (内置推荐勾选 / 两路失败留痕 / busy)会跨 agent 泄漏。
              // key 换 agent 即整棵重挂,字段再多也不会漏。
              key={agent.id}
              agentId={agent.id}
              proposalMsg={inlineProposalMsg}
              tune={tune && !tuneUnavailable ? tune : null}
              tuneBusy={tuneBusy}
              onApplyTune={applyTune}
              onSyncModels={async () => {
                try { await modelLibrarySync(agent.id); }
                finally { onLibraryChanged(); }
              }}
              onRevertTune={revertTune}
            />
          </div>
        )}
      </div>
      </>}
      </details>
    </SettingsDetailPage>
  );
}

export function SettingsAgents({
  initialAgentId,
  onGoModels,
  onCloseModal,
}: {
  initialAgentId?: string;
  /** 空列表引导的出口:切到「模型」tab(由 Settings 传入
   *  `() => void switchTab("models")`)。 */
  onGoModels: (target?: { providerId: string; modelId?: string }, agentId?: string) => void;
  /** 终端兜底(在终端安装/更新/卸载)后关掉整个设置弹窗,让用户能看到
   *  新开的终端 tab(原独立面板的 onClose 语义)。 */
  onCloseModal: () => void;
}) {
  const { t } = useTranslation("settings");
  const navigation = useOptionalAppNavigation();
  // 与 AgentGatewayCard 同理由:测试环境 mock 的 t 每次 render 都是新引用,
  // 进 effect deps 会导致订阅反复重挂;ref 取最新。
  const tRef = useRef(t);
  tRef.current = t;
  const { createTab } = useTerminalTabs();
  // 初始值用缓存:重开 tab 即时出卡片,refresh 到达后再更新(见 lib/agentsCache.ts)。
  const [agents, setAgents] = useState<AgentInfo[] | null>(getCachedAgents());
  const [error, setError] = useState<string | null>(null);
  // 安装/更新/卸载任务状态:模块级常驻 store(组件随 tab 切换 unmount 不丢,
  // 见文件头注释与 lib/agentTaskState.ts)。
  useSyncExternalStore(subscribeAgentTasks, agentTasksVersion);
  const installState = agentTasksSnapshot();
  // done 事件到达后自动 refresh;用 ref 防重复(Rust 恰好一次,防御性)
  const refreshingRef = useRef(false);
  // 2026-09-10 agent 配置归属收敛 §3.3 决策 D3:绑定一次「使用」走的是整条
  // mutate_library 编排,其中的 sync 会遍历全部受支持 agent —— 可能顺带改写、
  // 甚至 un-apply **另一个** agent 的配置。计数自增,经 props 进 AgentDetail /
  // AgentRow 的 effect deps,强制重读 status(下钻形态:打开的详情页立即重读,
  // 列表行回列表重挂时随之重读)。不用全局事件是因为变化只由本面板触发。
  const [statusRevision, setStatusRevision] = useState(0);
  const bumpStatusRevision = useCallback(() => setStatusRevision((n) => n + 1), []);

  // 命令名草稿受离开检查保护；常驻安装任务不随详情卸载中断。
  const [selected, setSelected] = useState<string | null>(initialAgentId ?? null);
  const [missingTarget, setMissingTarget] = useState(false);
  const previousTarget = useRef(initialAgentId);
  const confirmLeave = navigation?.confirmLeave;
  useEffect(() => {
    if (previousTarget.current === initialAgentId) return;
    previousTarget.current = initialAgentId;
    let cancelled = false;
    void (confirmLeave?.() ?? Promise.resolve(true)).then((allowed) => {
      if (allowed && !cancelled) setSelected(initialAgentId ?? null);
    });
    return () => { cancelled = true; };
  }, [initialAgentId, confirmLeave]);

  // 列表刷新后选中项消失(卸载后被摘掉等):effect 兜底清态回列表,
  // 不渲染死详情(渲染期 setState 是反模式,渲染分支只写 return null)。
  useEffect(() => {
    if (selected !== null && agents !== null && !agents.some((a) => a.id === selected)) {
      setMissingTarget(true);
      setSelected(null);
    }
  }, [selected, agents]);

  const refresh = useCallback(async (): Promise<AgentInfo[] | null> => {
    try {
      const r = await refreshAgentsCache();
      // 形状异常(不该发生;防御)与旧缓存保持语义一致 —— 报错且不覆盖。
      if (!r) throw new Error("agents_list: empty response");
      setAgents(r.agents);
      r.warnings.forEach((w) =>
        void appendAppLog("agents", "warn", { warning: w }).catch(() => {}),
      );
      setError(null);
      // 2026-09-13 改名覆盖层:把新列表返回给调用方 —— 命令名保存后
      // 卡片要对比 installed 翻转(detect 不到新名)给警告 toast。
      return r.agents;
    } catch (e) {
      setError(String(e));
      return null;
    }
  }, []);

  // mount(tab 切进来)= 旧面板的「打开」:常驻 listener 幂等确保 +
  // 成功块清理 + 拉列表。
  useEffect(() => {
    void ensureAgentTaskListener().catch(() => {});
    // 2026-10-07 round-1/round-2 语义保留:打开时把已完成的成功条目置
    // hidden(渲染侧隐藏);失败块保留(可 dismiss,且带诊断信息)。隐藏而非
    // 删除 —— 条目留着当 tombstone,否则 Done 后迟到的 Log(孙进程占管道
    // 排空窗口)会因 prev === undefined 绕过终态守卫,重建幻影 running 条目
    // 永久卡死。2026-10-12 起清理由 agentTaskState 常驻 store 执行,组件
    // unmount/remount 不影响。
    hideSucceededAgentTasks();
    void refresh();
  }, [refresh]);

  // Done 的组件侧副作用(2026-10-12):toast 只在 tab 可见时发(组件 mounted
  // ⇔ tab 可见,等价旧 openRef 门控;不可见期间由全局 agentInstallNotices
  // 兜底);refresh 同样只在可见时做(不可见时下一次 mount 会全量拉)。
  useEffect(() => {
    return onAgentTaskDone((evt, action) => {
      const key = evt.success
        ? `agents.${action}Success`
        : `agents.${action}Failed`;
      // 2026-10-06(P1-3):toast 用显示名(Done 携带),不再是裸 agent_id。
      const name = evt.display_name ?? evt.agent_id;
      if (evt.success) {
        toast.info(tRef.current(key, { agent: name }));
        // W3.4(2026-08-28):装完 detect 不到(npm prefix 不在 PATH)
        // → 追加警告 toast(不是错误:安装本身成功了)。warning 为
        // 空串 = prefix 也没查到,给通用文案。
        if (evt.warning !== null && evt.warning !== undefined) {
          toast.warning(
            evt.warning
              ? tRef.current("agents.installNotOnPath", {
                  agent: name,
                  prefix: evt.warning,
                })
              : tRef.current("agents.installNotDetected", { agent: name }),
          );
        }
      } else {
        toast.error(tRef.current(key, { agent: name }));
      }
      if (!refreshingRef.current) {
        refreshingRef.current = true;
        void refresh().finally(() => {
          refreshingRef.current = false;
        });
      }
    });
  }, [refresh]);

  /** 后台安装(npm 优先选择在 Rust 侧完成)。 */
  const installBackground = useCallback(
    async (agentId: string, enableObservation = false) => {
      const ticket = startAgentTask(agentId, "install");
      if (!ticket) return;
      try {
        await ensureAgentTaskListener();
        const started = await agentsInstall(agentId, enableObservation);
        if (started) setAgentTaskCommand(agentId, ticket, started.command, started.operation_id);
      } catch (e) {
        failAgentTask(agentId, ticket, String(e));
        toast.error(`${t("agents.installFailed", { agent: displayNameOf(agentId) })}: ${localizeAgentError(String(e), t)}`);
      }
    },
    [t],
  );

  /** 一键修复(2026-09-12 nvm 多版本分叉):把副本装进**当前运行时环境**
   *  (runtime PATH 上的 npm),修理由「探测到副本但新终端找不到」触发的
   *  提示。与普通安装共用 agents-install 事件流与失败 toast 口径,面板
   *  action 也记 "install"(状态行文案同源)。 */
  const installRuntimeBackground = useCallback(
    async (agentId: string) => {
      const ticket = startAgentTask(agentId, "install");
      if (!ticket) return;
      try {
        await ensureAgentTaskListener();
        const started = await agentsInstallRuntime(agentId);
        setAgentTaskCommand(agentId, ticket, started.command, started.operation_id);
      } catch (e) {
        failAgentTask(agentId, ticket, String(e));
        toast.error(`${t("agents.installFailed", { agent: displayNameOf(agentId) })}: ${localizeAgentError(String(e), t)}`);
      }
    },
    [t],
  );

  /** 后台更新(方式选择与安装同源,npm > brew > script 在 Rust 侧完成)。
   *  2026-08-21:存下 Rust 实际执行的命令,失败时给「在终端更新」兜底。 */
  const updateBackground = useCallback(
    async (agentId: string) => {
      const ticket = startAgentTask(agentId, "update");
      if (!ticket) return;
      try {
        await ensureAgentTaskListener();
        const started = await agentsUpdate(agentId);
        setAgentTaskCommand(agentId, ticket, started.command, started.operation_id);
      } catch (e) {
        failAgentTask(agentId, ticket, String(e));
        toast.error(`${t("agents.updateFailed", { agent: displayNameOf(agentId) })}: ${localizeAgentError(String(e), t)}`);
      }
    },
    [t],
  );

  /** 后台卸载(2026-08-27):删除不可逆感强于安装,先弹确认对话框;
   *  Rust 侧只接受 npm/brew 归属校验通过的安装,script 装的会被拒绝。 */
  const uninstallBackground = useCallback(
    async (agentId: string) => {
      const ok = await askConfirm({
        title: t("agents.uninstall"),
        message: t("agents.uninstallConfirm", { agent: displayNameOf(agentId) }),
      });
      if (!ok) return;
      const ticket = startAgentTask(agentId, "uninstall");
      if (!ticket) return;
      try {
        await ensureAgentTaskListener();
        const started = await agentsUninstall(agentId);
        // 与 updateBackground 对称:存下 Rust 实际执行的命令(2026-10-07
        // review P2 起卸载失败也渲染终端兜底按钮)。
        setAgentTaskCommand(agentId, ticket, started.command, started.operation_id);
      } catch (e) {
        failAgentTask(agentId, ticket, String(e));
        toast.error(`${t("agents.uninstallFailed", { agent: displayNameOf(agentId) })}: ${localizeAgentError(String(e), t)}`);
      }
    },
    [t],
  );

  /** 更新/卸载失败的终端兜底:用 Rust 实际跑的那条命令开 tab,用户能看到
   *  完整输出(2026-10-07 review P2 起覆盖卸载;函数名保留 updateInTerminal
   *  只是因为首个用例是更新)。 */
  const updateInTerminal = useCallback(
    async (agentId: string) => {
      const st = installState[agentId];
      // 2026-10-07 review P2:方式降级链下 `command` 记的是**首个**尝试方式
      // (InstallStarted.command);npm 失败降级 brew/script 也失败时,终端兜底
      // 应重跑**最后一个**失败方式的命令(Done.attempts 末条),而不是那条已经
      // 失败过的首个方式。
      const command = st?.attempts?.at(-1)?.command ?? st?.command;
      if (!command) return;
      void appendAppLog("agents", "info", {
        action: `${st?.action ?? "update"}-terminal`,
        agent: agentId,
        command,
      }).catch(() => {});
      await createTab({ initialCommand: command });
      onCloseModal();
    },
    [createTab, onCloseModal, installState],
  );

  /** Fallback:在终端 tab 里执行安装命令。与后台安装同序:
   *  优先 recommended(Rust 侧 npm > brew > script),否则第一个可用。 */
  const installInTerminal = useCallback(
    async (agent: AgentInfo) => {
      const m =
        agent.install_methods.find((x) => x.recommended) ??
        agent.install_methods.find((x) => x.available);
      if (!m || m.kind === "release") return;
      void appendAppLog("agents", "info", {
        action: "install-terminal",
        agent: agent.id,
        command: m.command,
      }).catch(() => {});
      await createTab({ initialCommand: m.command });
      onCloseModal();
    },
    [createTab, onCloseModal],
  );

  const launchSelected = async (id: string, manual: boolean) => {
    if (!navigation || !await navigation.navigate({ kind: "workspace" })) return;
    if (manual) {
      await createTab();
      return;
    }
    const result = await launchInNewTab(id, createTab);
    if (result.state === "unavailable") toast.warning(t(`common:launch.${result.reason}`));
  };

  if (selected === null) {
    return (
      <div className="settings-agents" data-testid="settings-agents">
        {missingTarget && <p className="hint" role="status">{t("navigation.targetUnavailable")}</p>}
        <div className="form-row">
          <div className="settings-inline-actions">
            <button
              type="button"
              className="ghost-btn"
              onClick={() => void refresh()}
              data-testid="agents-refresh"
            >
              {t("agents.refresh")}
            </button>
          </div>
        </div>
        <p className="hint">{t("agents.hint")}</p>
        {/* 首开且无缓存时的加载提示(2026-08-21:此前 agents=null 直接空白) */}
        {agents === null && !error && (
          <p className="hint" data-testid="agents-loading">
            {t("agents.loading")}
          </p>
        )}
        {error && (
          <p className="hint">
            {t("agents.loadFailed")}: {error}
          </p>
        )}
        <div className="settings-item-list">
          {agents?.map((a) => (
            <AgentRow
              key={a.id}
              agent={a}
              // round-2:hidden 条目(成功重开隐藏 / 失败 dismiss)渲染侧
              // 摘出,但 installState 里保留 tombstone 护住迟到 Log 守卫。
              st={installState[a.id] && !installState[a.id]!.hidden ? installState[a.id] : undefined}
              statusRevision={statusRevision}
              onOpen={(id) => { setMissingTarget(false); setSelected(id); }}
            />
          ))}
        </div>
      </div>
    );
  }
  const agent = agents?.find((a) => a.id === selected);
  // 选中项已消失:渲染分支不动态清态,上方 effect 下一拍清(回列表)。
  if (!agent) return <p className="hint" data-testid="agents-loading">{t("agents.loading")}</p>;
  return (
    <AgentDetail
      key={agent.id}
      agent={agent}
      // 与列表行同一过滤口径:hidden 条目(成功重开隐藏 / 失败 dismiss)
      // 不渲染,installState 里保留 tombstone 护住迟到 Log 守卫。
      st={installState[agent.id] && !installState[agent.id]!.hidden ? installState[agent.id] : undefined}
      // 2026-10-06 单任务闸前端防点:Rust 侧同一时间只允许一个
      // 安装/更新/卸载任务(agents_task_busy),此前其它卡片的按钮
      // 不防点,点了必吃一条错误。任务在跑时禁用其它卡片的后台
      // 操作(终端安装不经过 Rust 闸,保持可用)。
      taskBusy={Object.values(installState).some((s) => s.running)}
      statusRevision={statusRevision}
      onLibraryChanged={bumpStatusRevision}
      onGoModels={(target) => onGoModels(target, agent.id)}
      onRefresh={refresh}
      onInstall={(id, observe) => void installBackground(id, observe)}
      onInstallTerminal={(a) => void installInTerminal(a)}
      onInstallRuntime={(id) => void installRuntimeBackground(id)}
      onUpdate={(id) => void updateBackground(id)}
      onUpdateTerminal={(id) => void updateInTerminal(id)}
      onUninstall={(id) => void uninstallBackground(id)}
      onDismissTask={dismissAgentTask}
      onLaunch={() => void launchSelected(agent.id, false)}
      onOpenTerminal={() => void launchSelected(agent.id, true)}
      onBack={() => {
        if (!navigation) { setSelected(null); return; }
        void navigation.confirmLeave().then((allowed) => { if (allowed) setSelected(null); });
      }}
    />
  );
}
