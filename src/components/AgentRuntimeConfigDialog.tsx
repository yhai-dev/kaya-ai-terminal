// 运行中 Agent 实例级运行时配置弹窗(2026-10-29 Task 5,spec
// docs/superpowers/specs/2026-10-29-agent-runtime-config-design.md §3/§4;
// 2026-10-30 Task 5 fix round 1:实例身份闸 + 保存前新鲜目录复核)。
//
// 形态:原生 `<dialog>` + `showModal()` —— 顶层弹层、原生 Escape、原生
// 焦点管理都由浏览器负责。可访问名走 `aria-labelledby`(指向标题 <h2>),
// **不**加 `role="dialog"` / `aria-modal` / 手写焦点陷阱:原生 dialog 已
// 是模态语义,再叠一层只会与浏览器行为打架。
//
// 可选值全部来自**真实目录**,不另造模型清单:
// - 模型:`mergeGatewayCatalog`(库 × 网关快照)里 credential_ready 且能
//   服务本 agent 的行,取值是网关别名 `kaya/<slug>`;
// - 思考档位:本 agent 的原生闭集 ∩ 选中模型的有效档位;
// - Permission:本 agent 的原生闭集。
//
// 三种「不可用」各有各的处置(spec §4.1/§4.2 + 生产限制):
// - 未接入网关 → 模型字段禁用并说明「先在设置中接入模型网关」,**其余
//   字段照常可编辑**;
// - 生产上拿不到生效证据(Rust `production_verified_fields`)→ 该字段禁用
//   并说明,不给「点了必然失败」的假可编辑控件;
// - 选中的模型不支持思考 → 思考字段禁用并说明。
//
// **实例身份**(fix round 1):「同一种 agent 的两个实例」在 agentId 上
// 分辨不出来 —— Kimi A 退出、Kimi B 在同一个 pane 顶上时 agentId 不变。
// 两道防线:
// - 前端:打开弹窗时冻结实例 ID,变了即失效(快速反馈);
// - 后端:保存时把**真实实例代号**(进程 id + 启动时间合成)带下去,执行
//   前复核 —— 端到端的保护落在后端那道闸上(前端 instanceId 只是显示
//   口径,watcher 漏掉退出事件时它未必变)。
//
// **保存前新鲜复核**(fix round 1):挂载时的目录快照会过期 —— 凭据被撤销、
// 绑定变了、协议切片没了,拿旧快照里的别名去提交 = 把配置写到一个已经
// 不可用的目标上。保存前重新读一遍目录 + 实例代号,任一项对不上就**不
// 提交**,弹窗保持打开并给出可见原因(不静默只存剩余字段)。
//
// 保存只调 Task 1 的待生效队列(不直接写 IPC);弹窗打开期间实例退出或
// 前台身份变化 → 表单进入不可提交的失效状态。

import { useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { useStore, findPaneById } from "../lib/store";
import {
  getRunningAgent,
  runningAgentsVersion,
  subscribeRunningAgents,
} from "../lib/runningAgents";
import {
  mergeGatewayCatalog,
  mergedRowReason,
  type MergedGatewayRow,
} from "../lib/modelStatus";
import {
  modelLibraryList,
  modelLibraryOverview,
  gatewayOpenAiSlices,
  wireOf,
  type BindingOverview,
  type ModelProvider,
} from "../lib/modelLibrary";
import { gatewayGetStatus, type GatewayStatus } from "../lib/gateway";
import { isLocalBaseUrl } from "../lib/localEndpoint";
import { agentRuntimeInstanceGet } from "../lib/tauri";
import {
  agentRuntimeConfigVersion,
  agentPermissionCopyKeys,
  cancelAgentRuntimeConfig,
  getAgentRuntimeConfigState,
  permissionValueKey,
  runtimeFieldOptions,
  runtimeFieldSupported,
  saveAgentRuntimeConfig,
  subscribeAgentRuntimeConfig,
  type RuntimeConfigChanges,
} from "../lib/agentRuntimeConfig";

/** 稳定的空 bindings(避免每次渲染新建对象击穿 useMemo 依赖)。 */
const NO_BINDINGS: Record<string, BindingOverview> = {};

/**
 * 高风险 Permission 模式(spec §4.3「高风险模式保留明确的风险说明」):
 * 「不再询问」一族 —— 放开后 Agent 可能不经确认直接改动文件。
 *
 * - `auto` / `never ask`:完全不再询问;
 * - `accept edits`(Claude Code 的「自动接受编辑」):**文件改动**不再
 *   逐次询问 —— 同样属于「不经确认直接改动文件」一族(2026-10-30 最终
 *   评审 minor)。
 *
 * **per-agent 例外**:Codex 的 `auto` 是 codex approval preset `auto`
 * (reviewer=user,真机行标签 `Ask for approval`)—— 工作区内的编辑与
 * 命令自动执行,**联网或访问工作区外仍需用户批准**。那句「可能不经询问
 * 直接执行改动」对它是**不准确的**,所以 Codex 的 `auto` 走自己的说明
 * (见 [`agentPermissionCopyKeys`]),不共用这句通用风险说明。
 */
const RISKY_PERMISSIONS = new Set(["auto", "never ask", "accept edits"]);

/** 字段不可用的原因(决定禁用 + 说明文案)。 */
type FieldBlock =
  | "loading" // 目录还没读到(不表态,免得「先接入网关」一闪而过)
  | "unsupported" // 生产上不支持该字段(或不属该 agent 的控制面)
  | "notManaged" // 未接入网关 → 模型字段
  | "noOptions" // 当前没有可选值
  | "modelNoThinking"; // 选中的模型不支持思考

/** 保存前复核失败的原因(弹窗保持打开 + 可见说明)。 */
type StaleReason =
  | "instanceChanged" // 实例已被同类型的另一个顶替
  | "notManaged" // 不再经网关托管(绑定变了)
  | "modelUnavailable" // 选中的模型已不可用(凭据撤销 / 切片丢失 / 网关关)
  | "thinkingInvalid" // 切模型后旧档位不再合法
  | "permissionInvalid" // Permission 枚举变了
  | "refreshFailed"; // 目录 / 代号读不出来

/** 目录快照(挂载时读一次,保存前再读一次 —— 两次走同一套读法)。 */
interface RuntimeCatalog {
  providers: ModelProvider[];
  bindings: Record<string, BindingOverview>;
  /** api_key 型供应商的 key 是否还在 keychain(OAuth 型不看这个)。 */
  keyPresent: Record<string, boolean>;
  gateway: GatewayStatus | null;
}

/** 按快照投影出的可选值。 */
interface RuntimeOptions {
  /** 该 agent 是否经网关托管(via_gateway = per-agent 网关开关)。 */
  gatewayManaged: boolean;
  /** 可选模型行(credential_ready + 启用 + 能服务本 agent)。 */
  modelRows: MergedGatewayRow[];
  /** 本次思考档位对应的精确模型；未选新模型时来自当前 binding。 */
  thinkingTarget: MergedGatewayRow | null;
  /** 当前实例的原生拒绝证据是否已用于覆盖目录档位。 */
  nativeEvidenceApplied: boolean;
  thinkingOptions: readonly string[];
  permissionOptions: readonly string[];
}

/** 当前 pane / 实例原生返回的能力证据；内部字段 camelCase。 */
export interface ObservedThinking {
  modelAlias: string;
  availableValues: readonly string[];
}

/** 读一份目录快照:模型库 + 绑定 + 网关快照(**一次**刷新,三样一起)。 */
async function loadRuntimeCatalog(): Promise<RuntimeCatalog> {
  const [overview, providers] = await Promise.all([
    modelLibraryOverview(),
    modelLibraryList(),
  ]);
  // 两个目录入口都可能为已授权外部访问按需拉起内部监听;状态必须在
  // 目录完成之后读,避免把恢复前的 stopped 快照和恢复后的目录拼在一起。
  const gateway = await gatewayGetStatus();
  return {
    providers: Array.isArray(providers) ? providers : [],
    bindings: overview?.bindings ?? NO_BINDINGS,
    keyPresent: overview?.key_present ?? {},
    gateway: gateway ?? null,
  };
}

/** 目录行的有效思考档位(库镜像;未知 = 空数组 → 不开放候选)。 */
function modelThinkingEfforts(
  row: MergedGatewayRow | null,
  providers: ModelProvider[],
): string[] {
  if (!row) return [];
  const provider = providers.find((p) => p.id === row.provider_id);
  const model = provider?.models.find((m) => m.id === row.model_id);
  const efforts =
    model?.effective_thinking_efforts ?? model?.thinking_efforts ?? [];
  return efforts.filter((v) => typeof v === "string" && v.trim() !== "");
}

/**
 * 该行的凭据是否还在。
 *
 * 网关快照的 `credential_ready` 是路由真相,但它只在库变更时被推送 ——
 * 用户在 Keychain 里直接删掉 key 时快照不会立刻更新。`key_present`
 * 是**读 keychain 得到的当下事实**,两条合起来才够。
 *
 * - OAuth 型只看网关快照(`key_present` 对 OAuth 恒为 false —— OAuth token
 *   不走 api_key 键位,拿它判会把所有 OAuth 供应商误杀);
 * - api_key 型要求 `key_present` **明确为 true**:`false` = key 没了,
 *   **缺失 = 未知** —— 未知不等于就绪(fix round 2:原来写成 `!== false`,
 *   把「没查到」当成了「有」,凭据状态不明的目标会被提交)。
 */
function rowCredentialReady(
  row: MergedGatewayRow,
  catalog: RuntimeCatalog,
  agentId: string,
): boolean {
  if (!row.credential_ready) return false;
  const provider = catalog.providers.find((p) => p.id === row.provider_id);
  if (provider?.auth_kind === "oauth") return true;
  const anthropic = provider?.anthropic?.enabled !== false && provider?.anthropic?.base_url?.trim()
    ? provider.anthropic.base_url : null;
  const openai = provider?.openai?.enabled !== false && provider?.openai?.base_url?.trim()
    ? provider.openai : null;
  const chat = provider?.chat?.enabled !== false && provider?.chat?.base_url?.trim()
    ? provider.chat.base_url : null;
  const wire = wireOf(openai);
  const chatUrl = openai && wire !== "responses" ? openai.base_url : chat;
  // codex(2026-11-21 Responses→Chat):免 key 复验必须采用**所选模型的实际
  // Responses 切片 URL** —— 行级 `responses_via_chat` 会把入站 Responses
  // 改向 Chat 切片(与 Rust `gateway_protocol_slice` 同口径);两种地址
  // 相反时不得从错误切片借免 key(实例配置复验测试锁这条)。
  const model = provider?.models.find((x) => x.id === row.model_id);
  // Task 3(review):快照代际复验 —— 所选 Codex 行没有有效 Responses
  // 切片,或快照的 `responses_to_chat` 标记与库选择不符(保存刚落库、
  // 快照仍旧的混合代际窗口)时拒绝;用同一镜像(gatewayOpenAiSlices)
  // 计算实际 URL,不把待更新路由当已生效。
  const slices = agentId === "codex" && provider && model
    ? gatewayOpenAiSlices(provider, model)
    : null;
  if (agentId === "codex") {
    if (!slices || slices.responsesBaseUrl === null) return false;
    if ((row.adapter === "responses_to_chat") !== slices.responsesViaChat) {
      return false;
    }
  }
  const codexUrl = slices?.responsesBaseUrl ?? null;
  const baseUrl = agentId === "claude-code" ? anthropic
    : agentId === "codex" ? codexUrl : chatUrl;
  if (baseUrl && isLocalBaseUrl(baseUrl)) return true;
  return catalog.keyPresent[row.provider_id] === true;
}

/**
 * 按目录快照投影可选值(挂载与保存前**同一套**算法 —— 两处口径不同就会
 * 「界面能选、保存时却被判非法」)。
 */
export function projectRuntimeOptions(
  catalog: RuntimeCatalog,
  agentId: string,
  selectedModel: string,
  observedThinking?: ObservedThinking,
): RuntimeOptions {
  const rows = mergeGatewayCatalog(
    {
      providers: catalog.providers,
      bindings: catalog.bindings,
      agentId,
    },
    catalog.gateway,
  );
  // 可选模型 = 启用 + 能服务本 agent + 凭据还在(`mergedRowReason` 的
  // 四因 + key_present 复核)。
  const modelRows = rows.filter(
    (r) =>
      !r.foreign &&
      mergedRowReason(r, agentId) === null &&
      rowCredentialReady(r, catalog, agentId),
  );
  const native = runtimeFieldOptions(agentId);
  const binding = catalog.bindings[agentId];
  const targetRow = selectedModel
    ? modelRows.find((row) => row.alias === selectedModel) ?? null
    : rows.find(
        (row) =>
          !row.foreign &&
          row.provider_id === binding?.provider_id &&
          row.model_id === binding.model_id,
      ) ?? null;
  const declared = modelThinkingEfforts(targetRow, catalog.providers);
  const base = native?.thinking ?? [];
  const observed =
    targetRow && observedThinking?.modelAlias === targetRow.alias
      ? observedThinking.availableValues
      : [];
  const nativeValues = Array.isArray(observed)
    ? observed
        .filter((value): value is string => typeof value === "string")
        .map((value) => value.trim().toLowerCase())
        .filter((value) => base.includes(value))
    : [];
  const nativeEvidenceApplied = targetRow?.thinking === true && nativeValues.length > 0;
  const effective = nativeEvidenceApplied ? nativeValues : declared;
  const thinkingOptions =
    !targetRow || !targetRow.thinking
      ? []
      : base.filter((value) => effective.includes(value));
  return {
    gatewayManaged: binding?.via_gateway === true,
    modelRows,
    thinkingTarget: targetRow,
    nativeEvidenceApplied,
    thinkingOptions,
    permissionOptions: native?.permission ?? [],
  };
}

export function AgentRuntimeConfigDialog({
  paneId,
  agentId,
  instanceId,
  onClose,
}: {
  paneId: string;
  agentId: string;
  /** 打开弹窗时冻结的实例 ID(同类型换实例 → 弹窗失效)。 */
  instanceId: string;
  /** 关闭弹窗(父组件负责把焦点还给入口按钮)。 */
  onClose: () => void;
}) {
  const { t, i18n } = useTranslation("chat");
  const dialogRef = useRef<HTMLDialogElement | null>(null);

  // ── 打开 / 关闭 ──
  //
  // 原生路径:`showModal()` 把 dialog 放进顶层,浏览器接管 Escape 与焦点。
  // jsdom 未实现 showModal/close(只有 open 属性)→ 测试环境回退到 open
  // 属性,浏览器里永远走原生路径。`!el.open` 守卫:effect 重跑(StrictMode
  // / HMR)时 showModal 已开的 dialog 再调一次会抛 InvalidStateError。
  useEffect(() => {
    const el = dialogRef.current;
    if (!el) return;
    if (typeof el.showModal === "function") {
      if (!el.open) el.showModal();
    } else {
      el.setAttribute("open", "");
    }
  }, []);

  const close = () => {
    const el = dialogRef.current;
    if (el) {
      if (typeof el.close === "function") el.close();
      else el.removeAttribute("open");
    }
    onClose();
  };

  // Escape:原生 dialog 只在**焦点位于弹层内**时由浏览器接管 close
  // request;焦点还在入口按钮上时(打开弹窗不夺焦的辅助技术 / jsdom)
  // 就没有任何反应。这里在 document 上兜一层:弹窗开着时按 Escape 一律
  // 关闭,行为与原生一致。preventDefault 挡掉浏览器的 close request ——
  // 两条关闭路径只留我们这一条(焦点回收统一)。
  //
  // close 走 ref:监听只装一次,调用时取最新的 close(避免闭包抓住旧的
  // onClose / 旧的 DOM 引用)。
  const closeRef = useRef(close);
  closeRef.current = close;
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      closeRef.current();
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, []);

  // ── 实时事实:运行中 agent + 待生效队列 ──
  useSyncExternalStore(subscribeRunningAgents, runningAgentsVersion);
  useSyncExternalStore(subscribeAgentRuntimeConfig, agentRuntimeConfigVersion);
  const agent = getRunningAgent(paneId);
  const pending = getAgentRuntimeConfigState(paneId);

  // 实例失效(fix round 1):退出 / 前台换了别的 agent / **同类型换了实例**
  // / 变成远程实例 —— 旧意图不得写进新实例(spec §3.1 末段)。
  //
  // `agent.instanceId !== instanceId` 这一条是「同类型换实例」的唯一前端
  // 信号:agentId 不变、只有实例 ID 变了。它是**快速反馈**;端到端的保护
  // 在后端执行前的代号复核(前端 instanceId 是显示口径,watcher 漏掉退出
  // 事件时它未必变)。
  const instanceInvalid =
    !agent ||
    agent.agentId !== agentId ||
    agent.instanceId !== instanceId ||
    !!agent.origin;

  // ── 实例代号(Rust 侧的真实身份)──
  //
  // 打开弹窗时读一次;保存时再读一次复核(两次不同 → 实例被顶替)。
  // **生产保存必须有代号** —— 没有代号就没有后端那道闸。
  const [generation, setGeneration] = useState<string | undefined>(undefined);
  const [generationFailed, setGenerationFailed] = useState(false);
  useEffect(() => {
    let live = true;
    agentRuntimeInstanceGet(paneId)
      .then((info) => {
        if (live) setGeneration(info.generation);
      })
      .catch(() => {
        if (live) setGenerationFailed(true);
      });
    return () => {
      live = false;
    };
  }, [paneId]);

  // ── 目录数据(真实来源:模型库 + 网关快照)──
  const [catalog, setCatalog] = useState<RuntimeCatalog | null>(null);
  const [catalogLoaded, setCatalogLoaded] = useState(false);

  useEffect(() => {
    let live = true;
    loadRuntimeCatalog()
      .then((c) => {
        if (!live) return;
        setCatalog(c);
        setCatalogLoaded(true);
      })
      .catch(() => {
        if (live) setCatalogLoaded(true);
      });
    return () => {
      live = false;
    };
  }, []);

  // ── 表单草稿 ──
  const [model, setModel] = useState("");
  const [thinking, setThinking] = useState("");
  const [permission, setPermission] = useState("");
  const [saving, setSaving] = useState(false);
  const [stale, setStale] = useState<StaleReason | null>(null);

  const observedThinking: ObservedThinking | undefined =
    !instanceInvalid &&
    generation !== undefined &&
    pending?.agentId === agentId &&
    pending.expectedGeneration === generation &&
    pending.evidence
      ? {
          modelAlias: pending.evidence.model_alias,
          availableValues: pending.evidence.available_values,
        }
      : undefined;

  const options = useMemo(
    () =>
      catalog
        ? projectRuntimeOptions(catalog, agentId, model, observedThinking)
        : {
            gatewayManaged: false,
            modelRows: [] as MergedGatewayRow[],
            thinkingTarget: null,
            nativeEvidenceApplied: false,
            thinkingOptions: [] as readonly string[],
            permissionOptions: [] as readonly string[],
          },
    [
      catalog,
      agentId,
      model,
      observedThinking?.modelAlias,
      observedThinking?.availableValues.join(","),
    ],
  );

  // 切模型或收到当前实例的新证据后重算档位:非法旧值清空,不自动选替代档。
  useEffect(() => {
    setThinking((cur) =>
      cur && !options.thinkingOptions.includes(cur) ? "" : cur,
    );
  }, [options.thinkingOptions]);

  // ── 字段禁用原因 ──
  const modelBlock: FieldBlock | null = !runtimeFieldSupported(agentId, "model")
    ? "unsupported"
    : !catalogLoaded
      ? "loading"
      : !options.gatewayManaged
        ? "notManaged"
        : options.modelRows.length === 0
          ? "noOptions"
          : null;

  const thinkingBlock: FieldBlock | null = !runtimeFieldSupported(
    agentId,
    "thinking",
  )
    ? "unsupported"
    : !catalogLoaded
      ? "loading"
      : options.thinkingTarget &&
        !options.thinkingTarget.thinking &&
        options.thinkingOptions.length === 0
      ? "modelNoThinking"
      : options.thinkingOptions.length === 0
        ? "noOptions"
        : null;

  const permissionBlock: FieldBlock | null = !runtimeFieldSupported(
    agentId,
    "permission",
  )
    ? "unsupported"
    : options.permissionOptions.length === 0
      ? "unsupported"
      : null;

  // ── per-agent 文案(见 `agentPermissionCopyKeys`) ──
  //
  // 取值的**标签**:该 agent 有专属文案就用专属的,没有就用通用的
  // (`runtimeConfig.permissionValue.*`)—— 其它 Agent 一字不变。
  const permissionLabel = (value: string): string => {
    const copy = agentPermissionCopyKeys(agentId, value);
    return copy ? t(copy.label) : t(`runtimeConfig.permissionValue.${permissionValueKey(value)}`);
  };

  // 取值的**说明**:有专属说明就用专属的(Codex 的 `auto`);否则按通用
  // 风险说明(Claude / Kimi / OpenCode 的「不再询问」一族)。
  const permissionNote = (value: string): string | null => {
    const copy = agentPermissionCopyKeys(agentId, value);
    if (copy) return t(copy.note);
    return RISKY_PERMISSIONS.has(value) ? t("runtimeConfig.riskNote") : null;
  };

  // 当前选中取值的**专属**文案(没有 → null)。
  const permissionCopy = permission
    ? agentPermissionCopyKeys(agentId, permission)
    : null;

  // 当前值展示说明:某些 agent 的当前权限模式**不在状态栏里**(codex 的
  // watcher 只解析 model)→ 给一句实话,免得用户看到「Permission -」以为
  // 读不到就是没有。
  //
  // **存在性检查必须显式指定命名空间 `chat`**:`i18n` 是**全局** i18next
  // 实例,它的 defaultNS 是 `common`(见 `src/lib/i18n.ts`)—— 不带 ns 的
  // `i18n.exists(key)` 查的是 `common`,而这个键在 `chat` 里 → 生产会
  // 判「不存在」→ 说明永远不渲染(2026-11-06 fix round 2)。`t()` 不受
  // 影响:`useTranslation("chat")` 的 `t` 本来就绑在 `chat` 上。
  const currentValueNoteKey = "runtimeConfig.agentCurrentValueNote." + agentId;
  const currentValueNote = i18n.exists(currentValueNoteKey, { ns: "chat" })
    ? t(currentValueNoteKey)
    : null;

  // ── 保存 ──
  //
  // 提交前再核一次取值合法性:目录在弹窗开着时重载过 → 之前选的模型可能
  // 已经不在可选行里(下拉框会退回「保持当前」,但草稿里还留着旧别名);
  // 思考档位同理(切模型后旧档位失效)。**非法旧值不得提交**。
  const changes: RuntimeConfigChanges = {};
  if (model && options.modelRows.some((r) => r.alias === model)) {
    changes.model = model;
  }
  if (thinking && options.thinkingOptions.includes(thinking)) {
    changes.thinking = thinking;
  }
  if (permission && options.permissionOptions.includes(permission)) {
    changes.permission = permission;
  }
  const hasChanges = Object.keys(changes).length > 0;

  /**
   * 保存:先按**新鲜**目录 + 新鲜代号复核,再进队列。
   *
   * 复核不通过 → 弹窗保持打开 + 可见原因,**不提交**(也不静默只存剩下
   * 那几个字段 —— 那会让用户以为整份配置都生效了)。
   */
  const handleSave = async () => {
    if (instanceInvalid || !hasChanges || generation === undefined) return;
    setSaving(true);
    setStale(null);
    try {
      const [fresh, instance] = await Promise.all([
        loadRuntimeCatalog(),
        agentRuntimeInstanceGet(paneId),
      ]);
      // 实例代号变了 → 用户编辑的那个实例已被同类型的另一个顶替。
      if (instance.generation !== generation) {
        setStale("instanceChanged");
        return;
      }
      const freshOptions = projectRuntimeOptions(fresh, agentId, model, observedThinking);
      // 模型是**唯一**依赖网关目录的字段:没接网关 / 凭据撤销 / 切片丢失
      // 都表现为「选中的模型已不在可选行里」→ 陈旧别名不得提交。
      // 思考档位按当前模型的有效声明与同实例原生证据收窄;Permission 只过
      // 各家闭集。二者都不要求该行当前可用于一次新的网关模型切换。
      if (model) {
        if (!freshOptions.gatewayManaged) {
          setStale("notManaged");
          return;
        }
        if (!freshOptions.modelRows.some((r) => r.alias === model)) {
          setStale("modelUnavailable");
          return;
        }
      }
      if (thinking && !freshOptions.thinkingOptions.includes(thinking)) {
        setStale("thinkingInvalid");
        return;
      }
      if (permission && !freshOptions.permissionOptions.includes(permission)) {
        setStale("permissionInvalid");
        return;
      }
      // 全部有效 → 进 Task 1 的待生效队列(不直接写 IPC;队列负责 busy
      // 排队、idle 触发、单飞与逐字段结算),并带上实例守卫。
      saveAgentRuntimeConfig(paneId, agentId, changes, {
        instanceId,
        expectedGeneration: generation,
      });
      close();
    } catch {
      // 读不出来 → 不提交(宁可不保存,也不拿陈旧别名去写)。
      setStale("refreshFailed");
    } finally {
      setSaving(false);
    }
  };

  // 目标信息:实例 ID + 项目 / cwd(spec §3.1 —— 多实例下别改错目标)。
  // 两个 primitive selector 分开取:selector 返回新对象会让 zustand 的
  // useSyncExternalStore 快照每次都变(无限重渲)。
  const targetProject = useStore(
    (s) => findPaneById(s.terminal.tabs, paneId)?.pane.project ?? "",
  );
  const targetCwd = useStore(
    (s) => findPaneById(s.terminal.tabs, paneId)?.pane.cwd ?? "",
  );

  const titleId = `agents-runtime-title-${paneId}`;
  const instanceLabel = agent?.instanceId ?? agentId;

  return (
    <dialog
      ref={dialogRef}
      className="agents-runtime-dialog"
      data-testid={`agent-runtime-config-${paneId}`}
      aria-labelledby={titleId}
      onCancel={(e) => {
        // 原生 Escape 的关闭请求统一走本组件的关闭路径(焦点回收一致)。
        e.preventDefault();
        close();
      }}
    >
      <div className="agents-runtime-head">
        <h2 id={titleId} className="agents-runtime-title">
          {t("runtimeConfig.title", { instance: instanceLabel })}
        </h2>
        <p className="agents-runtime-target" data-testid={`agents-runtime-target-${paneId}`}>
          {[targetProject, targetCwd].filter(Boolean).join(" · ")}
        </p>
      </div>

      {/* 表单:三个字段各自有 <label for> 关联;提交走 onSubmit(Enter 也
          能提交),按钮另有 type="button" 的取消 / 取消待生效。 */}
      <form
        className="agents-runtime-form"
        onSubmit={(e) => {
          e.preventDefault();
          void handleSave();
        }}
      >
        <div className="agents-runtime-current">
          <span className="agents-runtime-current-label">
            {t("runtimeConfig.current")}
          </span>
          <span data-testid={`agents-runtime-current-${paneId}`}>
            {t("runtimeConfig.currentValue", {
              model: agent?.status?.model ?? "-",
              thinking: agent?.status?.thinking ?? "-",
              permission: agent?.status?.permission ?? "-",
            })}
          </span>
          <span className="agents-runtime-current-state">
            {t(`runtimeConfig.state.${agent?.state ?? "running"}`)}
          </span>
        </div>
        {currentValueNote && (
          <p
            className="agents-runtime-hint"
            data-testid={`agents-runtime-current-note-${paneId}`}
          >
            {currentValueNote}
          </p>
        )}

        {instanceInvalid && (
          <p
            className="agents-runtime-invalid"
            data-testid={`agent-runtime-config-invalid-${paneId}`}
          >
            {t("runtimeConfig.instanceChanged")}
          </p>
        )}

        {stale && (
          <p
            className="agents-runtime-invalid"
            data-testid={`agent-runtime-config-stale-${paneId}`}
          >
            {t(`runtimeConfig.stale.${stale}`)}
          </p>
        )}

        <div className="agents-runtime-field">
          <label htmlFor={`agents-runtime-model-${paneId}`}>
            {t("runtimeConfig.model")}
          </label>
          <select
            id={`agents-runtime-model-${paneId}`}
            data-testid={`agent-runtime-config-model-${paneId}`}
            value={model}
            disabled={modelBlock !== null}
            onChange={(e) => setModel(e.target.value)}
          >
            <option value="">{t("runtimeConfig.keepCurrent")}</option>
            {options.modelRows.map((r) => (
              <option key={r.key} value={r.alias} title={r.alias}>
                {r.display_name}
              </option>
            ))}
          </select>
          {modelBlock && (
            <p className="agents-runtime-hint">{t(`runtimeConfig.block.${modelBlock}`)}</p>
          )}
        </div>

        <div className="agents-runtime-field">
          <label htmlFor={`agents-runtime-thinking-${paneId}`}>
            {t("runtimeConfig.thinking")}
          </label>
          <select
            id={`agents-runtime-thinking-${paneId}`}
            data-testid={`agent-runtime-config-thinking-${paneId}`}
            value={thinking}
            disabled={thinkingBlock !== null}
            onChange={(e) => setThinking(e.target.value)}
          >
            <option value="">{t("runtimeConfig.keepCurrent")}</option>
            {options.thinkingOptions.map((v) => (
              <option key={v} value={v}>
                {v}
              </option>
            ))}
          </select>
          {thinkingBlock && (
            <p className="agents-runtime-hint">{t(`runtimeConfig.block.${thinkingBlock}`)}</p>
          )}
          {options.nativeEvidenceApplied && (
            <p
              className="agents-runtime-hint"
              data-testid={`agents-runtime-native-evidence-${paneId}`}
            >
              {t("runtimeConfig.nativeEvidence", {
                values: options.thinkingOptions.join(", "),
              })}
            </p>
          )}
        </div>

        <div className="agents-runtime-field">
          <label htmlFor={`agents-runtime-permission-${paneId}`}>
            {t("runtimeConfig.permission")}
          </label>
          <select
            id={`agents-runtime-permission-${paneId}`}
            data-testid={`agent-runtime-config-permission-${paneId}`}
            value={permission}
            disabled={permissionBlock !== null}
            onChange={(e) => setPermission(e.target.value)}
          >
            <option value="">{t("runtimeConfig.keepCurrent")}</option>
            {options.permissionOptions.map((v) => (
              <option key={v} value={v}>
                {permissionLabel(v)}
              </option>
            ))}
          </select>
          {permissionBlock && (
            <p className="agents-runtime-hint">{t(`runtimeConfig.block.${permissionBlock}`)}</p>
          )}
          {permission && permissionNote(permission) && (
            // 「Permission 说明」这**一个**槽位:通用风险说明(Claude /
            // Kimi / OpenCode 的「不再询问」一族)走 risk 样式;per-agent
            // 专属说明(Codex 的 `auto`)走 hint 样式 —— 它不是风险警告,
            // 是一句「这个模式到底意味着什么」的解释。testid 保持不变
            // (其它 Agent 的可观测行为一字不改)。
            <p
              className={
                permissionCopy ? "agents-runtime-hint" : "agents-runtime-risk"
              }
              data-testid={`agents-runtime-risk-${paneId}`}
            >
              {permissionNote(permission)}
            </p>
          )}
        </div>

        <p className="agents-runtime-note">{t("runtimeConfig.idleNote")}</p>

        <div className="agents-runtime-actions">
          {pending && (
            <button
              type="button"
              className="agents-runtime-cancel-pending"
              data-testid={`agent-runtime-config-cancel-pending-${paneId}`}
              onClick={() => cancelAgentRuntimeConfig(paneId)}
            >
              {t("runtimeConfig.cancelPending")}
            </button>
          )}
          <button
            type="button"
            className="agents-runtime-cancel"
            data-testid={`agent-runtime-config-cancel-${paneId}`}
            onClick={close}
          >
            {t("runtimeConfig.cancel")}
          </button>
          <button
            type="submit"
            className="agents-runtime-save"
            data-testid={`agent-runtime-config-save-${paneId}`}
            disabled={
              instanceInvalid ||
              !hasChanges ||
              saving ||
              // 没有实例代号 = 没有后端那道闸 → 生产保存必须有代号。
              generation === undefined
            }
          >
            {t("runtimeConfig.save")}
          </button>
        </div>
        {generation === undefined && !instanceInvalid && (
          <p className="agents-runtime-hint">
            {generationFailed
              ? t("runtimeConfig.block.instanceUnknown")
              : t("runtimeConfig.block.loading")}
          </p>
        )}
      </form>
    </dialog>
  );
}
